//! The server half of replay checks (`mata_core::replay_check`): building a checkpoint
//! from a collection's state, and a private copy of a user's collection that the sync
//! server replays devices' answers through, with the very scheduler the apps run.
//!
//! A copy lags the user's collection by the answers it has not replayed yet. Each replay
//! answers them in revlog order at their own timestamps, under the time zone and paused
//! decks the device reported with each, and compares the counts. When the copy ends up
//! anywhere other than where the user's collection is (an edit, an answer it could not
//! reproduce), the server copies the collection in again and the next replay starts there.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use mata_core::{
    Clock, Collection, MataError, NotComparable, ReplayCheckpoint, ReplayVerdict, digest_hex,
    judge_replay, restore_from_files,
};
use sha2::{Digest, Sha256};

use crate::collection::MataCollection;
use crate::error::FfiResult;
use crate::scheduling::{self, BackendChoice, QueueCounts, Rating};
use crate::worker::State;

const MS_PER_DAY: i64 = 86_400_000;

/// How far back from the latest answer [`collection_digest`] reads the review log
/// itself. Daily limits count today's answers (`daily_allowance`), and a study day spans
/// at most one calendar day plus the 26 hours between the furthest time zones; older
/// answers reach the queue only through the RWKV history, which the checkpoint's history
/// digest covers, and through the cards they left behind, which this digest covers.
const REVLOG_WINDOW_MS: i64 = 2 * MS_PER_DAY + 2 * 3_600_000;

/// Collection settings the study queue reads.
const QUEUE_CONFIG_KEYS: [&str; 3] = ["collapseTime", "rollover", scheduling::SAME_DAY_REVIEWS_KEY];

fn put_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Everything in the collection itself that the collection study is built from, apart
/// from the RWKV history: settings, decks, presets, cards, today's answers, study links.
/// Device-local inputs (time zone, paused decks) are left to [`inputs_hash`].
fn collection_digest(col: &Collection) -> FfiResult<Sha256> {
    let conn = col.anki_connection();
    let mut h = Sha256::new();
    let crt: i64 = conn
        .query_row("SELECT crt FROM col WHERE id = 1", [], |row| row.get(0))
        .map_err(MataError::from)?;
    h.update(b"crt");
    h.update(crt.to_le_bytes());
    for key in QUEUE_CONFIG_KEYS {
        put_bytes(&mut h, key.as_bytes());
        // Parsed and printed again: sync carries settings as JSON, so the stored bytes
        // need not match between devices.
        let value = scheduling::config_json(col, key)?
            .map(|v| v.to_string())
            .unwrap_or_default();
        put_bytes(&mut h, value.as_bytes());
    }
    // Decoded, for the same reason: a synced deck or preset is re-encoded from JSON.
    h.update(b"decks");
    {
        let mut stmt = conn
            .prepare("SELECT id, name, kind FROM decks ORDER BY id")
            .map_err(MataError::from)?;
        let mut rows = stmt.query([]).map_err(MataError::from)?;
        while let Some(row) = rows.next().map_err(MataError::from)? {
            let id: i64 = row.get(0).map_err(MataError::from)?;
            let name: String = row.get(1).map_err(MataError::from)?;
            let kind: Vec<u8> = row.get(2).map_err(MataError::from)?;
            h.update(id.to_le_bytes());
            put_bytes(&mut h, name.as_bytes());
            let kind = mata_core::schema_proto::decode_deck_kind(&kind)?;
            put_bytes(&mut h, format!("{kind:?}").as_bytes());
        }
    }
    h.update(b"deck_config");
    {
        let mut stmt = conn
            .prepare("SELECT id, config FROM deck_config ORDER BY id")
            .map_err(MataError::from)?;
        let mut rows = stmt.query([]).map_err(MataError::from)?;
        while let Some(row) = rows.next().map_err(MataError::from)? {
            let id: i64 = row.get(0).map_err(MataError::from)?;
            let config: Vec<u8> = row.get(1).map_err(MataError::from)?;
            h.update(id.to_le_bytes());
            let config = mata_core::schema_proto::decode_deck_config(&config)?;
            put_bytes(&mut h, format!("{config:?}").as_bytes());
        }
    }
    h.update(b"cards");
    hash_int_rows(
        conn,
        &mut h,
        "SELECT id, nid, did, odid, type, queue, due, ivl, factor, reps, lapses, left, odue
         FROM cards ORDER BY id",
        13,
        [],
    )?;
    let (count, last): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM revlog",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(MataError::from)?;
    h.update(b"revlog");
    h.update(count.to_le_bytes());
    hash_int_rows(
        conn,
        &mut h,
        "SELECT id, cid, ease, type, factor, ivl, lastIvl, time FROM revlog
         WHERE id >= ?1 ORDER BY id",
        8,
        [last.saturating_sub(REVLOG_WINDOW_MS)],
    )?;
    h.update(b"links");
    // Ordered maps throughout, so the debug form is canonical.
    put_bytes(&mut h, format!("{:?}", col.study_links()?).as_bytes());
    Ok(h)
}

fn hash_int_rows<P: rusqlite::Params>(
    conn: &rusqlite::Connection,
    h: &mut Sha256,
    sql: &str,
    columns: usize,
    params: P,
) -> FfiResult<()> {
    let mut stmt = conn.prepare(sql).map_err(MataError::from)?;
    let mut rows = stmt.query(params).map_err(MataError::from)?;
    while let Some(row) = rows.next().map_err(MataError::from)? {
        for i in 0..columns {
            let value: i64 = row.get(i).map_err(MataError::from)?;
            h.update(value.to_le_bytes());
        }
    }
    Ok(())
}

/// [`ReplayCheckpoint::inputs_hash`]: the collection's queue inputs and the device's own.
pub(crate) fn inputs_hash(
    col: &Collection,
    paused: &[i64],
    utc_offset_secs: i32,
) -> FfiResult<String> {
    let mut h = collection_digest(col)?;
    h.update(b"paused");
    h.update((paused.len() as u64).to_le_bytes());
    for deck in paused {
        h.update(deck.to_le_bytes());
    }
    h.update(b"utc_offset");
    h.update(utc_offset_secs.to_le_bytes());
    Ok(digest_hex(&h.finalize()))
}

fn sorted_paused(col: &Collection) -> FfiResult<Vec<i64>> {
    let mut paused = col.sidecar().paused_decks()?;
    paused.sort_unstable();
    paused.dedup();
    Ok(paused)
}

/// The checkpoint for the collection study right after answer `revlog_id`, whose counts
/// were `counts`.
pub(crate) fn checkpoint(
    state: &State,
    revlog_id: i64,
    counts: QueueCounts,
    borderline: u32,
) -> FfiResult<ReplayCheckpoint> {
    let paused = sorted_paused(&state.col)?;
    let cursor = state.model.engine.cursor();
    let info = state.model.info();
    Ok(ReplayCheckpoint {
        revlog_id,
        new_count: counts.new_count,
        learn_count: counts.learn_count,
        review_count: counts.review_count,
        borderline,
        utc_offset_secs: state.utc_offset_secs,
        inputs_hash: inputs_hash(&state.col, &paused, state.utc_offset_secs)?,
        paused_decks: paused,
        history_count: cursor.count,
        history_hash: digest_hex(&cursor.hash),
        model_hash: info.model_hash,
        backend: info.backend,
    })
}

/// One row of the review log, as the replay needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoggedAnswer {
    pub id: i64,
    pub card_id: i64,
    pub ease: i64,
    /// `revlog.type`.
    pub kind: i64,
    pub time_ms: i64,
}

/// Every review log row after `after_id`, oldest first, answers or not: a row the replay
/// cannot reproduce must stop it rather than be skipped.
pub fn answers_after(col: &Collection, after_id: i64) -> FfiResult<Vec<LoggedAnswer>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT id, cid, ease, type, time FROM revlog WHERE id > ?1 ORDER BY id")
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([after_id], |row| {
            Ok(LoggedAnswer {
                id: row.get(0)?,
                card_id: row.get(1)?,
                ease: row.get(2)?,
                kind: row.get(3)?,
                time_ms: row.get(4)?,
            })
        })
        .map_err(MataError::from)?;
    Ok(rows.collect::<Result<_, _>>().map_err(MataError::from)?)
}

/// Where a collection stands, for telling whether a replay copy caught up with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionSummary {
    pub revlog_count: u64,
    pub last_revlog_id: i64,
    pub digest: String,
}

pub fn summary(col: &Collection) -> FfiResult<CollectionSummary> {
    let (count, last): (i64, i64) = col
        .anki_connection()
        .query_row(
            "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM revlog",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(MataError::from)?;
    Ok(CollectionSummary {
        revlog_count: u64::try_from(count).map_err(|_| {
            crate::error::MataFfiError::invalid(format!("revlog count {count} is negative"))
        })?,
        last_revlog_id: last,
        digest: digest_hex(&collection_digest(col)?.finalize()),
    })
}

/// One device checkpoint and what the replay made of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayCheck {
    pub device: ReplayCheckpoint,
    /// The replay's checkpoint of the same answer, when it answered and ranked.
    pub replay: Option<ReplayCheckpoint>,
    /// The answer's ease, `0` when the replay found no answer.
    pub ease: i64,
    pub verdict: ReplayVerdict,
}

/// What one [`ReplayCopy::replay`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayRun {
    pub checks: Vec<ReplayCheck>,
    pub replayed: usize,
    /// Why the replay stopped early, if it did.
    pub stopped: Option<String>,
    /// Whether the copy now stands where the collection does, so the next replay can
    /// start from it.
    pub in_step: bool,
}

struct CopyClock(Arc<AtomicI64>);

impl Clock for CopyClock {
    fn now_epoch_ms(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A private copy of a collection that answers are replayed through: a collection
/// directory of its own, on the CPU reference backend, whose clock is each answer's time.
pub struct ReplayCopy {
    col: MataCollection,
    now_ms: Arc<AtomicI64>,
}

enum Step {
    Answered(Option<ReplayCheckpoint>),
    Stopped(String),
}

impl ReplayCopy {
    /// Opens (or creates, empty) the copy in `dir`. Blocks; call it off any async runtime.
    pub fn open(dir: PathBuf) -> FfiResult<Self> {
        let now_ms = Arc::new(AtomicI64::new(0));
        let col = MataCollection::open_configured(
            dir,
            Box::new(CopyClock(Arc::clone(&now_ms))),
            // Nothing the replay compares draws from it.
            Some(0),
            BackendChoice::Cpu,
        )?;
        Ok(Self { col, now_ms })
    }

    /// Replaces the copy's collection with a snapshot (`export_sqlite_file` and
    /// `export_layer_file`). Its RWKV states stay and catch up with the new history.
    pub fn seed(&self, anki: &Path, layer: &Path) -> FfiResult<()> {
        let (anki, layer) = (anki.to_path_buf(), layer.to_path_buf());
        self.col.worker.call_blocking(move |state| {
            restore_from_files(&mut state.col, &anki, &layer)?;
            state.col.sidecar().clear_undo_checkpoints()?;
            state.notetype_styles = None;
            state.instant_ranking = None;
            state.rwkv_rebuild = None;
            Ok(())
        })
    }

    /// The latest answer the copy holds: replays continue after it.
    pub fn last_revlog_id(&self) -> FfiResult<i64> {
        self.col
            .worker
            .call_blocking(|state| Ok(summary(&state.col)?.last_revlog_id))
    }

    /// Replays `answers` (every revlog row after [`Self::last_revlog_id`]) and judges
    /// each of `checkpoints` against the replay; `live` is where the collection stands.
    pub fn replay(
        &self,
        answers: Vec<LoggedAnswer>,
        checkpoints: Vec<ReplayCheckpoint>,
        live: CollectionSummary,
    ) -> FfiResult<ReplayRun> {
        let now = Arc::clone(&self.now_ms);
        self.col
            .worker
            .call_blocking(move |state| replay_on(state, &now, &answers, checkpoints, &live))
    }
}

fn replay_on(
    state: &mut State,
    now: &AtomicI64,
    answers: &[LoggedAnswer],
    checkpoints: Vec<ReplayCheckpoint>,
    live: &CollectionSummary,
) -> FfiResult<ReplayRun> {
    let start = summary(&state.col)?.last_revlog_id;
    let mut pending: BTreeMap<i64, ReplayCheckpoint> =
        checkpoints.into_iter().map(|c| (c.revlog_id, c)).collect();
    let mut checks = Vec::new();
    let mut stopped: Option<String> = None;
    let mut replayed = 0;
    for row in answers {
        let device = pending.remove(&row.id);
        let step = match &stopped {
            Some(_) => None,
            None => Some(replay_one(state, now, row, device.as_ref())?),
        };
        let replay = match step {
            Some(Step::Answered(replay)) => {
                replayed += 1;
                Some(replay)
            }
            Some(Step::Stopped(why)) => {
                stopped = Some(why);
                None
            }
            None => None,
        };
        let Some(device) = device else { continue };
        let verdict = match &replay {
            Some(Some(ours)) => judge_replay(&device, ours),
            _ => ReplayVerdict::NotComparable(NotComparable::Unreplayable),
        };
        checks.push(ReplayCheck {
            device,
            replay: replay.flatten(),
            ease: row.ease,
            verdict,
        });
    }
    for (id, device) in pending {
        let why = if id <= start {
            NotComparable::Late
        } else {
            NotComparable::MissingAnswer
        };
        checks.push(ReplayCheck {
            device,
            replay: None,
            ease: 0,
            verdict: ReplayVerdict::NotComparable(why),
        });
    }
    checks.sort_by_key(|c| c.device.revlog_id);
    // Nobody undoes on a copy; its checkpoints would only grow.
    state.col.sidecar().clear_undo_checkpoints()?;
    let in_step = stopped.is_none() && summary(&state.col)? == *live;
    Ok(ReplayRun {
        checks,
        replayed,
        stopped,
        in_step,
    })
}

fn replay_one(
    state: &mut State,
    now: &AtomicI64,
    row: &LoggedAnswer,
    device: Option<&ReplayCheckpoint>,
) -> FfiResult<Step> {
    let rating = match row.ease {
        1 => Rating::Again,
        2 => Rating::Hard,
        3 => Rating::Good,
        4 => Rating::Easy,
        _ => {
            return Ok(Step::Stopped(format!(
                "revlog {} has ease {}",
                row.id, row.ease
            )));
        }
    };
    // Learning, review, relearning, filtered: what an answer logs. Manual changes and
    // resets are not answers the replay could make.
    if !(0..=3).contains(&row.kind) {
        return Ok(Step::Stopped(format!(
            "revlog {} has type {}",
            row.id, row.kind
        )));
    }
    now.store(row.id, Ordering::Relaxed);
    if let Some(device) = device {
        if state.utc_offset_secs != device.utc_offset_secs {
            state.utc_offset_secs = device.utc_offset_secs;
            state.instant_ranking = None;
            state.rwkv_rebuild = None;
        }
        let ours = sorted_paused(&state.col)?;
        if ours != device.paused_decks {
            let sidecar = state.col.sidecar();
            for deck in ours.iter().filter(|d| !device.paused_decks.contains(d)) {
                sidecar.set_deck_paused(*deck, false)?;
            }
            for deck in device.paused_decks.iter().filter(|d| !ours.contains(d)) {
                sidecar.set_deck_paused(*deck, true)?;
            }
            state.instant_ranking = None;
        }
    }
    let timing = scheduling::timing(state, row.id)?;
    let Ok(today) = u32::try_from(timing.days_elapsed) else {
        return Ok(Step::Stopped(format!(
            "revlog {} is before the collection was created",
            row.id
        )));
    };
    // The device built a queue before it answered, which unburies on a new day.
    state
        .col
        .unbury_if_day_rolled_over(today, state.clock.as_ref())?;
    match state.col.get_card(row.card_id)? {
        Some(card) if card.queue >= 0 => {}
        Some(_) => {
            return Ok(Step::Stopped(format!(
                "card {} of revlog {} is suspended or buried",
                row.card_id, row.id
            )));
        }
        None => {
            return Ok(Step::Stopped(format!(
                "card {} of revlog {} is gone",
                row.card_id, row.id
            )));
        }
    }
    while matches!(
        scheduling::advance_rwkv_rebuild(state, row.id, scheduling::REBUILD_SLICE)?,
        scheduling::RebuildStep::Pending { .. }
    ) {}
    let answered =
        match scheduling::answer_checked(state, row.card_id, rating, row.id, row.time_ms, true) {
            Ok(answered) => answered,
            Err(err) => return Ok(Step::Stopped(format!("answering revlog {}: {err}", row.id))),
        };
    if answered.revlog_id != row.id {
        return Ok(Step::Stopped(format!(
            "revlog {} replayed as {}",
            row.id, answered.revlog_id
        )));
    }
    Ok(Step::Answered(answered.checkpoint))
}
