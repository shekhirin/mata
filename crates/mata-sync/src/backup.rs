//! One-way backup of a Mata server's collection and media to another Anki sync server
//! (AnkiWeb), which only ever receives.
//!
//! A two-way sync would corrupt the server it backs up from: it rewrites the usns that
//! the server's own devices sync by, and media sync would download (and apply deletions
//! from) the backup's folder into the server's. So the collection travels as a full
//! upload of a [`Snapshot`] — a detached copy, never the live collection — and media goes
//! through [`SyncClient::mirror_media`], which reads the server's folder and never writes
//! it or deletes anything remote.
//!
//! A buggy server must not be able to wipe its own backup, so before an upload the
//! snapshot's [`Summary`] is held against the backup's by [`guard`], and after it
//! [`upload_snapshot`] downloads the backup again and proves it holds the snapshot.

use std::collections::BTreeMap;

use mata_core::{Clock, Collection, MataError, export_sqlite_bytes, replace_from_sqlite_bytes};
use rusqlite::types::ValueRef;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::client::{ClientError, SyncClient, SyncTransport};
use crate::error::SyncError;

/// The Anki tables that make up a collection's content. `graves` is left out: a full
/// download drops them (they only matter to incremental sync).
const CONTENT_TABLES: [&str; 10] = [
    "notes",
    "cards",
    "revlog",
    "decks",
    "deck_config",
    "notetypes",
    "fields",
    "templates",
    "config",
    "tags",
];

/// What a backup compares: row counts for the guard and a digest of every content row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub notes: u64,
    pub cards: u64,
    pub reviews: u64,
    /// Cards per deck name, counting a card in a filtered deck under its home deck.
    pub deck_cards: BTreeMap<String, u64>,
    /// SHA-256 over every content row minus its `usn`: the receiving server restamps
    /// usns on upload, and nothing else may differ.
    pub digest: [u8; 32],
}

impl Summary {
    pub fn of(col: &Collection) -> Result<Self, BackupError> {
        let conn = col.anki_connection();
        let count = |sql: &str| -> Result<u64, BackupError> {
            let n: i64 = conn
                .query_row(sql, [], |r| r.get(0))
                .map_err(MataError::from)?;
            u64::try_from(n).map_err(|_| BackupError::Invalid(format!("{sql} counted {n}")))
        };
        let notes = count("SELECT COUNT(*) FROM notes")?;
        let cards = count("SELECT COUNT(*) FROM cards")?;
        let reviews = count("SELECT COUNT(*) FROM revlog")?;
        let mut deck_cards = BTreeMap::new();
        let mut stmt = conn
            .prepare(
                "SELECT d.name, COUNT(c.id) FROM decks d
                 LEFT JOIN cards c ON (CASE WHEN c.odid != 0 THEN c.odid ELSE c.did END) = d.id
                 GROUP BY d.id",
            )
            .map_err(MataError::from)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(MataError::from)?;
        for row in rows {
            let (name, n) = row.map_err(MataError::from)?;
            let n =
                u64::try_from(n).map_err(|_| BackupError::Invalid(format!("deck counted {n}")))?;
            // Two decks share a name only in a broken collection; their counts still add.
            *deck_cards.entry(name).or_insert(0) += n;
        }
        Ok(Self {
            notes,
            cards,
            reviews,
            deck_cards,
            digest: content_digest(col)?,
        })
    }

    fn is_empty(&self) -> bool {
        self.notes == 0 && self.cards == 0 && self.reviews == 0
    }
}

fn content_digest(col: &Collection) -> Result<[u8; 32], BackupError> {
    let conn = col.anki_connection();
    let mut hasher = Sha256::new();
    let crt: i64 = conn
        .query_row("SELECT crt FROM col WHERE id = 1", [], |r| r.get(0))
        .map_err(MataError::from)?;
    hasher.update(b"col.crt");
    hasher.update(crt.to_le_bytes());
    for table in CONTENT_TABLES {
        let mut info = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .map_err(MataError::from)?;
        let columns: Vec<String> = info
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(MataError::from)?
            .collect::<Result<_, _>>()
            .map_err(MataError::from)?;
        let columns: Vec<&str> = columns
            .iter()
            .map(String::as_str)
            .filter(|c| *c != "usn")
            .collect();
        if columns.is_empty() {
            return Err(BackupError::Invalid(format!(
                "table {table} has no content columns"
            )));
        }
        let list = columns
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        // Ordering by every column fixes the row order for rowid and WITHOUT ROWID
        // tables alike.
        let order = (1..=columns.len())
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = conn
            .prepare(&format!("SELECT {list} FROM {table} ORDER BY {order}"))
            .map_err(MataError::from)?;
        hasher.update(table.as_bytes());
        hasher.update(list.as_bytes());
        let mut rows = stmt.query([]).map_err(MataError::from)?;
        while let Some(row) = rows.next().map_err(MataError::from)? {
            hasher.update(b"\x1erow");
            for i in 0..columns.len() {
                match row.get_ref(i).map_err(MataError::from)? {
                    ValueRef::Null => hasher.update([0]),
                    ValueRef::Integer(v) => {
                        hasher.update([1]);
                        hasher.update(v.to_le_bytes());
                    }
                    ValueRef::Real(v) => {
                        hasher.update([2]);
                        hasher.update(v.to_bits().to_le_bytes());
                    }
                    ValueRef::Text(v) | ValueRef::Blob(v) => {
                        hasher.update([3]);
                        hasher.update((v.len() as u64).to_le_bytes());
                        hasher.update(v);
                    }
                }
            }
        }
    }
    Ok(hasher.finalize().into())
}

/// A detached copy of a collection, validated as an upload must be, with its summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    sqlite: Vec<u8>,
    summary: Summary,
}

impl Snapshot {
    /// Copies the committed collection. A sync session in progress works on its own copy
    /// and replaces the collection only when it finishes, so this never sees half of one.
    pub fn capture(col: &Collection, clock: &dyn Clock) -> Result<Self, BackupError> {
        Self::from_sqlite(export_sqlite_bytes(col)?, clock)
    }

    /// Restores a snapshot persisted from [`Self::sqlite`], validating it again.
    pub fn from_sqlite(sqlite: Vec<u8>, clock: &dyn Clock) -> Result<Self, BackupError> {
        let copy = detached(&sqlite, clock)?;
        let integrity: String = copy
            .anki_connection()
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(MataError::from)?;
        if integrity != "ok" {
            return Err(BackupError::Invalid(format!(
                "integrity check: {integrity}"
            )));
        }
        let summary = Summary::of(&copy)?;
        Ok(Self { sqlite, summary })
    }

    pub fn summary(&self) -> &Summary {
        &self.summary
    }

    pub fn sqlite(&self) -> &[u8] {
        &self.sqlite
    }
}

/// An in-memory collection holding `sqlite`, after the schema and sanity checks every
/// received collection gets.
fn detached(sqlite: &[u8], clock: &dyn Clock) -> Result<Collection, BackupError> {
    let mut copy = Collection::open_in_memory(clock)?;
    replace_from_sqlite_bytes(&mut copy, sqlite)?;
    Ok(copy)
}

/// How much of its notes or cards one backup may drop before it waits for approval, in
/// thousandths. Caller policy: the server takes it from its configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShrinkLimit {
    per_mille: u16,
}

impl ShrinkLimit {
    pub const PER_MILLE_MAX: u16 = 1000;

    pub fn from_per_mille(per_mille: u16) -> Result<Self, BackupError> {
        if per_mille > Self::PER_MILLE_MAX {
            return Err(BackupError::Invalid(format!(
                "shrink limit {per_mille}‰ exceeds {}‰",
                Self::PER_MILLE_MAX
            )));
        }
        Ok(Self { per_mille })
    }

    pub fn per_mille(self) -> u16 {
        self.per_mille
    }

    fn exceeded(self, before: u64, after: u64) -> bool {
        let lost = u128::from(before.saturating_sub(after));
        lost * u128::from(Self::PER_MILLE_MAX) > u128::from(before) * u128::from(self.per_mille)
    }
}

/// Why a snapshot waits for approval instead of replacing the backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// The snapshot is empty and the backup is not.
    EmptiesCollection,
    /// Reviews only accumulate, so any loss is suspect.
    ReviewsLost {
        before: u64,
        after: u64,
    },
    NotesShrank {
        before: u64,
        after: u64,
    },
    CardsShrank {
        before: u64,
        after: u64,
    },
}

/// A deck holding fewer cards than in the backup (`after` is 0 for a deleted deck):
/// what someone deciding on a blocked snapshot needs to see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeckShrink {
    pub deck: String,
    pub before: u64,
    pub after: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The backup already holds exactly this content.
    Unchanged,
    /// Nothing suspect: upload.
    Clear,
    /// Upload only once someone approves this snapshot. `findings` is never empty.
    Blocked {
        findings: Vec<Finding>,
        shrunk_decks: Vec<DeckShrink>,
    },
}

/// Holds `next` against `backup`, the summary of what the backup holds (the last
/// verified upload, or the backup server's own content before the first one). With no
/// backup at all, anything may be uploaded.
pub fn guard(backup: Option<&Summary>, next: &Summary, limit: ShrinkLimit) -> Verdict {
    let Some(backup) = backup else {
        return Verdict::Clear;
    };
    if backup.digest == next.digest {
        return Verdict::Unchanged;
    }
    let mut findings = Vec::new();
    if next.is_empty() && !backup.is_empty() {
        findings.push(Finding::EmptiesCollection);
    }
    if next.reviews < backup.reviews {
        findings.push(Finding::ReviewsLost {
            before: backup.reviews,
            after: next.reviews,
        });
    }
    if limit.exceeded(backup.notes, next.notes) {
        findings.push(Finding::NotesShrank {
            before: backup.notes,
            after: next.notes,
        });
    }
    if limit.exceeded(backup.cards, next.cards) {
        findings.push(Finding::CardsShrank {
            before: backup.cards,
            after: next.cards,
        });
    }
    if findings.is_empty() {
        return Verdict::Clear;
    }
    let shrunk_decks = backup
        .deck_cards
        .iter()
        .filter_map(|(deck, &before)| {
            let after = next.deck_cards.get(deck).copied().unwrap_or(0);
            (after < before).then(|| DeckShrink {
                deck: deck.clone(),
                before,
                after,
            })
        })
        .collect();
    Verdict::Blocked {
        findings,
        shrunk_decks,
    }
}

#[derive(Debug, Error)]
pub enum BackupError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("backup server refused: {0}")]
    Refused(String),
    #[error("invalid snapshot: {0}")]
    Invalid(String),
    /// The upload was acknowledged, but downloading it back gave other content.
    #[error("backup server holds other content than was uploaded")]
    Mismatch,
}

impl From<MataError> for BackupError {
    fn from(err: MataError) -> Self {
        Self::Client(ClientError::Core(err))
    }
}

impl From<SyncError> for BackupError {
    fn from(err: SyncError) -> Self {
        Self::Client(ClientError::Protocol(err))
    }
}

/// What the backup server holds now, or `None` if it has no collection yet.
pub fn remote_summary(
    client: &SyncClient,
    transport: &mut dyn SyncTransport,
    clock: &dyn Clock,
) -> Result<Option<Summary>, BackupError> {
    let meta = client.meta(transport)?;
    if !meta.should_continue {
        return Err(BackupError::Refused(meta.server_message));
    }
    if meta.empty {
        return Ok(None);
    }
    let mut copy = Collection::open_in_memory(clock)?;
    client.full_download(transport, &mut copy)?;
    Ok(Some(Summary::of(&copy)?))
}

/// Replaces the backup server's collection with `snapshot`, then downloads it back and
/// fails with [`BackupError::Mismatch`] unless it holds exactly the snapshot's content.
/// Call [`guard`] first: this uploads whatever it is given.
pub fn upload_snapshot(
    client: &SyncClient,
    transport: &mut dyn SyncTransport,
    snapshot: &Snapshot,
    clock: &dyn Clock,
) -> Result<(), BackupError> {
    // `meta` first, as every upstream client does: it is where AnkiWeb moves an account
    // to its sync host and where a server turns clients away.
    let meta = client.meta(transport)?;
    if !meta.should_continue {
        return Err(BackupError::Refused(meta.server_message));
    }
    // The upload marks pending rows synced in the collection it reads: that must be a
    // copy, never the collection the snapshot came from.
    let mut copy = detached(&snapshot.sqlite, clock)?;
    client.full_upload(transport, &mut copy)?;
    let mut held = Collection::open_in_memory(clock)?;
    client.full_download(transport, &mut held)?;
    if content_digest(&held)? != snapshot.summary.digest {
        return Err(BackupError::Mismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use mata_core::{
        DeterministicClock, DeterministicRng, InMemoryMediaStore, MediaStore, NewNote, TemplateSpec,
    };

    use super::*;
    use crate::client::TransportError;
    use crate::client::{MirrorMediaState, SyncClient};
    use crate::framing::{SyncEndpoint, SyncRequest, SyncResponse};
    use crate::memory::InMemorySyncServer;

    const NONE: fn(crate::client::MediaProgress) = |_| {};

    struct Fixture {
        clock: DeterministicClock,
        rng: DeterministicRng,
        col: Collection,
        notetype: i64,
        backup: InMemorySyncServer,
        client: SyncClient,
    }

    fn fixture() -> Result<Fixture, BackupError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let notetype = col
            .create_notetype(
                "Basic",
                &["Front".to_string(), "Back".to_string()],
                &[TemplateSpec {
                    name: "Card 1".to_string(),
                    qfmt: "{{Front}}".to_string(),
                    afmt: "{{Back}}".to_string(),
                }],
                &clock,
            )?
            .id;
        let mut backup = InMemorySyncServer::new(clock.clone(), 7, 1);
        backup.add_user("me", "pw")?;
        let client = SyncClient::login(&mut backup, "me", "pw", "backup-test")?;
        Ok(Fixture {
            clock,
            rng: DeterministicRng::from_seed(3),
            col,
            notetype,
            backup,
            client,
        })
    }

    impl Fixture {
        fn note(&mut self, word: &str) -> Result<i64, BackupError> {
            self.clock.advance_ms(1);
            let fields = vec![word.to_string(), "back".to_string()];
            let (note, cards) = self.col.add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: self.notetype,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: false,
                },
                &self.clock,
                &mut self.rng,
            )?;
            self.col
                .anki_connection()
                .execute(
                    "INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
                     VALUES (?1, ?2, -1, 3, 1, 0, 2500, 1000, 0)",
                    (self.clock.now_epoch_ms(), cards[0].id),
                )
                .map_err(MataError::from)?;
            Ok(note.id)
        }

        fn snapshot(&self) -> Result<Snapshot, BackupError> {
            Snapshot::capture(&self.col, &self.clock)
        }
    }

    fn limit(per_mille: u16) -> ShrinkLimit {
        ShrinkLimit::from_per_mille(per_mille).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn upload_leaves_the_source_alone_and_the_backup_holds_the_snapshot() -> Result<(), BackupError>
    {
        let mut f = fixture()?;
        f.note("one")?;
        f.note("two")?;
        let before = export_sqlite_bytes(&f.col)?;
        let snapshot = f.snapshot()?;
        upload_snapshot(&f.client, &mut f.backup, &snapshot, &f.clock)?;
        // Byte-identical: pending usns (-1) in particular are what the source's own
        // devices still have to pull.
        assert_eq!(export_sqlite_bytes(&f.col)?, before);
        let held = remote_summary(&f.client, &mut f.backup, &f.clock)?;
        assert_eq!(held.as_ref(), Some(snapshot.summary()));
        assert_eq!(snapshot.summary().notes, 2);
        assert_eq!(snapshot.summary().reviews, 2);
        Ok(())
    }

    #[test]
    fn an_empty_backup_server_has_no_summary() -> Result<(), BackupError> {
        let mut f = fixture()?;
        assert_eq!(remote_summary(&f.client, &mut f.backup, &f.clock)?, None);
        Ok(())
    }

    /// Acknowledges uploads without storing them, as a broken server might.
    struct SwallowsUploads<'a>(&'a mut InMemorySyncServer);

    impl SyncTransport for SwallowsUploads<'_> {
        fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
            if request.endpoint == SyncEndpoint::Upload {
                return Ok(SyncResponse::ok(b"OK"));
            }
            self.0.send(request)
        }
    }

    #[test]
    fn an_upload_the_server_did_not_keep_is_a_mismatch() -> Result<(), BackupError> {
        let mut f = fixture()?;
        f.note("one")?;
        let first = f.snapshot()?;
        upload_snapshot(&f.client, &mut f.backup, &first, &f.clock)?;
        f.note("two")?;
        let second = f.snapshot()?;
        let err = upload_snapshot(
            &f.client,
            &mut SwallowsUploads(&mut f.backup),
            &second,
            &f.clock,
        );
        assert!(matches!(err, Err(BackupError::Mismatch)), "{err:?}");
        Ok(())
    }

    #[test]
    fn guard_clears_growth_and_reports_unchanged_content() -> Result<(), BackupError> {
        let mut f = fixture()?;
        f.note("one")?;
        let first = f.snapshot()?;
        assert_eq!(guard(None, first.summary(), limit(0)), Verdict::Clear);
        assert_eq!(
            guard(Some(first.summary()), f.snapshot()?.summary(), limit(0)),
            Verdict::Unchanged
        );
        f.note("two")?;
        assert_eq!(
            guard(Some(first.summary()), f.snapshot()?.summary(), limit(0)),
            Verdict::Clear
        );
        Ok(())
    }

    #[test]
    fn guard_blocks_emptying_lost_reviews_and_shrinking_past_the_limit() -> Result<(), BackupError>
    {
        let mut f = fixture()?;
        let mut notes = Vec::new();
        for word in ["a", "b", "c", "d"] {
            notes.push(f.note(word)?);
        }
        let backup = f.snapshot()?.summary().clone();

        // One note of four is 250‰: allowed at 250‰, not at 249‰.
        f.col.delete_notes(&notes[..1], &f.clock)?;
        let fewer = f.snapshot()?.summary().clone();
        assert_eq!(
            fewer.reviews, backup.reviews,
            "deleting notes keeps their reviews"
        );
        assert_eq!(guard(Some(&backup), &fewer, limit(250)), Verdict::Clear);
        let Verdict::Blocked {
            findings,
            shrunk_decks,
        } = guard(Some(&backup), &fewer, limit(249))
        else {
            panic!("a 250‰ drop passed a 249‰ limit");
        };
        assert_eq!(
            findings,
            vec![
                Finding::NotesShrank {
                    before: 4,
                    after: 3
                },
                Finding::CardsShrank {
                    before: 4,
                    after: 3
                },
            ]
        );
        assert_eq!(
            shrunk_decks,
            vec![DeckShrink {
                deck: "Default".to_string(),
                before: 4,
                after: 3
            }]
        );

        f.col
            .anki_connection()
            .execute(
                "DELETE FROM revlog WHERE id = (SELECT MIN(id) FROM revlog)",
                [],
            )
            .map_err(MataError::from)?;
        let Verdict::Blocked { findings, .. } =
            guard(Some(&backup), f.snapshot()?.summary(), limit(1000))
        else {
            panic!("a lost review passed");
        };
        assert_eq!(
            findings,
            vec![Finding::ReviewsLost {
                before: 4,
                after: 3
            }]
        );

        f.col
            .anki_connection()
            .execute("DELETE FROM revlog", [])
            .map_err(MataError::from)?;
        f.col.delete_notes(&notes[1..], &f.clock)?;
        let Verdict::Blocked { findings, .. } =
            guard(Some(&backup), f.snapshot()?.summary(), limit(1000))
        else {
            panic!("emptying passed");
        };
        assert!(
            findings.contains(&Finding::EmptiesCollection),
            "{findings:?}"
        );
        Ok(())
    }

    #[test]
    fn shrink_limits_above_one_thousand_per_mille_are_rejected() {
        assert!(ShrinkLimit::from_per_mille(1001).is_err());
        assert_eq!(limit(1000).per_mille(), 1000);
    }

    fn remote_files(server: &InMemorySyncServer) -> Vec<(String, Vec<u8>)> {
        let Some(user) = server.users.get("me") else {
            return Vec::new();
        };
        let names = user.media.list_media().unwrap_or_else(|e| panic!("{e}"));
        names
            .into_iter()
            .map(|n| {
                let data = user
                    .media
                    .get_media(&n)
                    .unwrap_or_else(|e| panic!("{e}"))
                    .unwrap_or_default();
                (n, data)
            })
            .collect()
    }

    #[test]
    fn mirror_uploads_changes_and_never_deletes_remotely() -> Result<(), BackupError> {
        let mut f = fixture()?;
        let mut local = InMemoryMediaStore::new();
        local.put_media("a.mp3", b"a1")?;
        local.put_media("b.jpg", b"b1")?;
        let mut state = MirrorMediaState::default();
        f.client
            .mirror_media(&mut f.backup, &local, &mut state, &mut NONE.clone())?;
        assert_eq!(
            remote_files(&f.backup),
            vec![
                ("a.mp3".into(), b"a1".to_vec()),
                ("b.jpg".into(), b"b1".to_vec())
            ]
        );

        local.delete_media("a.mp3")?;
        local.put_media("b.jpg", b"b2")?;
        f.client
            .mirror_media(&mut f.backup, &local, &mut state, &mut NONE.clone())?;
        assert_eq!(
            remote_files(&f.backup),
            vec![
                ("a.mp3".into(), b"a1".to_vec()),
                ("b.jpg".into(), b"b2".to_vec())
            ]
        );

        let mut uploads = 0;
        f.client
            .mirror_media(&mut f.backup, &local, &mut state, &mut |p| {
                uploads = p.total
            })?;
        assert_eq!(uploads, 0, "an unchanged folder uploads nothing");
        Ok(())
    }

    #[test]
    fn a_forgotten_mirror_state_rebuilds_from_the_server_without_reuploading()
    -> Result<(), BackupError> {
        let mut f = fixture()?;
        let mut local = InMemoryMediaStore::new();
        local.put_media("a.mp3", b"a1")?;
        f.client.mirror_media(
            &mut f.backup,
            &local,
            &mut MirrorMediaState::default(),
            &mut NONE.clone(),
        )?;
        let mut uploads = u64::MAX;
        f.client.mirror_media(
            &mut f.backup,
            &local,
            &mut MirrorMediaState::default(),
            &mut |p| uploads = p.total,
        )?;
        assert_eq!(uploads, 0);
        Ok(())
    }
}
