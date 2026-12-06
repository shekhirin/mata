//! One-way backup (`mata_sync::backup`) of a Mata sync server to a second, AnkiWeb-like
//! server, while a device keeps syncing with the Mata server: it adds and deletes notes,
//! reviews, writes and deletes media, and now and then wipes its collection and
//! full-uploads it (a reset, or a bug). The backup link loses requests and replies,
//! replays them and restarts the backup server; some blocked backups get approved.
//!
//! Invariants: a backup leaves the Mata server's collection and media byte-identical;
//! the backup server only ever holds a collection the guard cleared or someone approved,
//! and exactly the snapshot after an upload reports success; it never loses a media
//! file, holds only bytes the Mata server once had, and after a mirror reports success
//! holds every Mata server file as it is.

use std::collections::{BTreeMap, BTreeSet};

use mata_core::{
    Clock, Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore, MediaStore,
    NewNote, Rng, TemplateSpec, export_sqlite_bytes, replace_from_sqlite_bytes,
};
use mata_sync::backup::{
    BackupError, ShrinkLimit, Snapshot, Summary, Verdict, guard, upload_snapshot,
};
use mata_sync::client::{ClientError, ClientMediaState};
use mata_sync::memory::InMemorySyncServer;
use mata_sync::{
    MirrorMediaState, SyncClient, SyncEndpoint, SyncRequest, SyncResponse, SyncTransport,
    TransportError,
};

/// A media folder by file name.
type Files = BTreeMap<String, Vec<u8>>;

const USER: &str = "alice";
const PASSWORD: &str = "pw";
const STEPS: usize = 80;
/// A tenth: wide enough that single deletions pass and a wipe does not.
const SHRINK_PER_MILLE: u16 = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Backup {
    Faithful,
    /// Uploads whatever the guard says.
    Unguarded,
    /// Backs media up with an ordinary two-way media sync.
    TwoWayMedia,
    /// Trusts an upload's acknowledgement over a link that drops uploads.
    Unverified,
}

/// The backup server as seen over the internet: requests and replies get lost, requests
/// arrive twice, and the server restarts mid-session.
struct LossyLink<'a> {
    server: &'a mut InMemorySyncServer,
    rng: &'a mut DeterministicRng,
    swallow_uploads: bool,
}

impl SyncTransport for LossyLink<'_> {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        if self.swallow_uploads && request.endpoint == SyncEndpoint::Upload {
            return Ok(SyncResponse::ok(b"OK"));
        }
        match self.rng.next_range_u64(16) {
            0 => Err(TransportError::Disconnected("request lost".into())),
            1 => {
                self.server.handle(request);
                Err(TransportError::Disconnected("reply lost".into()))
            }
            2 => {
                self.server.handle(SyncRequest {
                    endpoint: request.endpoint,
                    header: request.header.clone(),
                    body: request.body.clone(),
                });
                Ok(self.server.handle(request))
            }
            3 => {
                self.server.restart();
                Ok(self.server.handle(request))
            }
            _ => Ok(self.server.handle(request)),
        }
    }
}

struct Device {
    col: Collection,
    media: InMemoryMediaStore,
    media_state: ClientMediaState,
    client: SyncClient,
    notetype: i64,
    notes: Vec<i64>,
}

fn files(media: &dyn MediaStore) -> Result<Files, String> {
    let mut out = BTreeMap::new();
    for name in media.list_media().map_err(|e| e.to_string())? {
        if let Some(bytes) = media.get_media(&name).map_err(|e| e.to_string())? {
            out.insert(name, bytes);
        }
    }
    Ok(out)
}

/// What the backup server holds: its collection's summary (if it has one) and media.
fn held(ankiweb: &mut InMemorySyncServer) -> Result<(Option<Summary>, Files), String> {
    if !ankiweb.users.contains_key(USER) {
        return Ok((None, BTreeMap::new()));
    }
    let user = ankiweb.user_mut(USER).map_err(|e| e.to_string())?;
    let summary = Summary::of(&user.col).map_err(|e| e.to_string())?;
    Ok((Some(summary), files(&user.media)?))
}

pub fn run_ankiweb_backup(seed: u64) -> Result<(), String> {
    simulate(seed, Backup::Faithful)
}

fn simulate(seed: u64, backup: Backup) -> Result<(), String> {
    let e = |what: &'static str| move |err: ClientError| format!("{what}: {err}");
    let mut rng = DeterministicRng::from_seed(seed ^ 0xBAC0_0000_0000_0001);
    let mut clock = DeterministicClock::new(1_790_000_000_000);
    let mut mata = InMemorySyncServer::new(clock.clone(), seed, 1);
    mata.add_user(USER, PASSWORD).map_err(|e| e.to_string())?;
    let mut ankiweb = InMemorySyncServer::new(clock.clone(), seed ^ 1, 1);
    ankiweb
        .add_user(USER, PASSWORD)
        .map_err(|e| e.to_string())?;
    let limit = ShrinkLimit::from_per_mille(SHRINK_PER_MILLE).map_err(|e| e.to_string())?;

    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let notetype = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".into(),
                qfmt: "{{Front}}".into(),
                afmt: "{{Back}}".into(),
            }],
            &clock,
        )
        .map_err(|e| e.to_string())?
        .id;
    let client =
        SyncClient::login(&mut mata, USER, PASSWORD, "device").map_err(e("device login"))?;
    client
        .full_upload(&mut mata, &mut col, &clock)
        .map_err(e("seed upload"))?;
    let mut device = Device {
        col,
        media: InMemoryMediaStore::new(),
        media_state: ClientMediaState::default(),
        client,
        notetype,
        notes: Vec::new(),
    };

    let backup_client = loop {
        let mut link = LossyLink {
            server: &mut ankiweb,
            rng: &mut rng,
            swallow_uploads: false,
        };
        match SyncClient::login(&mut link, USER, PASSWORD, "mata-server-backup") {
            Ok(client) => break client,
            Err(ClientError::Transport(_)) => continue,
            Err(err) => return Err(format!("backup login: {err}")),
        }
    };
    // What the backup server holds as far as the backup knows: the guard's reference.
    let mut baseline: Option<Summary> = None;
    let mut permitted: BTreeSet<[u8; 32]> = BTreeSet::new();
    // The backup server's account starts with a fresh collection, which it may keep.
    ankiweb.user_mut(USER).map_err(|e| e.to_string())?;
    permitted.extend(held(&mut ankiweb)?.0.map(|s| s.digest));
    let mut mirror = MirrorMediaState::default();
    let mut two_way = ClientMediaState::default();
    let mut versions: BTreeMap<String, BTreeSet<Vec<u8>>> = BTreeMap::new();
    let mut ankiweb_names: BTreeSet<String> = BTreeSet::new();

    for step in 0..STEPS {
        clock.advance_ms(1 + rng.next_range_u64(3_600_000) as i64);
        mata.clock = clock.clone();
        ankiweb.clock = clock.clone();
        let label = format!("seed {seed} step {step}");
        match rng.next_range_u64(10) {
            0..=4 => device_edits(&mut device, &mut mata, &mut clock, &mut rng)
                .map_err(|err| format!("{label}: {err}"))?,
            5 => {
                // Reset: the device empties its collection and replaces the server's.
                let ids = std::mem::take(&mut device.notes);
                device
                    .col
                    .delete_notes(&ids, &clock)
                    .map_err(|e| e.to_string())?;
                device
                    .col
                    .anki_connection()
                    .execute("DELETE FROM revlog", [])
                    .map_err(|e| e.to_string())?;
                device
                    .client
                    .full_upload(&mut mata, &mut device.col, &clock)
                    .map_err(e("reset upload"))?;
            }
            _ => {
                let user = mata.user_mut(USER).map_err(|e| e.to_string())?;
                for (name, bytes) in files(&user.media)? {
                    versions.entry(name).or_default().insert(bytes);
                }
                let before_col = export_sqlite_bytes(&user.col).map_err(|e| e.to_string())?;
                let before_media = files(&user.media)?;
                let snapshot =
                    Snapshot::capture(&user.col, &clock).map_err(|e| format!("{label}: {e}"))?;
                let verdict = guard(baseline.as_ref(), snapshot.summary(), limit);
                let approved = match &verdict {
                    Verdict::Unchanged => false,
                    Verdict::Clear => true,
                    Verdict::Blocked { .. } => rng.next_range_u64(2) == 0,
                };
                if approved {
                    permitted.insert(snapshot.summary().digest);
                }
                let mut link = LossyLink {
                    server: &mut ankiweb,
                    rng: &mut rng,
                    swallow_uploads: backup == Backup::Unverified,
                };
                let upload =
                    approved || (backup == Backup::Unguarded && verdict != Verdict::Unchanged);
                let uploaded = if !upload {
                    None
                } else if backup == Backup::Unverified {
                    let mut copy = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
                    replace_from_sqlite_bytes(&mut copy, snapshot.sqlite())
                        .map_err(|e| e.to_string())?;
                    Some(
                        backup_client
                            .full_upload(&mut link, &mut copy, &clock)
                            .map_err(BackupError::from),
                    )
                } else {
                    Some(upload_snapshot(
                        &backup_client,
                        &mut link,
                        &snapshot,
                        &clock,
                    ))
                };
                let mirrored = if backup == Backup::TwoWayMedia {
                    backup_client.sync_media(&mut link, &mut user.media, &mut two_way)
                } else {
                    backup_client.mirror_media(&mut link, &user.media, &mut mirror, &mut |_| {})
                };
                let user = mata.user_mut(USER).map_err(|e| e.to_string())?;
                if export_sqlite_bytes(&user.col).map_err(|e| e.to_string())? != before_col {
                    return Err(format!(
                        "{label}: the backup changed the Mata server's collection"
                    ));
                }
                if files(&user.media)? != before_media {
                    return Err(format!(
                        "{label}: the backup changed the Mata server's media"
                    ));
                }
                let (summary, media) = held(&mut ankiweb)?;
                match uploaded {
                    Some(Ok(())) => {
                        if summary.as_ref().map(|s| s.digest) != Some(snapshot.summary().digest) {
                            return Err(format!(
                                "{label}: an upload reported success but the backup holds other content"
                            ));
                        }
                        baseline = Some(snapshot.summary().clone());
                    }
                    Some(Err(
                        BackupError::Client(ClientError::Transport(_)) | BackupError::Mismatch,
                    ))
                    | None => {}
                    Some(Err(err)) => return Err(format!("{label}: upload: {err}")),
                }
                if let Some(summary) = &summary
                    && !permitted.contains(&summary.digest)
                {
                    return Err(format!(
                        "{label}: the backup holds a collection nobody cleared or approved"
                    ));
                }
                if let Some(lost) = ankiweb_names.iter().find(|n| !media.contains_key(*n)) {
                    return Err(format!("{label}: the backup lost media file {lost}"));
                }
                for (name, bytes) in &media {
                    if !versions.get(name).is_some_and(|v| v.contains(bytes)) {
                        return Err(format!(
                            "{label}: the backup holds bytes of {name} the Mata server never had"
                        ));
                    }
                }
                ankiweb_names = media.keys().cloned().collect();
                match mirrored {
                    Ok(()) => {
                        if let Some((name, _)) =
                            before_media.iter().find(|(n, b)| media.get(*n) != Some(*b))
                        {
                            return Err(format!(
                                "{label}: a mirror reported success without {name}"
                            ));
                        }
                    }
                    Err(ClientError::Transport(_) | ClientError::MediaSanityFailed) => {}
                    Err(err) => return Err(format!("{label}: mirror: {err}")),
                }
            }
        }
    }
    Ok(())
}

fn device_edits(
    device: &mut Device,
    mata: &mut InMemorySyncServer,
    clock: &mut DeterministicClock,
    rng: &mut DeterministicRng,
) -> Result<(), String> {
    for _ in 0..=rng.next_range_u64(4) {
        // Note and review ids are millisecond timestamps.
        clock.advance_ms(1);
        match rng.next_range_u64(6) {
            0..=2 => {
                let fields = vec![format!("w{}", clock.now_epoch_ms()), "back".to_string()];
                let (note, cards) = device
                    .col
                    .add_note(
                        &NewNote {
                            deck_id: 1,
                            notetype_id: device.notetype,
                            fields: &fields,
                            tags: &[],
                            allow_duplicate: false,
                        },
                        &*clock,
                        rng,
                    )
                    .map_err(|e| e.to_string())?;
                device.notes.push(note.id);
                device
                    .col
                    .anki_connection()
                    .execute(
                        "INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
                         VALUES (?1, ?2, -1, 3, 1, 0, 2500, 1000, 0)",
                        (clock.now_epoch_ms(), cards[0].id),
                    )
                    .map_err(|e| e.to_string())?;
            }
            3 if !device.notes.is_empty() => {
                let at = rng.next_range_u64(device.notes.len() as u64) as usize;
                let id = device.notes.swap_remove(at);
                device
                    .col
                    .delete_notes(&[id], clock)
                    .map_err(|e| e.to_string())?;
            }
            4 => {
                let name = format!("m{}.mp3", rng.next_range_u64(6));
                device
                    .media
                    .put_media(&name, format!("{}", clock.now_epoch_ms()).as_bytes())
                    .map_err(|e| e.to_string())?;
            }
            _ => {
                let name = format!("m{}.mp3", rng.next_range_u64(6));
                device
                    .media
                    .delete_media(&name)
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    mata.clock = clock.clone();
    device
        .client
        .sync(mata, &mut device.col, clock, rng)
        .map_err(|e| format!("device sync: {e}"))?;
    device
        .client
        .sync_media(mata, &mut device.media, &mut device.media_state)
        .map_err(|e| format!("device media sync: {e}"))?;
    Ok(())
}

fn caught(backup: Backup, name: &str) -> Result<(), String> {
    if (0..16).any(|seed| simulate(seed, backup).is_err()) {
        Ok(())
    } else {
        Err(format!("{name}: went unnoticed"))
    }
}

/// A backup that skips the guard must be caught uploading a blocked snapshot.
pub fn canary_backup_unguarded_detected() -> Result<(), String> {
    caught(Backup::Unguarded, "canary_backup_unguarded_detected")
}

/// Backing media up with a two-way sync must be caught changing the source's folder or
/// deleting backed-up files.
pub fn canary_backup_two_way_media_detected() -> Result<(), String> {
    caught(Backup::TwoWayMedia, "canary_backup_two_way_media_detected")
}

/// Trusting an upload's acknowledgement must be caught when the server dropped it.
pub fn canary_backup_unverified_upload_detected() -> Result<(), String> {
    caught(
        Backup::Unverified,
        "canary_backup_unverified_upload_detected",
    )
}
