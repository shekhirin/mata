//! Study-day records (`mata_core::study_days`) exchanged between three devices and a Mata
//! sync server, with skewed device clocks and full-sync replacement of a device's Anki DB:
//! `study_days` passes whole snapshots over a network that drops, duplicates and reorders
//! them; `study_days_sync` runs the real `/mata/v1/study-days` client and server over a
//! link that loses requests and replies, replays them, and restarts the server.
//!
//! Invariants: a replica only ever holds sightings some device made, and each day it holds
//! only improves; once every device has exchanged with the server without loss, every
//! replica holds the same days, which are the earliest tracked day and, per day, the
//! sighting that ranks first over all sightings ever made.

use std::collections::BTreeMap;

use mata_core::{
    Clock, Collection, DeterministicClock, DeterministicRng, MataResult, Rng, SidecarStore,
    StudyDay, StudyDayRecord, StudyDays, export_sqlite_bytes, replace_from_sqlite_bytes,
};
use mata_sync::memory::InMemorySyncServer;
use mata_sync::{SyncClient, SyncRequest, SyncResponse, SyncTransport, TransportError};

const DEVICES: usize = 3;
const SERVER: usize = DEVICES;
const DAY_MS: i64 = 86_400_000;

type Merge = fn(&SidecarStore, &StudyDays) -> MataResult<bool>;

fn merge_correctly(store: &SidecarStore, update: &StudyDays) -> MataResult<bool> {
    store.merge_study_days(update)
}

/// A message in flight: a replica's whole snapshot, bound for `to`.
struct Message {
    to: usize,
    from: usize,
    days: StudyDays,
}

fn snapshot(col: &Collection) -> Result<Option<StudyDays>, String> {
    col.sidecar().study_days().map_err(|e| e.to_string())
}

pub fn run_study_days(seed: u64) -> Result<(), String> {
    simulate(seed, merge_correctly)
}

fn simulate(seed: u64, merge: Merge) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x57D7_DA75_0000_0001);
    let mut clock = DeterministicClock::new(1_790_000_000_000);
    let mut replicas: Vec<Collection> = (0..=SERVER)
        .map(|_| Collection::open_in_memory(&clock).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    // Per-device clock skew, so devices disagree on the time and the current day.
    let skew: Vec<i64> = (0..DEVICES)
        .map(|_| rng.next_range_u64(2 * DAY_MS as u64) as i64 - DAY_MS)
        .collect();
    let mut sightings: Vec<StudyDayRecord> = Vec::new();
    let mut held: Vec<BTreeMap<StudyDay, StudyDayRecord>> = vec![BTreeMap::new(); SERVER + 1];
    let mut in_flight: Vec<Message> = Vec::new();
    let mut anki_snapshot: Option<(usize, Vec<u8>)> = None;

    for step in 0..120 {
        clock.advance_ms(rng.next_range_u64(DAY_MS as u64 / 3) as i64);
        let label = format!("seed {seed} step {step}");
        match rng.next_range_u64(10) {
            0..=3 => {
                let device = rng.next_range_u64(DEVICES as u64) as usize;
                let now = clock.now_epoch_ms() + skew[device];
                let record = StudyDayRecord {
                    day: StudyDay((now / DAY_MS) as i32),
                    cards_left: rng.next_range_u64(6) as u32,
                    observed_at_ms: now,
                };
                sightings.push(record);
                merge(
                    replicas[device].sidecar(),
                    &StudyDays::observed(record).map_err(|e| e.to_string())?,
                )
                .map_err(|e| format!("{label}: {e}"))?;
            }
            4 | 5 => {
                let device = rng.next_range_u64(DEVICES as u64) as usize;
                if let Some(days) = snapshot(&replicas[device])? {
                    in_flight.push(Message {
                        to: SERVER,
                        from: device,
                        days,
                    });
                }
            }
            6 | 7 if !in_flight.is_empty() => {
                // Any message may overtake the others.
                let msg = in_flight.remove(rng.next_range_u64(in_flight.len() as u64) as usize);
                deliver(&mut replicas, &mut in_flight, msg, merge)
                    .map_err(|e| format!("{label}: {e}"))?;
            }
            8 if !in_flight.is_empty() => {
                let at = rng.next_range_u64(in_flight.len() as u64) as usize;
                if rng.next_range_u64(2) == 0 {
                    in_flight.remove(at);
                } else {
                    let msg = &in_flight[at];
                    let copy = Message {
                        to: msg.to,
                        from: msg.from,
                        days: msg.days.clone(),
                    };
                    in_flight.push(copy);
                }
            }
            9 => {
                // A full-sync download replaces a device's Anki DB under its sidecar.
                let device = rng.next_range_u64(DEVICES as u64) as usize;
                match anki_snapshot.take() {
                    Some((_, bytes)) => replace_from_sqlite_bytes(&mut replicas[device], &bytes)
                        .map_err(|e| e.to_string())?,
                    None => {
                        anki_snapshot = Some((
                            device,
                            export_sqlite_bytes(&replicas[device]).map_err(|e| e.to_string())?,
                        ))
                    }
                }
            }
            _ => {}
        }
        check_step(
            &replicas.iter().collect::<Vec<_>>(),
            &sightings,
            &mut held,
            &label,
        )?;
    }

    // Heal the network: every device exchanges with the server without loss, twice, so
    // what one device sent reaches the others.
    in_flight.clear();
    for _ in 0..2 {
        for device in 0..DEVICES {
            if let Some(days) = snapshot(&replicas[device])? {
                deliver(
                    &mut replicas,
                    &mut in_flight,
                    Message {
                        to: SERVER,
                        from: device,
                        days,
                    },
                    merge,
                )?;
            }
            while let Some(msg) = in_flight.pop() {
                deliver(&mut replicas, &mut in_flight, msg, merge)?;
            }
        }
    }
    check_converged(
        &replicas.iter().collect::<Vec<_>>(),
        &sightings,
        &format!("seed {seed} healed"),
    )
}

/// The server answers every snapshot with its own merged one.
fn deliver(
    replicas: &mut [Collection],
    in_flight: &mut Vec<Message>,
    msg: Message,
    merge: Merge,
) -> Result<(), String> {
    merge(replicas[msg.to].sidecar(), &msg.days).map_err(|e| e.to_string())?;
    if msg.to == SERVER
        && let Some(days) = snapshot(&replicas[SERVER])?
    {
        in_flight.push(Message {
            to: msg.from,
            from: SERVER,
            days,
        });
    }
    Ok(())
}

fn check_step(
    replicas: &[&Collection],
    sightings: &[StudyDayRecord],
    held: &mut [BTreeMap<StudyDay, StudyDayRecord>],
    label: &str,
) -> Result<(), String> {
    for (replica, previous) in replicas.iter().zip(held.iter_mut()) {
        let Some(days) = snapshot(replica)? else {
            continue;
        };
        if !sightings.iter().any(|s| s.day == days.since) {
            return Err(format!(
                "{label}: tracking starts on day {}, which no device saw",
                days.since.0
            ));
        }
        for record in &days.records {
            if !sightings.contains(record) {
                return Err(format!(
                    "{label}: replica holds {record:?}, which no device saw"
                ));
            }
            if let Some(before) = previous.get(&record.day)
                && before.rank() < record.rank()
            {
                return Err(format!(
                    "{label}: day {} regressed from {before:?} to {record:?}",
                    record.day.0
                ));
            }
            previous.insert(record.day, *record);
        }
        if previous.len() != days.records.len() {
            return Err(format!("{label}: a replica lost a day it held"));
        }
    }
    Ok(())
}

fn check_converged(
    replicas: &[&Collection],
    sightings: &[StudyDayRecord],
    label: &str,
) -> Result<(), String> {
    let mut best: BTreeMap<StudyDay, StudyDayRecord> = BTreeMap::new();
    for s in sightings {
        let merged = match best.get(&s.day) {
            Some(held) => held.merged(*s).map_err(|e| e.to_string())?,
            None => *s,
        };
        best.insert(s.day, merged);
    }
    let expected = best.first_key_value().map(|(&since, _)| StudyDays {
        since,
        records: best.values().copied().collect(),
    });
    for (i, replica) in replicas.iter().enumerate() {
        let got = snapshot(replica)?;
        if got != expected {
            let who = if i == SERVER {
                "server".to_string()
            } else {
                format!("device {i}")
            };
            return Err(format!(
                "{label}: {who} holds {got:?}, expected {expected:?}"
            ));
        }
    }
    Ok(())
}

/// A merge that only fills in days it lacks (`ON CONFLICT DO NOTHING`) must be caught: a
/// better sighting of a day the server already holds never spreads.
pub fn canary_study_days_first_write_wins_detected() -> Result<(), String> {
    fn first_write_wins(store: &SidecarStore, update: &StudyDays) -> MataResult<bool> {
        let held: Vec<StudyDay> = store
            .study_days()?
            .map(|d| d.records.iter().map(|r| r.day).collect())
            .unwrap_or_default();
        let fresh = StudyDays {
            since: update.since,
            records: update
                .records
                .iter()
                .filter(|r| !held.contains(&r.day))
                .copied()
                .collect(),
        };
        store.merge_study_days(&fresh)
    }
    if (0..16).any(|seed| simulate(seed, first_write_wins).is_err()) {
        Ok(())
    } else {
        Err(
            "canary_study_days_first_write_wins_detected: a first-write-wins merge went unnoticed"
                .into(),
        )
    }
}

const USER: &str = "alice";
const PASSWORD: &str = "pw";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Faithful,
    /// Answers 200 with the server's set but never hands the server the device's: a lost
    /// update the client cannot see.
    SwallowUpdates,
}

/// The device's connection to the server: each request may be lost before or after the
/// server handles it, or arrive twice.
struct LossyLink<'a> {
    server: &'a mut InMemorySyncServer,
    rng: &'a mut DeterministicRng,
    faults: bool,
    link: Link,
}

impl SyncTransport for LossyLink<'_> {
    fn send(&mut self, mut request: SyncRequest) -> Result<SyncResponse, TransportError> {
        if self.link == Link::SwallowUpdates
            && request.endpoint == mata_sync::SyncEndpoint::StudyDays
        {
            request.body = b"null".to_vec();
        }
        let fault = if self.faults {
            self.rng.next_range_u64(8)
        } else {
            7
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

pub fn run_study_days_sync(seed: u64) -> Result<(), String> {
    simulate_sync(seed, Link::Faithful)
}

fn simulate_sync(seed: u64, link: Link) -> Result<(), String> {
    let e =
        |what: &'static str| move |err: mata_sync::client::ClientError| format!("{what}: {err}");
    let mut rng = DeterministicRng::from_seed(seed ^ 0x57D7_DA75_0000_0002);
    let mut clock = DeterministicClock::new(1_790_000_000_000);
    let mut server = InMemorySyncServer::new(clock.clone(), seed, 1);
    server
        .add_user(USER, PASSWORD)
        .map_err(|err| err.to_string())?;
    let mut devices: Vec<Collection> = (0..DEVICES)
        .map(|_| Collection::open_in_memory(&clock).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let clients: Vec<SyncClient> = (0..DEVICES)
        .map(|i| {
            SyncClient::login(&mut server, USER, PASSWORD, format!("device-{i}").as_str())
                .map_err(e("login"))
        })
        .collect::<Result<_, _>>()?;
    // Within a day either way, so every sighting is a day that has started somewhere and
    // the server takes it.
    let skew: Vec<i64> = (0..DEVICES)
        .map(|_| rng.next_range_u64(2 * DAY_MS as u64 - 1) as i64 - DAY_MS + 1)
        .collect();
    let mut sightings: Vec<StudyDayRecord> = Vec::new();
    let mut held: Vec<BTreeMap<StudyDay, StudyDayRecord>> = vec![BTreeMap::new(); SERVER + 1];
    let mut anki_snapshot: Option<Vec<u8>> = None;

    for step in 0..120 {
        clock.advance_ms(rng.next_range_u64(DAY_MS as u64 / 3) as i64);
        server.clock = clock.clone();
        let label = format!("seed {seed} step {step}");
        let device = rng.next_range_u64(DEVICES as u64) as usize;
        match rng.next_range_u64(8) {
            0..=3 => {
                let now = clock.now_epoch_ms() + skew[device];
                let record = StudyDayRecord {
                    day: StudyDay(now.div_euclid(DAY_MS) as i32),
                    cards_left: rng.next_range_u64(6) as u32,
                    observed_at_ms: now,
                };
                sightings.push(record);
                devices[device]
                    .sidecar()
                    .merge_study_days(&StudyDays::observed(record).map_err(|e| e.to_string())?)
                    .map_err(|e| format!("{label}: {e}"))?;
            }
            4..=6 => {
                let mut transport = LossyLink {
                    server: &mut server,
                    rng: &mut rng,
                    faults: true,
                    link,
                };
                match clients[device].sync_study_days(&mut transport, &devices[device]) {
                    Ok(_) | Err(mata_sync::client::ClientError::Transport(_)) => {}
                    Err(err) => return Err(format!("{label}: device {device}: {err}")),
                }
            }
            _ => match anki_snapshot.take() {
                Some(bytes) => replace_from_sqlite_bytes(&mut devices[device], &bytes)
                    .map_err(|e| e.to_string())?,
                None => {
                    anki_snapshot =
                        Some(export_sqlite_bytes(&devices[device]).map_err(|e| e.to_string())?)
                }
            },
        }
        let server_col = &server.user_mut(USER).map_err(|e| e.to_string())?.col;
        let replicas: Vec<&Collection> = devices.iter().chain([server_col]).collect();
        check_step(&replicas, &sightings, &mut held, &label)?;
    }

    for _ in 0..2 {
        for (client, col) in clients.iter().zip(&devices) {
            let mut transport = LossyLink {
                server: &mut server,
                rng: &mut rng,
                faults: false,
                link,
            };
            client
                .sync_study_days(&mut transport, col)
                .map_err(e("healed exchange"))?;
        }
    }
    let server_col = &server.user_mut(USER).map_err(|e| e.to_string())?.col;
    let replicas: Vec<&Collection> = devices.iter().chain([server_col]).collect();
    check_converged(&replicas, &sightings, &format!("seed {seed} healed"))
}

/// A link that acknowledges study days without delivering them must be caught.
pub fn canary_study_days_swallowed_update_detected() -> Result<(), String> {
    if (0..16).any(|seed| simulate_sync(seed, Link::SwallowUpdates).is_err()) {
        Ok(())
    } else {
        Err(
            "canary_study_days_swallowed_update_detected: swallowed study days went unnoticed"
                .into(),
        )
    }
}
