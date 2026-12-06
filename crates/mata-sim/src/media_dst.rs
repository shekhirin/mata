//! The media index (`mata_core::format::media`) between three devices and a Mata sync
//! server, over a link that loses requests and replies, duplicates them, and restarts the
//! server. Devices add media through Mata (where names that one filesystem would store
//! as a single file are refused), and other apps add, edit in place and delete files
//! behind Mata's back. Each sync is what the apps do: the media index scans the folder,
//! the collection and the Mata layer sync (which carries the index's `media_files`), then
//! media sync runs on the index's hashes and the index records what it wrote. Apps on
//! the server (`mata-server`'s AnkiConnect daemon, a shell) also edit the server's folder
//! behind its media index, in place and at the same size, so only the index's stamps
//! tell the edit apart.
//!
//! Invariants:
//! - throughout: a device tombstones only names it once had on disk; a file another
//!   device shared but this one has not downloaded is never taken for a deletion;
//! - throughout: every file media sync reports removing is gone from the folder, so a
//!   server deletion never stays behind to be uploaded again (issue #69);
//! - throughout: Mata refuses a new name exactly when a live entry folds to it;
//! - once every device has synced without loss: every folder equals the server's, so a
//!   same-name edit, on a device or on the server, reached every device, and every
//!   device's index describes its folder
//!   exactly, so the shared hashes agree everywhere.

use std::collections::{BTreeMap, BTreeSet};

use mata_core::format::media::{fold_key, scan};
use mata_core::{
    Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore, MataResult, MediaApplied,
    MediaIndexError, MediaStamp, MediaStore, Rng, media_sha1,
};
use mata_sync::client::{ClientError, ClientMediaState};
use mata_sync::memory::InMemorySyncServer;
use mata_sync::{SyncClient, SyncRequest, SyncResponse, SyncTransport, TransportError};

const DEVICES: usize = 3;
const USER: &str = "alice";
const PASSWORD: &str = "pw";
const SERVER_NAME: &str = "sim";
const STEPS: u64 = 120;
/// Faultless rounds after the run: one carries every device's last change to the
/// server and one brings it to every other device. A download is recorded in the index
/// after that sync's layer exchange, so the entries it restamped leave with the next
/// sync (the third round) and reach the devices that synced before it in the fourth.
const HEAL_ROUNDS: usize = 4;
/// Names devices and other apps pick from: case variants of one another, an NFC name and
/// its NFD spelling (which Mata refuses), so collisions are common.
const NAMES: &[&str] = &[
    "a.png", "A.png", "b.mp3", "B.MP3", "c.jpg", "é.png", "é.png",
];
/// Names another app may create: Anki's sync server refuses NFD names, so a real folder
/// holding one would never sync whatever Mata did.
const FOREIGN_NAMES: &[&str] = &["a.png", "A.png", "b.mp3", "B.MP3", "c.jpg", "é.png"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// Tombstones every live entry not on disk, as an index that cannot tell a file not
    /// yet downloaded from a deleted one would.
    TombstoneMissing,
    /// Media sync trusts its own size-and-mtime cache instead of the index's hashes, as
    /// Anki does, so an in-place edit is never uploaded.
    StaleClientScan,
    /// Media sync's deletions report success but leave the file, as Anki's client does
    /// for a batch whose first file is already gone (issue #69).
    DeletionsLeftOnDisk,
    /// The server's in-place edits leave the file's stamp where it was, so the server's
    /// index, which rehashes only files whose stamp moved, never sees them.
    ServerEditKeepsStamp,
}

/// The folder media sync writes to, which loses its deletions under
/// `Fault::DeletionsLeftOnDisk`.
struct SyncFolder<'a> {
    media: &'a mut InMemoryMediaStore,
    keeps_deleted: bool,
}

impl MediaStore for SyncFolder<'_> {
    fn put_media(&mut self, filename: &str, bytes: &[u8]) -> MataResult<()> {
        self.media.put_media(filename, bytes)
    }
    fn get_media(&self, filename: &str) -> MataResult<Option<Vec<u8>>> {
        self.media.get_media(filename)
    }
    fn list_media(&self) -> MataResult<Vec<String>> {
        self.media.list_media()
    }
    fn delete_media(&mut self, filename: &str) -> MataResult<bool> {
        if self.keeps_deleted {
            return Ok(self.media.get_media(filename)?.is_some());
        }
        self.media.delete_media(filename)
    }
    fn list_media_stamped(&self) -> MataResult<Vec<(String, MediaStamp)>> {
        self.media.list_media_stamped()
    }
    fn media_stamp(&self, filename: &str) -> MataResult<Option<MediaStamp>> {
        self.media.media_stamp(filename)
    }
}

struct LossyLink<'a> {
    server: &'a mut InMemorySyncServer,
    rng: &'a mut DeterministicRng,
    faults: bool,
}

impl SyncTransport for LossyLink<'_> {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        let fault = if self.faults {
            self.rng.next_range_u64(10)
        } else {
            9
        };
        match fault {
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

fn s(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Lost messages are expected under faults, and so is the server refusing a session a
/// restart or a duplicated request ended (409); the client retries on the next sync.
fn tolerate<T>(
    result: Result<T, ClientError>,
    what: &str,
    faults: bool,
) -> Result<Option<T>, String> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(ClientError::Transport(_)) | Err(ClientError::Http { status: 409, .. }) if faults => {
            Ok(None)
        }
        Err(err) => Err(format!("{what}: {err}")),
    }
}

struct Device {
    col: Collection,
    media: InMemoryMediaStore,
    media_state: ClientMediaState,
    /// Every name this device's folder ever held: the only names it may tombstone.
    materialized: BTreeSet<String>,
}

impl Device {
    fn put(&mut self, name: &str, bytes: &[u8]) -> Result<(), String> {
        self.media.put_media(name, bytes).map_err(s)?;
        self.materialized.insert(name.to_string());
        Ok(())
    }

    /// Pending local tombstones (not yet exchanged) for names this device never had.
    fn foreign_tombstones(&self) -> Result<Vec<String>, String> {
        let conn = self.col.anki_connection();
        let mut stmt = conn
            .prepare(
                "SELECT name FROM mata.media_files WHERE deleted = 1 AND lusn = -1 ORDER BY name",
            )
            .map_err(s)?;
        let names: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .map_err(s)?
            .collect::<Result<_, _>>()
            .map_err(s)?;
        Ok(names
            .into_iter()
            .filter(|n| !self.materialized.contains(n))
            .collect())
    }

    /// Live index entries as (name, hex SHA-1).
    fn live_index(&self) -> Result<BTreeMap<String, Vec<u8>>, String> {
        let conn = self.col.anki_connection();
        let mut stmt = conn
            .prepare("SELECT name, sha1 FROM mata.media_files WHERE deleted = 0")
            .map_err(s)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .map_err(s)?
            .collect::<Result<_, _>>()
            .map_err(s)?;
        Ok(rows)
    }
}

/// One app sync. Returns an error only for outcomes the invariants forbid.
#[allow(clippy::too_many_arguments)]
fn sync_device(
    client: &SyncClient,
    dev: &mut Device,
    transport: &mut LossyLink<'_>,
    clock: &DeterministicClock,
    rng: &mut DeterministicRng,
    fault: Fault,
) -> Result<(), String> {
    let faults = transport.faults;
    let scanned = scan(dev.col.media_disk_state().map_err(s)?, &dev.media).map_err(s)?;
    let report = dev.col.apply_media_scan(&scanned, clock).map_err(s)?;
    if fault == Fault::TombstoneMissing {
        for name in &report.missing {
            dev.col.forget_media(name, clock).map_err(s)?;
        }
    }
    let foreign = dev.foreign_tombstones()?;
    if !foreign.is_empty() {
        return Err(format!(
            "tombstoned files it never had: {foreign:?} (missing were {:?})",
            report.missing
        ));
    }
    match fault {
        Fault::StaleClientScan => {
            // Keep the hash media sync saw before for every file it knew, stamp moved or not.
            let previous = dev.media_state.scanned.clone();
            dev.media_state.adopt_scan(&scanned.on_disk);
            for (name, seen) in previous {
                if let Some(now) = dev.media_state.scanned.get_mut(&name) {
                    now.sha1 = seen.sha1;
                }
            }
        }
        Fault::None
        | Fault::TombstoneMissing
        | Fault::DeletionsLeftOnDisk
        | Fault::ServerEditKeepsStamp => dev.media_state.adopt_scan(&scanned.on_disk),
    }

    let synced = tolerate(
        client.sync(transport, &mut dev.col, clock, rng),
        "sync",
        faults,
    )?;
    if synced.is_some() {
        tolerate(
            client.sync_layer(transport, &dev.col, SERVER_NAME, clock),
            "layer",
            faults,
        )?;
    }

    let mut applied: Vec<MediaApplied> = Vec::new();
    let mut folder = SyncFolder {
        media: &mut dev.media,
        keeps_deleted: fault == Fault::DeletionsLeftOnDisk,
    };
    let media = client.sync_media_logged(
        transport,
        &mut folder,
        &mut dev.media_state,
        &mut |_| {},
        &mut applied,
    );
    for change in &applied {
        match change {
            MediaApplied::Written { name, .. } => {
                dev.materialized.insert(name.clone());
            }
            MediaApplied::Removed { name } => {
                if dev.media.get_media(name).map_err(s)?.is_some() {
                    return Err(format!(
                        "media sync removed {name:?} but it is still on disk"
                    ));
                }
            }
        }
    }
    dev.col.apply_media_sync(&applied, clock).map_err(s)?;
    tolerate(media, "media sync", faults)?;
    Ok(())
}

pub fn run_media_index_sync(seed: u64) -> Result<(), String> {
    simulate(seed, Fault::None)
}

fn pick<'a>(rng: &mut DeterministicRng, names: &[&'a str]) -> &'a str {
    names[rng.next_range_u64(names.len() as u64) as usize]
}

fn simulate(seed: u64, fault: Fault) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x3ED1_A000_0000_0001);
    let mut clock = DeterministicClock::new(1_790_000_000_000);
    let mut server = InMemorySyncServer::new(clock.clone(), seed, 1);
    server.add_user(USER, PASSWORD).map_err(s)?;
    let clients: Vec<SyncClient> = (0..DEVICES)
        .map(|i| {
            SyncClient::login(&mut server, USER, PASSWORD, format!("device-{i}").as_str())
                .map_err(s)
        })
        .collect::<Result<_, _>>()?;

    let mut first = Collection::open_in_memory(&clock).map_err(s)?;
    {
        let mut t = LossyLink {
            server: &mut server,
            rng: &mut rng,
            faults: false,
        };
        clients[0]
            .full_upload(&mut t, &mut first, &clock)
            .map_err(s)?;
    }
    let mut cols = vec![first];
    for client in &clients[1..] {
        let mut col = Collection::open_in_memory(&clock).map_err(s)?;
        let mut t = LossyLink {
            server: &mut server,
            rng: &mut rng,
            faults: false,
        };
        client.full_download(&mut t, &mut col).map_err(s)?;
        cols.push(col);
    }
    let mut devices: Vec<Device> = cols
        .into_iter()
        .map(|col| Device {
            col,
            media: InMemoryMediaStore::new(),
            media_state: ClientMediaState::default(),
            materialized: BTreeSet::new(),
        })
        .collect();

    for step in 0..STEPS {
        clock.advance_ms(1 + rng.next_range_u64(3_000) as i64);
        server.clock = clock.clone();
        let label = format!("seed {seed} step {step}");
        let device = rng.next_range_u64(DEVICES as u64) as usize;
        let content = format!("d{device}s{step}").into_bytes();
        let dev = &mut devices[device];
        match rng.next_range_u64(11) {
            0..=2 => {
                let name = pick(&mut rng, NAMES);
                let rivals: Vec<String> = dev
                    .live_index()?
                    .into_keys()
                    .filter(|n| n != name && fold_key(n) == fold_key(name))
                    .collect();
                match dev.col.store_media(&mut dev.media, name, &content, &clock) {
                    Ok(_) if rivals.is_empty() => dev.materialized.insert(name.to_string()),
                    Ok(_) => return Err(format!("{label}: {name:?} stored beside {rivals:?}")),
                    Err(MediaIndexError::NameCollision(c)) if rivals.contains(&c.existing) => false,
                    Err(MediaIndexError::NotNfc { .. })
                        if rivals.is_empty() && name.starts_with('e') =>
                    {
                        false
                    }
                    Err(err) => {
                        return Err(format!(
                            "{label}: storing {name:?} beside {rivals:?}: {err}"
                        ));
                    }
                };
            }
            3 => {
                // Another app edits a file in place, under the same name.
                let names = dev.media.list_media().map_err(s)?;
                if !names.is_empty() {
                    let name = names[rng.next_range_u64(names.len() as u64) as usize].clone();
                    dev.put(&name, &content)?;
                }
            }
            4 => {
                let name = pick(&mut rng, FOREIGN_NAMES);
                dev.put(name, &content)?;
            }
            5 => {
                let names = dev.media.list_media().map_err(s)?;
                if !names.is_empty() {
                    let name = &names[rng.next_range_u64(names.len() as u64) as usize];
                    if rng.next_range_u64(2) == 0 {
                        dev.col
                            .remove_media(&mut dev.media, name, &clock)
                            .map_err(s)?;
                    } else {
                        dev.media.delete_media(name).map_err(s)?;
                    }
                }
            }
            6 => {
                // An app on the server edits or deletes one of its files.
                let media = &mut server.user_mut(USER).map_err(s)?.media;
                let names = media.list_media().map_err(s)?;
                if !names.is_empty() {
                    let name = &names[rng.next_range_u64(names.len() as u64) as usize];
                    if rng.next_range_u64(4) == 0 {
                        media.delete_media(name).map_err(s)?;
                    } else {
                        let mut bytes = media
                            .get_media(name)
                            .map_err(s)?
                            .ok_or_else(|| format!("{label}: server lost {name:?}"))?;
                        let at = rng.next_range_u64(bytes.len() as u64) as usize;
                        bytes[at] = bytes[at].wrapping_add(1);
                        if fault == Fault::ServerEditKeepsStamp {
                            media.overwrite_keeping_stamp(name, &bytes).map_err(s)?;
                        } else {
                            media.put_media(name, &bytes).map_err(s)?;
                        }
                    }
                }
            }
            _ => {
                // Session keys come from this: every sync draws its own.
                let mut sync_rng = DeterministicRng::from_seed(rng.next_u64());
                let mut t = LossyLink {
                    server: &mut server,
                    rng: &mut rng,
                    faults: true,
                };
                sync_device(&clients[device], dev, &mut t, &clock, &mut sync_rng, fault)
                    .map_err(|e| format!("{label}: device {device}: {e}"))?;
            }
        }
    }

    for round in 0..HEAL_ROUNDS {
        for (device, dev) in devices.iter_mut().enumerate() {
            // Whole seconds apart: the index merges on second-resolution `mod`.
            clock.advance_ms(1_000);
            server.clock = clock.clone();
            let mut sync_rng = DeterministicRng::from_seed(rng.next_u64());
            let mut t = LossyLink {
                server: &mut server,
                rng: &mut rng,
                faults: false,
            };
            sync_device(&clients[device], dev, &mut t, &clock, &mut sync_rng, fault)
                .map_err(|e| format!("seed {seed} heal {round}: device {device}: {e}"))?;
        }
    }
    let server_media = folder(&server.user_mut(USER).map_err(s)?.media)?;
    for (device, dev) in devices.iter().enumerate() {
        let label = format!("seed {seed} healed: device {device}");
        let on_disk = folder(&dev.media)?;
        if on_disk != server_media {
            return Err(format!(
                "{label}: folder {on_disk:?} differs from the server's {server_media:?}"
            ));
        }
        let hashed: BTreeMap<String, Vec<u8>> = on_disk
            .iter()
            .map(|(name, bytes)| (name.clone(), media_sha1(bytes).to_vec()))
            .collect();
        let index = dev.live_index()?;
        if index != hashed {
            return Err(format!(
                "{label}: index {index:?} does not describe its folder {hashed:?}"
            ));
        }
    }
    Ok(())
}

fn folder(store: &dyn MediaStore) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut files = BTreeMap::new();
    for name in store.list_media().map_err(s)? {
        let bytes = store
            .get_media(&name)
            .map_err(s)?
            .ok_or_else(|| format!("{name:?} vanished"))?;
        files.insert(name, bytes);
    }
    Ok(files)
}

fn canary(name: &str, fault: Fault, what: &str) -> Result<(), String> {
    if (0..16).any(|seed| simulate(seed, fault).is_err()) {
        Ok(())
    } else {
        Err(format!("{name}: {what} went unnoticed"))
    }
}

/// An index that takes a file not yet downloaded for a deleted one must be caught.
pub fn canary_media_missing_tombstoned_detected() -> Result<(), String> {
    canary(
        "canary_media_missing_tombstoned_detected",
        Fault::TombstoneMissing,
        "tombstoning undownloaded files",
    )
}

/// Media sync that reports a deletion it left on disk must be caught.
pub fn canary_media_deletion_left_on_disk_detected() -> Result<(), String> {
    canary(
        "canary_media_deletion_left_on_disk_detected",
        Fault::DeletionsLeftOnDisk,
        "leaving a server deletion on disk",
    )
}

/// A server whose index misses an in-place edit to its folder must be caught.
pub fn canary_media_server_edit_unstamped_detected() -> Result<(), String> {
    canary(
        "canary_media_server_edit_unstamped_detected",
        Fault::ServerEditKeepsStamp,
        "a server folder edit its index never saw",
    )
}

/// Media sync that never sees an in-place edit must be caught.
pub fn canary_media_same_name_edit_lost_detected() -> Result<(), String> {
    canary(
        "canary_media_same_name_edit_lost_detected",
        Fault::StaleClientScan,
        "losing a same-name edit",
    )
}
