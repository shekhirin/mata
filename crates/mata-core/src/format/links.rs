//! Links between notes: a note refers to another, is a sibling of it (the same word in
//! another notetype, say), or needs it learned first.
//!
//! A link's id is derived from both notes' GUIDs and its kind, so devices that make the
//! same link agree on its row without syncing ids; GUIDs, not note ids, identify the notes
//! across devices and imports, and the note ids are a local index kept pointing at them.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, Row};
use serde::{Deserialize, Serialize};

use crate::error::{MataError, MataResult};
use crate::format::Component;
use crate::format::replicate::{MergePolicy, SyncedTable};

pub const COMPONENT: Component = Component {
    name: "links",
    migrations: &[MIGRATION_1],
    triggers: FOLLOW_GUID_TRIGGERS,
    synced: &[SyncedTable {
        table: "note_links",
        key: &["id"],
        columns: &[
            "id",
            "src_guid",
            "dst_guid",
            "src_note_id",
            "dst_note_id",
            "kind",
            "mod",
            "deleted",
        ],
        policy: MergePolicy::LastWriterWins,
    }],
    adopt,
};

// 1: note links.
const MIGRATION_1: &str = r#"
    -- An unlinked pair stays as a tombstone (deleted = 1) so a later sync carries the
    -- unlinking; linking again revives the same row.
    CREATE TABLE mata.note_links (
        id           TEXT NOT NULL PRIMARY KEY,
        src_guid     TEXT NOT NULL,
        dst_guid     TEXT NOT NULL,
        src_note_id  INTEGER NOT NULL,
        dst_note_id  INTEGER NOT NULL,
        kind         TEXT NOT NULL CHECK (kind IN ('reference', 'sibling', 'prerequisite')),
        mod          INTEGER NOT NULL,
        deleted      INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1)),
        lusn         INTEGER NOT NULL DEFAULT -1
    ) STRICT;
    CREATE INDEX mata.ix_note_links_src ON note_links (src_note_id);
    CREATE INDEX mata.ix_note_links_dst ON note_links (dst_note_id);
    CREATE INDEX mata.ix_note_links_src_guid ON note_links (src_guid);
    CREATE INDEX mata.ix_note_links_dst_guid ON note_links (dst_guid);
    "#;

/// A note that comes back under another id (an import that had to renumber it, an
/// undeleted note) keeps its links. Not a change to sync: the GUIDs are what syncs.
const FOLLOW_GUID_TRIGGERS: &str = r#"
CREATE TEMP TRIGGER IF NOT EXISTS mata_note_links_follow_guid
AFTER INSERT ON main.notes
BEGIN
    UPDATE note_links SET src_note_id = NEW.id WHERE src_guid = NEW.guid AND src_note_id != NEW.id;
    UPDATE note_links SET dst_note_id = NEW.id WHERE dst_guid = NEW.guid AND dst_note_id != NEW.id;
END;
"#;

/// Points every link whose note id no longer holds its GUID at the note that does, for
/// notes that changed id while the triggers were not installed (Anki, a full download).
/// Links to notes that exist nowhere are left as they are: the note may still arrive.
fn adopt(conn: &Connection) -> MataResult<()> {
    for side in ["src", "dst"] {
        conn.execute(
            &format!(
                "UPDATE mata.note_links
                 SET {side}_note_id = (SELECT MIN(n.id) FROM main.notes AS n WHERE n.guid = note_links.{side}_guid)
                 WHERE NOT EXISTS (SELECT 1 FROM main.notes AS cur
                                   WHERE cur.id = note_links.{side}_note_id AND cur.guid = note_links.{side}_guid)
                   AND EXISTS (SELECT 1 FROM main.notes AS n WHERE n.guid = note_links.{side}_guid)"
            ),
            [],
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LinkKind {
    /// The source mentions the destination (a word used in a sentence).
    Reference,
    /// The two notes study the same thing: in the study queue they bury each other like
    /// cards of one note. Symmetric.
    Sibling,
    /// The source is not introduced before the destination is learned: its new cards
    /// wait until a card of the destination has graduated to review.
    Prerequisite,
}

impl LinkKind {
    pub const ALL: [LinkKind; 3] = [
        LinkKind::Reference,
        LinkKind::Sibling,
        LinkKind::Prerequisite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LinkKind::Reference => "reference",
            LinkKind::Sibling => "sibling",
            LinkKind::Prerequisite => "prerequisite",
        }
    }

    fn parse(text: &str) -> MataResult<Self> {
        LinkKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == text)
            .ok_or_else(|| MataError::SchemaViolation(format!("note link has unknown kind {text}")))
    }

    pub fn is_symmetric(self) -> bool {
        matches!(self, LinkKind::Sibling)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteLink {
    pub id: String,
    pub src_note_id: i64,
    pub dst_note_id: i64,
    pub kind: LinkKind,
    pub mod_secs: i64,
}

/// Separates the hashed parts; GUIDs are Anki field-like text and never hold it.
const LINK_ID_PART_SEPARATOR: &[u8] = b"\x1f";
/// Domain-separates link ids from every other BLAKE3 use in the collection.
const LINK_ID_DOMAIN: &[u8] = b"mata.note_links.v1";

/// The id every device derives for this link. A symmetric kind is ordered by GUID first,
/// so either direction names the same link.
pub fn link_id(kind: LinkKind, src_guid: &str, dst_guid: &str) -> String {
    let (src, dst) = if kind.is_symmetric() && dst_guid < src_guid {
        (dst_guid, src_guid)
    } else {
        (src_guid, dst_guid)
    };
    let mut hasher = blake3::Hasher::new();
    for part in [
        LINK_ID_DOMAIN,
        kind.as_str().as_bytes(),
        src.as_bytes(),
        dst.as_bytes(),
    ] {
        hasher.update(part);
        hasher.update(LINK_ID_PART_SEPARATOR);
    }
    hasher.finalize().to_hex().to_string()
}

pub(crate) fn link_from_row(row: &Row<'_>) -> rusqlite::Result<(String, i64, i64, String, i64)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

pub(crate) fn decode_link(raw: (String, i64, i64, String, i64)) -> MataResult<NoteLink> {
    let (id, src_note_id, dst_note_id, kind, mod_secs) = raw;
    Ok(NoteLink {
        id,
        src_note_id,
        dst_note_id,
        kind: LinkKind::parse(&kind)?,
        mod_secs,
    })
}

/// What the study queue needs from links, read once per queue build.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StudyLinks {
    /// Note -> the smallest note id among the notes it is linked to as a sibling,
    /// directly or through other siblings. Notes with no sibling links are absent.
    sibling_group: BTreeMap<i64, i64>,
    /// Notes with a prerequisite none of whose cards is a review card yet.
    waiting: BTreeSet<i64>,
}

impl StudyLinks {
    /// Notes sharing a group bury each other; a note without sibling links is its own.
    pub fn sibling_group(&self, note_id: i64) -> i64 {
        self.sibling_group.get(&note_id).copied().unwrap_or(note_id)
    }

    /// Whether the note's new cards may be introduced.
    pub fn introduces(&self, note_id: i64) -> bool {
        !self.waiting.contains(&note_id)
    }
}

/// Card type of a card that graduated to review (Anki `cards.type` 2).
const CARD_TYPE_REVIEW: i64 = 2;

/// Links between notes that both exist.
const LIVE_LINKS: &str = "FROM mata.note_links AS l
     JOIN main.notes AS s ON s.id = l.src_note_id
     JOIN main.notes AS d ON d.id = l.dst_note_id
     WHERE l.deleted = 0";

pub fn study_links(conn: &Connection) -> MataResult<StudyLinks> {
    let mut stmt = conn.prepare(&format!(
        "SELECT l.src_note_id, l.dst_note_id {LIVE_LINKS} AND l.kind = 'sibling' ORDER BY l.id"
    ))?;
    let pairs: Vec<(i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut parent: BTreeMap<i64, i64> = BTreeMap::new();
    fn root(parent: &BTreeMap<i64, i64>, mut note: i64) -> i64 {
        // Every step moves to a smaller id, so this ends within the number of notes.
        while let Some(&up) = parent.get(&note) {
            if up == note {
                break;
            }
            assert!(up < note, "sibling group parent {up} is not below {note}");
            note = up;
        }
        note
    }
    for (a, b) in pairs {
        parent.entry(a).or_insert(a);
        parent.entry(b).or_insert(b);
        let (ra, rb) = (root(&parent, a), root(&parent, b));
        if ra != rb {
            parent.insert(ra.max(rb), ra.min(rb));
        }
    }
    let sibling_group = parent
        .keys()
        .map(|&note| (note, root(&parent, note)))
        .collect();

    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT l.src_note_id {LIVE_LINKS} AND l.kind = 'prerequisite'
           AND NOT EXISTS (SELECT 1 FROM main.cards AS c WHERE c.nid = l.dst_note_id AND c.type = ?1)
         ORDER BY l.src_note_id"
    ))?;
    let waiting = stmt
        .query_map([CARD_TYPE_REVIEW], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(StudyLinks {
        sibling_group,
        waiting,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{Collection, NewNote, TemplateSpec};
    use crate::platform::{Clock, DeterministicClock, DeterministicRng};

    struct Fixture {
        clock: DeterministicClock,
        rng: DeterministicRng,
        col: Collection,
        notetype: i64,
    }

    fn fixture() -> MataResult<Fixture> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let notetype = col
            .create_notetype(
                "N",
                &["Front".to_string()],
                &[TemplateSpec {
                    name: "Card 1".into(),
                    qfmt: "{{Front}}".into(),
                    afmt: "x".into(),
                }],
                &clock,
            )?
            .id;
        Ok(Fixture {
            clock,
            rng: DeterministicRng::from_seed(9),
            col,
            notetype,
        })
    }

    impl Fixture {
        fn add(&mut self, front: &str) -> MataResult<i64> {
            let fields = vec![front.to_string()];
            let (note, _) = self.col.add_note(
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
            Ok(note.id)
        }

        fn guid(&self, note: i64) -> MataResult<String> {
            Ok(self.col.get_note(note)?.map(|n| n.guid).unwrap_or_default())
        }
    }

    #[test]
    fn link_ids_are_derived_from_guids() {
        assert_eq!(
            link_id(LinkKind::Sibling, "a", "b"),
            link_id(LinkKind::Sibling, "b", "a")
        );
        assert_ne!(
            link_id(LinkKind::Prerequisite, "a", "b"),
            link_id(LinkKind::Prerequisite, "b", "a")
        );
        assert_ne!(
            link_id(LinkKind::Reference, "a", "b"),
            link_id(LinkKind::Prerequisite, "a", "b")
        );
        // Parts are separated, so shifting a boundary changes the id.
        assert_ne!(
            link_id(LinkKind::Reference, "ab", "c"),
            link_id(LinkKind::Reference, "a", "bc")
        );
        assert_eq!(link_id(LinkKind::Reference, "a", "b").len(), 64);
    }

    #[test]
    fn link_unlink_and_relink_keep_one_row() -> MataResult<()> {
        let mut f = fixture()?;
        let (a, b) = (f.add("a")?, f.add("b")?);
        let link = f.col.link_notes(a, b, LinkKind::Sibling, &f.clock)?;
        assert_eq!(
            link.id,
            link_id(LinkKind::Sibling, &f.guid(a)?, &f.guid(b)?)
        );
        assert_eq!(link.mod_secs, f.clock.now_epoch_secs());
        f.clock.advance_ms(5_000);
        // Linking again, from either end, is the same link and changes nothing.
        assert_eq!(f.col.link_notes(b, a, LinkKind::Sibling, &f.clock)?, link);
        assert_eq!(f.col.note_links(a)?, vec![link.clone()]);
        assert_eq!(f.col.note_links(b)?, vec![link.clone()]);

        assert!(f.col.unlink_notes(b, a, LinkKind::Sibling, &f.clock)?);
        assert!(!f.col.unlink_notes(a, b, LinkKind::Sibling, &f.clock)?);
        assert!(f.col.note_links(a)?.is_empty());
        f.clock.advance_ms(5_000);
        let back = f.col.link_notes(a, b, LinkKind::Sibling, &f.clock)?;
        assert_eq!(back.id, link.id);
        assert_eq!(back.mod_secs, f.clock.now_epoch_secs());
        let rows: i64 =
            f.col
                .anki_connection()
                .query_row("SELECT COUNT(*) FROM mata.note_links", [], |r| r.get(0))?;
        assert_eq!(rows, 1);

        assert!(matches!(
            f.col.link_notes(a, a, LinkKind::Reference, &f.clock),
            Err(MataError::InvalidInput(_))
        ));
        assert!(matches!(
            f.col.link_notes(a, b + 99, LinkKind::Reference, &f.clock),
            Err(MataError::NotFound(_))
        ));
        f.col.sanity_check()?;
        Ok(())
    }

    #[test]
    fn study_links_group_siblings_and_hold_back_prerequisites() -> MataResult<()> {
        let mut f = fixture()?;
        let (a, b, c, d, e) = (
            f.add("a")?,
            f.add("b")?,
            f.add("c")?,
            f.add("d")?,
            f.add("e")?,
        );
        f.col.link_notes(c, b, LinkKind::Sibling, &f.clock)?;
        f.col.link_notes(b, a, LinkKind::Sibling, &f.clock)?;
        f.col.link_notes(d, e, LinkKind::Prerequisite, &f.clock)?;
        f.col.link_notes(e, d, LinkKind::Reference, &f.clock)?;
        let links = f.col.study_links()?;
        assert_eq!(
            [a, b, c].map(|n| links.sibling_group(n)),
            [a, a, a],
            "siblings group transitively"
        );
        assert_eq!(links.sibling_group(d), d);
        assert!(!links.introduces(d), "d waits for e");
        assert!(links.introduces(e));

        f.col
            .anki_connection()
            .execute("UPDATE cards SET type = 2, queue = 2 WHERE nid = ?1", [e])?;
        assert!(f.col.study_links()?.introduces(d));
        // A link to a note that is gone holds nothing back.
        f.col.link_notes(c, e, LinkKind::Prerequisite, &f.clock)?;
        f.col
            .anki_connection()
            .execute("UPDATE cards SET type = 0, queue = 0 WHERE nid = ?1", [e])?;
        assert!(!f.col.study_links()?.introduces(c));
        f.col.delete_notes(&[e], &f.clock)?;
        assert!(f.col.study_links()?.introduces(c));
        assert!(
            f.col
                .note_links(c)?
                .iter()
                .all(|l| l.kind == LinkKind::Sibling)
        );
        Ok(())
    }

    #[test]
    fn links_follow_a_note_whose_id_changes() -> MataResult<()> {
        let mut f = fixture()?;
        let (a, b) = (f.add("a")?, f.add("b")?);
        f.col.link_notes(a, b, LinkKind::Prerequisite, &f.clock)?;
        let conn = f.col.anki_connection();
        // What an import that had to renumber b does; the trigger repoints the link.
        let moved = b + 1_000;
        conn.execute("UPDATE cards SET nid = ?2 WHERE nid = ?1", (b, moved))?;
        conn.execute(
            "INSERT INTO notes SELECT ?2, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data FROM notes WHERE id = ?1",
            (b, moved),
        )?;
        conn.execute("DELETE FROM notes WHERE id = ?1", [b])?;
        assert_eq!(f.col.note_links(a)?[0].dst_note_id, moved);

        // Without the trigger (Anki wrote the move), conversion repoints it, idempotently.
        conn.execute("UPDATE mata.note_links SET dst_note_id = ?1", [b])?;
        crate::format::convert(conn)?;
        crate::format::convert(conn)?;
        assert_eq!(f.col.note_links(a)?[0].dst_note_id, moved);
        let lusn: i64 = conn.query_row("SELECT lusn FROM mata.note_links", [], |r| r.get(0))?;
        assert_eq!(lusn, -1);
        Ok(())
    }
}
