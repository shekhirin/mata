//! Scheduling policy shared by the study queue, deck counts and answering.
//!
//! Follows upstream Anki's v3 scheduler where Mata has no reason to differ: the day
//! boundary comes from the collection's `rollover` hour, deck options set daily limits and
//! learning/relearning steps, and limits of the studied deck and every subdeck in between
//! apply. Review intervals come from the selected engine: FSRS-5, RWKV-Curve (forgetting
//! curve at the target retention), or RWKV-Instant, whose `due`/`ivl` are an FSRS shadow so
//! official Anki clients see a coherent calendar while Mata orders reviews by live recall.

use std::collections::{BTreeMap, BTreeSet};

use mata_core::schema_proto::{
    DeckConfigProto, NormalDeck, deck_kind, decode_deck_config, decode_deck_kind,
};
use mata_core::siblings::{BuryMode, SiblingBury, StudyKind};
use mata_core::{
    CardRecord, ChangeToken, Collection, MataError, ReviewCommit, ReviewKind, RevlogInterval,
};
use mata_scheduler::{
    ANKI_IVL_MAX_DAYS, BundleSummary, CardScore, ComputeBackend, CpuBackend, DailyAllowance,
    DeckDay, FsrsMemoryState, FsrsScheduler, ModelBundle, Rating as CoreRating, RepeatSpacing,
    RwkvEngine, SchedTiming, SchedulerConfig, SpacedLearning, SyncStart, card_history,
    intervening_reviews, rank_instant,
};

use crate::error::{FfiResult, MataFfiError};
use crate::worker::State;

const SECS_PER_DAY: i64 = 86_400;

const CARD_TYPE_NEW: i64 = 0;
const CARD_TYPE_LEARNING: i64 = 1;
const CARD_TYPE_REVIEW: i64 = 2;
const CARD_TYPE_RELEARNING: i64 = 3;
const QUEUE_NEW: i64 = 0;
const QUEUE_LEARNING: i64 = 1;
const QUEUE_REVIEW: i64 = 2;
const QUEUE_DAY_LEARNING: i64 = 3;
const REVLOG_LEARN: i64 = 0;
const REVLOG_REVIEW: i64 = 1;

/// Upstream's defaults when the collection config lacks `rollover` / `collapseTime`.
const DEFAULT_ROLLOVER_HOUR: i64 = 4;
const DEFAULT_LEARN_AHEAD_SECS: i64 = 1200;
/// Upstream stores `left` as `today_remaining * 1000 + remaining`; only `remaining` matters.
const LEFT_REMAINING_MODULUS: i64 = 1000;
/// Upstream caps a single-step Hard delay at one day more than the step.
const HARD_SINGLE_STEP_EXTRA_SECS: i64 = SECS_PER_DAY;

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Rating {
    Again,
    Hard,
    Good,
    Easy,
}

impl Rating {
    pub(crate) const ALL: [Rating; 4] = [Rating::Again, Rating::Hard, Rating::Good, Rating::Easy];

    pub(crate) fn to_core(self) -> CoreRating {
        match self {
            Rating::Again => CoreRating::Again,
            Rating::Hard => CoreRating::Hard,
            Rating::Good => CoreRating::Good,
            Rating::Easy => CoreRating::Easy,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// The built-in anki-rwkv model.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ModelInfo {
    pub label: String,
    pub architecture: String,
    pub parameters: u64,
    /// SHA-256 of the weight file; identifies the model in persisted RWKV state.
    pub model_hash: String,
    /// `"metal"` or `"cpu"`.
    pub backend: String,
}

pub(crate) struct LoadedModel {
    pub engine: RwkvEngine,
    pub backend: Box<dyn ComputeBackend>,
    pub summary: BundleSummary,
}

/// SM113, compiled in from the pinned anki-rwkv checkout (see build.rs).
const SM113_ARCHITECTURE: &[u8] =
    include_bytes!(concat!(env!("MATA_SM113_DIR"), "/architecture.json"));
const SM113_MANIFEST: &[u8] = include_bytes!(concat!(env!("MATA_SM113_DIR"), "/manifest.json"));
const SM113_WEIGHTS: &[u8] = include_bytes!(concat!(env!("MATA_SM113_DIR"), "/weights.f32.bin"));
/// SHA-256 of SM113's `weights.f32.bin` at the pinned commit. The manifest check alone would
/// accept any self-consistent bundle a `MATA_RWKV_REFERENCE_DIR` override points at.
pub(crate) const SM113_MODEL_HASH: &str =
    "cc87f080eb5f25405aa2afc85fe532b9f59888aa6bbf1464e1a445cb92c42388";

/// Which compute backend scores the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackendChoice {
    /// Metal where the device has it, the CPU reference elsewhere (`new_backend`).
    Device,
    /// The CPU reference everywhere: simulations must replay bit-identically on any host,
    /// and the sync server's replay (`crate::replay`) has no GPU.
    Cpu,
}

impl LoadedModel {
    pub(crate) fn sm113(choice: BackendChoice) -> FfiResult<Self> {
        let bundle = ModelBundle::from_parts(SM113_ARCHITECTURE, SM113_MANIFEST, SM113_WEIGHTS)
            .map_err(MataError::from)?;
        if bundle.model_hash() != SM113_MODEL_HASH {
            return Err(MataFfiError::invalid(format!(
                "built-in RWKV model has weights {}, not SM113's {SM113_MODEL_HASH}",
                bundle.model_hash()
            )));
        }
        Ok(Self {
            engine: RwkvEngine::new(&bundle)?,
            backend: match choice {
                BackendChoice::Device => new_backend(&bundle)?,
                BackendChoice::Cpu => Box::new(CpuBackend::new(&bundle)?),
            },
            summary: bundle.summary(),
        })
    }

    pub(crate) fn info(&self) -> ModelInfo {
        ModelInfo {
            label: self.summary.label.clone(),
            architecture: self.summary.architecture.clone(),
            parameters: self.summary.parameters as u64,
            model_hash: self.summary.model_hash.clone(),
            backend: self.backend.name().to_string(),
        }
    }
}

/// Metal on Apple devices; the CPU reference where the device has no Metal GPU (reported
/// through [`ModelInfo::backend`], never hidden). Any other Metal failure is an error.
#[cfg(target_vendor = "apple")]
fn new_backend(bundle: &ModelBundle) -> FfiResult<Box<dyn ComputeBackend>> {
    match mata_metal::MetalBackend::new(bundle) {
        Ok(backend) => Ok(Box::new(backend)),
        Err(MataError::NotFound(_)) => Ok(Box::new(CpuBackend::new(bundle)?)),
        Err(err) => Err(err.into()),
    }
}

#[cfg(not(target_vendor = "apple"))]
fn new_backend(bundle: &ModelBundle) -> FfiResult<Box<dyn ComputeBackend>> {
    Ok(Box::new(CpuBackend::new(bundle)?))
}

// ---- collection settings ---------------------------------------------------------------

pub(crate) fn config_json(col: &Collection, key: &str) -> FfiResult<Option<serde_json::Value>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT CAST(val AS BLOB) FROM config WHERE key = ?1")
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([key], |row| row.get::<_, Vec<u8>>(0))
        .map_err(MataError::from)?;
    match rows.into_iter().next() {
        Some(row) => {
            let bytes = row.map_err(MataError::from)?;
            Ok(Some(
                serde_json::from_slice(&bytes).map_err(MataError::from)?,
            ))
        }
        None => Ok(None),
    }
}

fn config_bool(col: &Collection, key: &str, default: bool) -> FfiResult<bool> {
    match config_json(col, key)? {
        None => Ok(default),
        Some(value) => value.as_bool().ok_or_else(|| {
            MataFfiError::invalid(format!("collection config {key} is not a boolean: {value}"))
        }),
    }
}

fn config_i64(col: &Collection, key: &str, default: i64) -> FfiResult<i64> {
    match config_json(col, key)? {
        None => Ok(default),
        Some(value) => value.as_i64().ok_or_else(|| {
            MataFfiError::invalid(format!(
                "collection config {key} is not an integer: {value}"
            ))
        }),
    }
}

/// How far ahead learning cards may be shown once nothing else is left (Anki's
/// `collapseTime`).
pub(crate) fn learn_ahead_secs(col: &Collection) -> FfiResult<i64> {
    config_i64(col, "collapseTime", DEFAULT_LEARN_AHEAD_SECS)
}

pub(crate) fn rollover_hour(col: &Collection) -> FfiResult<u8> {
    let rollover = config_i64(col, "rollover", DEFAULT_ROLLOVER_HOUR)?;
    u8::try_from(rollover)
        .ok()
        .filter(|h| *h <= 23)
        .ok_or_else(|| MataFfiError::invalid(format!("rollover hour {rollover} is not 0..=23")))
}

/// Anki's day boundary at `now_ms`: the collection's rollover hour in the device's zone.
pub(crate) fn timing(state: &State, now_ms: i64) -> FfiResult<SchedTiming> {
    Ok(SchedTiming::for_collection(
        &state.col,
        now_ms,
        rollover_hour(&state.col)?,
        state.utc_offset_secs,
    )?)
}

fn deck_config_id(col: &Collection, deck_id: i64) -> FfiResult<Option<i64>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT kind FROM decks WHERE id = ?1")
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([deck_id], |row| row.get::<_, Vec<u8>>(0))
        .map_err(MataError::from)?;
    let row = rows
        .into_iter()
        .next()
        .ok_or_else(|| MataFfiError::not_found(format!("deck {deck_id}")))?;
    let kind = decode_deck_kind(&row.map_err(MataError::from)?)?;
    Ok(match kind.kind {
        Some(deck_kind::Kind::Normal(normal)) => Some(normal.config_id),
        // Filtered decks have no options of their own.
        _ => None,
    })
}

/// Deck options by deck id, read once per operation.
#[derive(Default)]
pub(crate) struct DeckConfigs {
    by_config: BTreeMap<i64, DeckConfigProto>,
    by_deck: BTreeMap<i64, Option<i64>>,
}

impl DeckConfigs {
    /// Options for a normal deck; `None` for filtered decks.
    pub(crate) fn for_deck(
        &mut self,
        col: &Collection,
        deck_id: i64,
    ) -> FfiResult<Option<&DeckConfigProto>> {
        let config_id = match self.by_deck.get(&deck_id) {
            Some(id) => *id,
            None => {
                let id = deck_config_id(col, deck_id)?;
                self.by_deck.insert(deck_id, id);
                id
            }
        };
        let Some(config_id) = config_id else {
            return Ok(None);
        };
        if let std::collections::btree_map::Entry::Vacant(slot) = self.by_config.entry(config_id) {
            let blob: Vec<u8> = col
                .anki_connection()
                .query_row(
                    "SELECT config FROM deck_config WHERE id = ?1",
                    [config_id],
                    |row| row.get(0),
                )
                .map_err(|_| {
                    MataFfiError::not_found(format!("options {config_id} of deck {deck_id}"))
                })?;
            slot.insert(decode_deck_config(&blob)?);
        }
        Ok(self.by_config.get(&config_id))
    }

    /// Options that govern answering `card`: its home deck's (cards in filtered decks keep
    /// their home deck's options, as upstream).
    pub(crate) fn for_card(
        &mut self,
        col: &Collection,
        card: &CardRecord,
    ) -> FfiResult<DeckConfigProto> {
        let home = if card.odid != 0 {
            card.odid
        } else {
            card.deck_id
        };
        self.for_deck(col, home)?.cloned().ok_or_else(|| {
            MataFfiError::invalid(format!("card {} home deck {home} is filtered", card.id))
        })
    }
}

fn retention(config: &DeckConfigProto) -> FfiResult<f32> {
    let r = config.desired_retention;
    if r.is_finite() && r > 0.0 && r < 1.0 {
        Ok(r)
    } else {
        Err(MataFfiError::invalid(format!(
            "deck options desired retention {r} is not within (0, 1)"
        )))
    }
}

fn max_interval(config: &DeckConfigProto) -> u32 {
    // 0 means unset in upstream's proto; Anki's ceiling applies.
    match config.maximum_review_interval {
        0 => ANKI_IVL_MAX_DAYS,
        days => days.min(ANKI_IVL_MAX_DAYS),
    }
}

// ---- learning steps --------------------------------------------------------------------

enum StepOutcome {
    Step { index: usize, delay_secs: i64 },
    Graduate,
}

fn step_secs(minutes: f32) -> i64 {
    (f64::from(minutes) * 60.0).round().max(1.0) as i64
}

/// Upstream's learning-step transitions for a card currently at step `index`.
fn next_step(steps: &[f32], index: usize, rating: Rating) -> StepOutcome {
    if steps.is_empty() {
        return StepOutcome::Graduate;
    }
    let index = index.min(steps.len() - 1);
    match rating {
        Rating::Again => StepOutcome::Step {
            index: 0,
            delay_secs: step_secs(steps[0]),
        },
        Rating::Hard => {
            let delay_secs = if index == 0 {
                match steps.get(1) {
                    Some(&next) => (step_secs(steps[0]) + step_secs(next)) / 2,
                    None => {
                        let step = step_secs(steps[0]);
                        (step * 3 / 2).min(step + HARD_SINGLE_STEP_EXTRA_SECS)
                    }
                }
            } else {
                step_secs(steps[index])
            };
            StepOutcome::Step {
                index,
                delay_secs: round_past_a_day(delay_secs),
            }
        }
        Rating::Good => match steps.get(index + 1) {
            Some(&next) => StepOutcome::Step {
                index: index + 1,
                delay_secs: step_secs(next),
            },
            None => StepOutcome::Graduate,
        },
        Rating::Easy => StepOutcome::Graduate,
    }
}

/// Upstream's `maybe_round_in_days` for Hard's derived delay (half-way between two steps or
/// 1.5x the only one): past a day it lands on whole days, so `[1d]` makes Hard 2 days, not
/// 1.5 that the day-learning queue would cut to 1 or 2 by the time of the answer.
fn round_past_a_day(secs: i64) -> i64 {
    if secs > SECS_PER_DAY {
        (secs as f64 / SECS_PER_DAY as f64).round() as i64 * SECS_PER_DAY
    } else {
        secs
    }
}

/// Current step of a (re)learning card from upstream's `left` encoding.
fn current_step(steps: &[f32], left: i64) -> usize {
    let remaining = usize::try_from(left.rem_euclid(LEFT_REMAINING_MODULUS)).unwrap_or(0);
    steps.len().saturating_sub(remaining.max(1))
}

// ---- intervals -------------------------------------------------------------------------

/// Review intervals (days) the four answers write. RWKV-Instant picks reviews by live
/// recall, not by these: they are FSRS-5 shadow intervals, so Anki clients that sync the
/// collection still see a sensible calendar.
fn review_intervals(
    col: &Collection,
    card_id: i64,
    desired_retention: f32,
    max_days: u32,
    now_ms: i64,
    timing: &SchedTiming,
) -> FfiResult<[i64; 4]> {
    let fsrs = FsrsScheduler::default_with_retention(desired_retention);
    let mut memory: Option<FsrsMemoryState> = None;
    let mut previous: Option<i64> = None;
    for row in card_history(col, card_id)? {
        let Some(grade) = CoreRating::from_ease(i64::from(row.ease)) else {
            continue;
        };
        let elapsed = previous.map_or(0, |prev| {
            (timing.day_offset(row.review_id) - timing.day_offset(prev)).max(0)
        });
        memory = Some(fsrs.step(memory, grade, elapsed as f32)?.memory_state);
        previous = Some(row.review_id);
    }
    let elapsed = previous.map_or(0, |prev| {
        (timing.day_offset(now_ms) - timing.day_offset(prev)).max(0)
    });
    let mut out = [1i64; 4];
    for rating in Rating::ALL {
        let step = fsrs.step(memory, rating.to_core(), elapsed as f32)?;
        out[rating.index()] = (step.interval_days as i64).clamp(1, i64::from(max_days));
    }
    Ok(out)
}

// ---- answering -------------------------------------------------------------------------

/// What answering a card with one rating does to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Planned {
    pub card_type: i64,
    pub queue: i64,
    pub due: i64,
    pub ivl: i64,
    pub left: i64,
    pub kind: ReviewKind,
    /// `revlog.ivl` of this answer: the step in seconds (days once it crosses the day
    /// boundary) or the review interval in days, as upstream records it.
    pub revlog_ivl: RevlogInterval,
    pub lapse: bool,
    /// Delay until the card is shown again: seconds for steps, whole days for reviews.
    pub interval_secs: i64,
    /// `cards.factor` (and `revlog.factor`) after the answer, per upstream's SM-2 ease rules.
    pub factor: i64,
}

/// Upstream's ease bookkeeping (`rslib/src/scheduler/states/review.rs`), kept even under
/// FSRS: Anki clients read `cards.factor` after sync, and a review card left at 0 would
/// schedule with a zero multiplier once a profile goes back to SM-2.
const EASE_MINIMUM: f32 = 1.3;
const EASE_AGAIN_DELTA: f32 = -0.2;
const EASE_HARD_DELTA: f32 = -0.15;
const EASE_EASY_DELTA: f32 = 0.15;
/// Upstream's `initial_ease` default, for presets that never stored one.
const EASE_INITIAL_DEFAULT: f32 = 2.5;

fn ease_millis(ease: f32) -> i64 {
    (ease * 1000.0).round() as i64
}

/// The factor a review card moves to on `rating`; learning and relearning keep theirs.
fn review_factor(factor: i64, rating: Rating) -> i64 {
    let ease = factor as f32 / 1000.0;
    ease_millis(match rating {
        Rating::Again => (ease + EASE_AGAIN_DELTA).max(EASE_MINIMUM),
        Rating::Hard => (ease + EASE_HARD_DELTA).max(EASE_MINIMUM),
        Rating::Good => ease,
        Rating::Easy => ease + EASE_EASY_DELTA,
    })
}

/// A (re)learning step the card moves to.
struct StepTarget {
    card_type: i64,
    kind: ReviewKind,
    /// Steps still ahead, including the one being scheduled (upstream's `left`).
    remaining: usize,
    delay_secs: i64,
    lapse: bool,
    ivl: i64,
}

/// Intraday steps are due at a timestamp; steps crossing the day boundary become
/// day-learning cards due on a day number, as upstream.
fn planned_step(target: StepTarget, now_ms: i64, timing: &SchedTiming) -> Planned {
    let due_secs = now_ms.div_euclid(1000) + target.delay_secs;
    let (queue, due) = if due_secs < timing.next_day_at_secs {
        (QUEUE_LEARNING, due_secs)
    } else {
        let days_ahead = 1 + (due_secs - timing.next_day_at_secs) / SECS_PER_DAY;
        (QUEUE_DAY_LEARNING, timing.days_elapsed + days_ahead)
    };
    Planned {
        card_type: target.card_type,
        queue,
        due,
        ivl: target.ivl,
        left: target.remaining as i64,
        kind: target.kind,
        revlog_ivl: RevlogInterval::Seconds(u32::try_from(target.delay_secs).unwrap_or(u32::MAX))
            .maybe_as_days(timing.secs_until_rollover(now_ms)),
        lapse: target.lapse,
        interval_secs: target.delay_secs,
        factor: 0,
    }
}

fn planned_review(ivl: i64, kind: ReviewKind, lapse: bool, timing: &SchedTiming) -> Planned {
    Planned {
        card_type: CARD_TYPE_REVIEW,
        queue: QUEUE_REVIEW,
        due: timing.days_elapsed + ivl,
        ivl,
        left: 0,
        kind,
        revlog_ivl: RevlogInterval::Days(u32::try_from(ivl).unwrap_or(u32::MAX)),
        lapse,
        interval_secs: ivl * SECS_PER_DAY,
        factor: 0,
    }
}

/// Outcomes of all four answers to `card` at `now_ms`; nothing is written.
pub(crate) fn plan_answers(
    state: &mut State,
    card: &CardRecord,
    now_ms: i64,
) -> FfiResult<[Planned; 4]> {
    let timing = timing(state, now_ms)?;
    let config = DeckConfigs::default().for_card(&state.col, card)?;
    let intervals = review_intervals(
        &state.col,
        card.id,
        retention(&config)?,
        max_interval(&config),
        now_ms,
        &timing,
    )?;
    let initial_ease = match config.initial_ease {
        e if e > 0.0 => e,
        _ => EASE_INITIAL_DEFAULT,
    };
    let factor = |rating: Rating, planned: &Planned| -> i64 {
        match card.card_type {
            CARD_TYPE_NEW | CARD_TYPE_LEARNING if planned.card_type == CARD_TYPE_REVIEW => {
                ease_millis(initial_ease)
            }
            CARD_TYPE_NEW | CARD_TYPE_LEARNING | CARD_TYPE_RELEARNING => card.factor,
            _ => review_factor(card.factor, rating),
        }
    };
    let plan = |rating: Rating| -> Planned {
        let ivl = intervals[rating.index()];
        match card.card_type {
            CARD_TYPE_NEW | CARD_TYPE_LEARNING => {
                let steps = &config.learn_steps;
                let index = if card.card_type == CARD_TYPE_NEW {
                    0
                } else {
                    current_step(steps, card.left)
                };
                match next_step(steps, index, rating) {
                    StepOutcome::Step { index, delay_secs } => planned_step(
                        StepTarget {
                            card_type: CARD_TYPE_LEARNING,
                            kind: ReviewKind::Learning,
                            remaining: steps.len() - index,
                            delay_secs,
                            lapse: false,
                            ivl: card.ivl,
                        },
                        now_ms,
                        &timing,
                    ),
                    StepOutcome::Graduate => {
                        planned_review(ivl, ReviewKind::Learning, false, &timing)
                    }
                }
            }
            CARD_TYPE_RELEARNING => {
                let steps = &config.relearn_steps;
                match next_step(steps, current_step(steps, card.left), rating) {
                    StepOutcome::Step { index, delay_secs } => planned_step(
                        StepTarget {
                            card_type: CARD_TYPE_RELEARNING,
                            kind: ReviewKind::Relearning,
                            remaining: steps.len() - index,
                            delay_secs,
                            lapse: false,
                            ivl: card.ivl,
                        },
                        now_ms,
                        &timing,
                    ),
                    StepOutcome::Graduate => {
                        planned_review(ivl, ReviewKind::Relearning, false, &timing)
                    }
                }
            }
            _ => {
                let steps = &config.relearn_steps;
                if rating == Rating::Again && !steps.is_empty() {
                    // The lapse interval is kept for when relearning graduates.
                    planned_step(
                        StepTarget {
                            card_type: CARD_TYPE_RELEARNING,
                            kind: ReviewKind::Review,
                            remaining: steps.len(),
                            delay_secs: step_secs(steps[0]),
                            lapse: true,
                            ivl,
                        },
                        now_ms,
                        &timing,
                    )
                } else {
                    planned_review(ivl, ReviewKind::Review, rating == Rating::Again, &timing)
                }
            }
        }
    };
    Ok(Rating::ALL.map(|rating| {
        let planned = plan(rating);
        Planned {
            factor: factor(rating, &planned),
            ..planned
        }
    }))
}

/// Commits `rating` for `card_id` at `now_ms`; returns the plan applied, revlog id, and
/// any leech action taken.
pub(crate) fn answer(
    state: &mut State,
    card_id: i64,
    rating: Rating,
    now_ms: i64,
    answer_ms: i64,
) -> FfiResult<(Planned, i64, Option<mata_core::LeechAction>)> {
    // Only a server that keeps study days is a Mata server, the one kind that takes them.
    let keep = state.col.sidecar().records_study_days()?;
    let answered = answer_checked(state, card_id, rating, now_ms, answer_ms, keep)?;
    if let Some(checkpoint) = &answered.checkpoint {
        state
            .col
            .sidecar()
            .put_replay_checkpoints(std::slice::from_ref(checkpoint))?;
    }
    Ok((answered.planned, answered.revlog_id, answered.leech))
}

/// An answer [`answer_checked`] committed.
pub(crate) struct Answered {
    pub planned: Planned,
    pub revlog_id: i64,
    pub leech: Option<mata_core::LeechAction>,
    /// The collection study's counts right after it, when asked for and the model ranked
    /// them.
    pub checkpoint: Option<mata_core::ReplayCheckpoint>,
}

/// [`answer`], also building the replay checkpoint when `checkpoint` is set: devices keep
/// it for their server, which builds its own the same way to compare (`crate::replay`).
pub(crate) fn answer_checked(
    state: &mut State,
    card_id: i64,
    rating: Rating,
    now_ms: i64,
    answer_ms: i64,
    checkpoint: bool,
) -> FfiResult<Answered> {
    let card = state
        .col
        .get_card(card_id)?
        .ok_or_else(|| MataFfiError::not_found(format!("card {card_id}")))?;
    if card.queue < 0 {
        return Err(MataFfiError::invalid(format!(
            "card {card_id} is suspended or buried"
        )));
    }
    let planned = plan_answers(state, &card, now_ms)?[rating.index()];
    let timing = timing(state, now_ms)?;
    let last_ivl = state
        .col
        .answered_state_interval(&card)?
        .maybe_as_days(timing.secs_until_rollover(now_ms));
    let review = ReviewCommit {
        card_id,
        now_epoch_ms: now_ms,
        ease: rating.to_core().ease(),
        kind: planned.kind,
        time_ms: answer_ms,
        revlog_ivl: planned.revlog_ivl,
        revlog_last_ivl: last_ivl,
        next_card_type: planned.card_type,
        next_queue: planned.queue,
        next_due: planned.due,
        next_ivl: planned.ivl,
        next_factor: planned.factor,
        next_reps: card.reps + 1,
        next_lapses: card.lapses + i64::from(planned.lapse),
        next_left: planned.left,
    };
    // RWKV states are validated against the revlog fingerprint, not undo snapshots: an
    // undo removes the revlog row and the next engine sync rebuilds. Committing through
    // the engine lets it take the answer as one appended row instead of re-reading the
    // whole history at the next ranking.
    let committed = state
        .model
        .engine
        .commit_review(&mut state.col, review, &timing)?;
    // The answer moved the deck, note, preset and user states that every prediction reads,
    // so other cards' recall changed too: the next queue ranks again instead of reusing.
    state.instant_ranking = None;
    let checkpoint = record_step_counts(state, committed.revlog.id, now_ms, timing, checkpoint)?;
    let mut final_plan = planned;
    if committed.leech == Some(mata_core::LeechAction::Suspend) {
        final_plan.queue = -1;
    }
    Ok(Answered {
        planned: final_plan,
        revlog_id: committed.revlog.id,
        leech: committed.leech,
        checkpoint,
    })
}

/// Undoes the most recent answer in the collection (LIFO), rewinding the RWKV engine in
/// O(1) when possible so the next queue build stays in RWKV-Instant order instead of
/// falling back to calendar order while replaying the whole history.
pub(crate) fn undo(state: &mut State, now_ms: i64) -> FfiResult<mata_scheduler::UndoneReview> {
    let timing = timing(state, now_ms)?;
    let undone = state
        .model
        .engine
        .undo_last_review(&mut state.col, &timing)?;
    state.instant_ranking = None;
    state.rwkv_rebuild = None;
    // The answer is gone, so its counts describe nothing the server could replay.
    state
        .col
        .sidecar()
        .delete_replay_checkpoints(&[undone.undo.removed_revlog_id])?;
    Ok(undone)
}

/// Records collection-wide `(new, learning, review)` counts right after `revlog_id`, and
/// their split by home deck, when RWKV-Instant is caught up, and returns them as a replay
/// checkpoint when `checkpoint` is
/// set. Clears `state.instant_ranking` afterwards so a later queue build scores at its own
/// timestamp rather than reusing `elapsed = 0` recall from the moment of the answer.
fn record_step_counts(
    state: &mut State,
    revlog_id: i64,
    now_ms: i64,
    timing: SchedTiming,
    checkpoint: bool,
) -> FfiResult<Option<mata_core::ReplayCheckpoint>> {
    let queue = queue_at(state, StudyScope::Collection, now_ms, timing);
    state.instant_ranking = None;
    let queue = queue?;
    if !queue.reviews_ranked {
        return Ok(None);
    }
    let counts = queue.queue.counts()?;
    let decks = deck_queue_counts(&state.col, &queue.queue)?;
    state.col.record_step_counts_with_decks(
        mata_core::StepCounts {
            revlog_id,
            new_count: counts.new_count,
            learn_count: counts.learn_count,
            review_count: counts.review_count,
        },
        &decks,
    )?;
    if !checkpoint {
        return Ok(None);
    }
    Ok(Some(crate::replay::checkpoint(
        state,
        revlog_id,
        counts,
        queue.borderline,
    )?))
}

/// What is left in `queue` split by each card's home deck (a filtered deck's cards count
/// where they came from, as the deck statistics do), ascending by deck id.
fn deck_queue_counts(
    col: &Collection,
    queue: &StudyQueue,
) -> FfiResult<Vec<mata_core::DeckQueueCounts>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT CASE WHEN odid != 0 THEN odid ELSE did END FROM cards WHERE id = ?1")
        .map_err(MataError::from)?;
    let mut by_deck: BTreeMap<i64, mata_core::DeckQueueCounts> = BTreeMap::new();
    for card in queue.left() {
        let deck_id: i64 = stmt
            .query_row([card.card_id], |row| row.get(0))
            .map_err(MataError::from)?;
        let entry = by_deck
            .entry(deck_id)
            .or_insert(mata_core::DeckQueueCounts {
                deck_id,
                new_count: 0,
                learn_count: 0,
                review_count: 0,
            });
        let slot = match card.kind {
            QueueKind::New => &mut entry.new_count,
            QueueKind::Learning => &mut entry.learn_count,
            QueueKind::Review => &mut entry.review_count,
        };
        *slot = slot.checked_add(1).ok_or_else(|| {
            MataFfiError::invalid(format!("deck {deck_id} queues more than u32 cards"))
        })?;
    }
    Ok(by_deck.into_values().collect())
}

// ---- queue -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum QueueKind {
    Learning,
    Review,
    New,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct QueuedCard {
    pub card_id: i64,
    pub kind: QueueKind,
    /// RWKV-Instant's predicted recall now, for reviews ordered by the model.
    pub retrievability: Option<f32>,
}

struct CardRow {
    id: i64,
    note_id: i64,
    deck_id: i64,
    home_deck_id: i64,
    queue: i64,
    due: i64,
}

fn tree_cards(col: &Collection, decks: &BTreeSet<i64>) -> FfiResult<Vec<CardRow>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT id, nid, did, odid, queue, due FROM cards WHERE queue >= 0 ORDER BY id")
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(CardRow {
                id: row.get(0)?,
                note_id: row.get(1)?,
                deck_id: row.get(2)?,
                home_deck_id: {
                    let odid: i64 = row.get(3)?;
                    if odid != 0 { odid } else { row.get(2)? }
                },
                queue: row.get(4)?,
                due: row.get(5)?,
            })
        })
        .map_err(MataError::from)?;
    let mut out = Vec::new();
    for row in rows {
        let row = row.map_err(MataError::from)?;
        if decks.contains(&row.deck_id) {
            out.push(row);
        }
    }
    Ok(out)
}

/// The bury options of a card's home deck; filtered decks have none, so bury nothing.
fn bury_mode(
    configs: &mut DeckConfigs,
    col: &Collection,
    home_deck_id: i64,
) -> FfiResult<BuryMode> {
    Ok(configs
        .for_deck(col, home_deck_id)?
        .map_or(BuryMode::default(), |cfg| BuryMode {
            new: cfg.bury_new,
            reviews: cfg.bury_reviews,
            interday_learning: cfg.bury_interday_learning,
        }))
}

/// Sibling burying with today's answers already seen, in any deck: upstream buries a
/// card's siblings collection-wide when it is answered.
fn sibling_bury(
    col: &Collection,
    configs: &mut DeckConfigs,
    day_start_secs: i64,
) -> FfiResult<SiblingBury> {
    let mut bury = SiblingBury::new(col.study_links()?);
    let mut stmt = col
        .anki_connection()
        .prepare(&format!(
            "SELECT r.cid, c.nid, CASE WHEN c.odid != 0 THEN c.odid ELSE c.did END \
             FROM revlog r JOIN cards c ON c.id = r.cid WHERE r.id >= ?1 AND {ANSWER_SQL} \
             ORDER BY r.id"
        ))
        .map_err(MataError::from)?;
    let answered = stmt
        .query_map([day_start_secs.saturating_mul(1000)], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(MataError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(MataError::from)?;
    for (card_id, note_id, home) in answered {
        if bury.allows(card_id, note_id, StudyKind::AnsweredToday) {
            bury.record(card_id, note_id, bury_mode(configs, col, home)?);
        }
    }
    Ok(bury)
}

/// What a study session covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum StudyScope {
    /// Every deck not paused (with its subdecks) in Mata's sidecar. Anki has no such
    /// session, so no deck's limits apply above the top-level decks.
    Collection,
    /// One deck and its subdecks, as upstream studies the deck it opens; paused decks
    /// are studied here too, since the user picked them.
    Deck { deck_id: i64 },
}

/// The decks a session covers: every deck id with its chain of ancestors, up to the
/// studied deck or, for the collection, the top level. Only decks in the chain cap a
/// card, matching upstream v3, which ignores the limits of decks above the one studied.
struct DeckTree {
    chains: BTreeMap<i64, Vec<i64>>,
    /// Decks whose cards stay out: paused, or under a paused deck. They keep their chains
    /// so what was studied in them today still counts against their parents' limits.
    excluded: BTreeSet<i64>,
}

impl DeckTree {
    fn new(col: &Collection, scope: StudyScope) -> FfiResult<Self> {
        let decks = col.list_decks()?;
        let root_name = match scope {
            StudyScope::Collection => None,
            StudyScope::Deck { deck_id } => Some(
                decks
                    .iter()
                    .find(|d| d.id == deck_id)
                    .map(|d| d.name.clone())
                    .ok_or_else(|| MataFfiError::not_found(format!("deck {deck_id}")))?,
            ),
        };
        let paused: BTreeSet<i64> = match scope {
            StudyScope::Collection => col.sidecar().paused_decks()?.into_iter().collect(),
            StudyScope::Deck { .. } => BTreeSet::new(),
        };
        let by_name: BTreeMap<&str, i64> = decks.iter().map(|d| (d.name.as_str(), d.id)).collect();
        let prefix = root_name.as_ref().map(|root| format!("{root}::"));
        let mut chains = BTreeMap::new();
        let mut excluded = BTreeSet::new();
        for deck in &decks {
            if let (Some(root), Some(prefix)) = (&root_name, &prefix)
                && deck.name != *root
                && !deck.name.starts_with(prefix.as_str())
            {
                continue;
            }
            let mut chain = Vec::new();
            let mut name = deck.name.as_str();
            loop {
                if let Some(&id) = by_name.get(name) {
                    chain.push(id);
                }
                if root_name.as_deref() == Some(name) {
                    break;
                }
                match name.rfind("::") {
                    Some(cut) => name = &name[..cut],
                    None => break,
                }
            }
            if chain.iter().any(|id| paused.contains(id)) {
                excluded.insert(deck.id);
            }
            chains.insert(deck.id, chain);
        }
        Ok(Self { chains, excluded })
    }

    /// Decks whose cards are studied.
    fn ids(&self) -> BTreeSet<i64> {
        self.chains
            .keys()
            .copied()
            .filter(|id| !self.excluded.contains(id))
            .collect()
    }
}

/// A normal deck's daily limits before anything is studied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DailyLimits {
    pub(crate) new: u32,
    pub(crate) review: u32,
}

/// Upstream `NormalDeck::current_{new,review}_limit`: today's override, else the deck's
/// own limit, else its preset's. `None` for filtered decks.
pub(crate) fn daily_limits(
    col: &Collection,
    configs: &mut DeckConfigs,
    deck_id: i64,
    timing: &SchedTiming,
) -> FfiResult<Option<DailyLimits>> {
    let Some(normal) = normal_deck(col, deck_id)? else {
        return Ok(None);
    };
    let Some(cfg) = configs.for_deck(col, deck_id)? else {
        return Ok(None);
    };
    let today = |limit: Option<mata_core::schema_proto::DayLimit>| {
        limit
            .filter(|l| i64::from(l.today) == timing.days_elapsed)
            .map(|l| l.limit)
    };
    Ok(Some(DailyLimits {
        new: today(normal.new_limit_today)
            .or(normal.new_limit)
            .unwrap_or(cfg.new_per_day),
        review: today(normal.review_limit_today)
            .or(normal.review_limit)
            .unwrap_or(cfg.reviews_per_day),
    }))
}

fn normal_deck(col: &Collection, deck_id: i64) -> FfiResult<Option<NormalDeck>> {
    let blob: Vec<u8> = col
        .anki_connection()
        .query_row("SELECT kind FROM decks WHERE id = ?1", [deck_id], |row| {
            row.get(0)
        })
        .map_err(|_| MataFfiError::not_found(format!("deck {deck_id}")))?;
    Ok(match decode_deck_kind(&blob)?.kind {
        Some(deck_kind::Kind::Normal(normal)) => Some(normal),
        _ => None,
    })
}

/// Today's remaining daily limits for every deck in the tree (see `DailyAllowance`).
fn daily_allowance(
    col: &Collection,
    tree: &DeckTree,
    configs: &mut DeckConfigs,
    timing: &SchedTiming,
) -> FfiResult<DailyAllowance> {
    let day_start_ms = (timing.next_day_at_secs - SECS_PER_DAY) * 1000;
    // Studied today, attributed to each card's current deck. First answer is measured
    // after the card's latest Forget/reset marker, ignoring non-answer revlog rows.
    let mut new_done: BTreeMap<i64, i64> = BTreeMap::new();
    let mut review_done: BTreeMap<i64, i64> = BTreeMap::new();
    let mut stmt = col
        .anki_connection()
        .prepare(&format!(
            "WITH latest_resets AS (
               SELECT cid, MAX(id) AS reset_id FROM revlog
               WHERE type = 4 AND ease = 0 AND factor = 0 GROUP BY cid
             )
             SELECT c.did, r.type,
                    r.id = (
                      SELECT MIN(r2.id) FROM revlog r2
                      WHERE r2.cid = r.cid
                        AND r2.ease BETWEEN 1 AND 4
                        AND r2.type IN (0, 1, 2, 3, 4, 5)
                        AND NOT (r2.type = 3 AND r2.factor = 0)
                        AND r2.id > COALESCE(z.reset_id, 0)
                    )
             FROM revlog r
             JOIN cards c ON c.id = r.cid
             LEFT JOIN latest_resets z ON z.cid = r.cid
             WHERE r.id >= ?1
               AND {ANSWER_SQL}
               AND r.id > COALESCE(z.reset_id, 0)"
        ))
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([day_start_ms], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })
        .map_err(MataError::from)?;
    for row in rows {
        let (deck, rev_type, first_answer) = row.map_err(MataError::from)?;
        if rev_type == REVLOG_LEARN && first_answer {
            *new_done.entry(deck).or_default() += 1;
        } else if rev_type == REVLOG_REVIEW {
            *review_done.entry(deck).or_default() += 1;
        }
    }

    let mut decks = Vec::with_capacity(tree.chains.len());
    for &deck in tree.chains.keys() {
        // A deck's limit counts what was studied anywhere in its subtree.
        let subtree: Vec<i64> = tree
            .chains
            .iter()
            .filter(|(_, chain)| chain.contains(&deck))
            .map(|(id, _)| *id)
            .collect();
        let sum = |done: &BTreeMap<i64, i64>| -> i64 {
            subtree
                .iter()
                .map(|id| done.get(id).copied().unwrap_or(0))
                .sum()
        };
        let (new_limit, review_limit) = match daily_limits(col, configs, deck, timing)? {
            Some(limits) => (i64::from(limits.new), i64::from(limits.review)),
            // Filtered decks are bounded by their search, not daily limits.
            None => (i64::MAX, i64::MAX),
        };
        decks.push((
            deck,
            DeckDay {
                new_limit,
                review_limit,
                new_studied: sum(&new_done),
                review_studied: sum(&review_done),
            },
        ));
    }
    Ok(DailyAllowance::new(decks))
}

/// Progress of [`crate::MataCollection::prepare_scheduler`].
#[uniffi::export(with_foreign)]
pub trait SchedulerPrepareListener: Send + Sync {
    /// `replayed` of `total` reviews have been fed through the model.
    fn on_progress(&self, replayed: u64, total: u64);
}

/// How long one replay slice may hold the collection worker: short enough that a request
/// queued behind it (opening a card, rendering) still feels immediate, long enough that
/// the replay finishes in a few seconds of slices.
pub(crate) const REBUILD_SLICE: std::time::Duration = std::time::Duration::from_millis(50);

/// Replays processed per check of the slice deadline (each takes ~0.1 ms on an M-series
/// Mac); only bounds how far a slice can overrun its deadline.
const REBUILD_ROWS_PER_CHECK: usize = 64;

/// Whether the loaded model's engine is synced with the collection. Cheap cases sync on
/// the spot; a full replay is started or advanced by one `slice` and reports not ready.
fn rwkv_ready(
    state: &mut State,
    timing: &SchedTiming,
    slice: std::time::Duration,
) -> FfiResult<bool> {
    Ok(!matches!(
        advance_rwkv_rebuild_with(state, timing, slice)?,
        RebuildStep::Pending { .. }
    ))
}

/// What one slice of [`advance_rwkv_rebuild`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RebuildStep {
    /// The engine was already in sync (at most it followed newly appended answers), so
    /// queues built before this ranked their reviews with the model.
    Synced,
    /// This slice replayed the rest of the history: queues built before it ranked
    /// reviews by calendar.
    Finished,
    /// The replay goes on; `replayed` of `total` reviews are through the model.
    Pending { replayed: u64, total: u64 },
}

/// Advances (starting if needed) the replay that brings the engine in sync with the
/// collection for up to `slice`.
pub(crate) fn advance_rwkv_rebuild(
    state: &mut State,
    now_ms: i64,
    slice: std::time::Duration,
) -> FfiResult<RebuildStep> {
    let timing = timing(state, now_ms)?;
    advance_rwkv_rebuild_with(state, &timing, slice)
}

fn advance_rwkv_rebuild_with(
    state: &mut State,
    timing: &SchedTiming,
    slice: std::time::Duration,
) -> FfiResult<RebuildStep> {
    let deadline = std::time::Instant::now() + slice;
    let col = &state.col;
    let model = &mut state.model;
    let mut rebuild = match state.rwkv_rebuild.take() {
        Some(rebuild) => rebuild,
        None => match model.engine.start_sync(col, timing)? {
            SyncStart::Done(_) => return Ok(RebuildStep::Synced),
            SyncStart::Rebuild(rebuild) => rebuild,
        },
    };
    loop {
        if model
            .engine
            .continue_rebuild(&mut rebuild, REBUILD_ROWS_PER_CHECK)?
        {
            model.engine.finish_rebuild(col, rebuild)?;
            return Ok(RebuildStep::Finished);
        }
        if std::time::Instant::now() >= deadline {
            let (done, total) = rebuild.progress();
            state.rwkv_rebuild = Some(rebuild);
            return Ok(RebuildStep::Pending {
                replayed: done as u64,
                total: total as u64,
            });
        }
    }
}

/// An RWKV-Instant ranking of every review card in the collection, reused across queue
/// builds and deck counts.
///
/// Ranking scores every review card (thousands), so the deck list ranks once for all of
/// its decks and the calls between two answers (queue, counts, deck list) share one
/// ranking. It stays valid while nothing wrote to the collection — any answer, the
/// session's own included, moves the model states other cards' recall depends on — and
/// for one learn-ahead window (`collapseTime`), the span within which Anki already treats
/// cards as due "now".
pub(crate) struct RankingCache {
    token: ChangeToken,
    timing: SchedTiming,
    built_at_ms: i64,
    scores: Vec<CardScore>,
}

impl RankingCache {
    fn valid_for(
        &self,
        token: ChangeToken,
        timing: SchedTiming,
        now_ms: i64,
        window_ms: i64,
    ) -> bool {
        self.token == token
            && self.timing == timing
            && (self.built_at_ms..self.built_at_ms.saturating_add(window_ms)).contains(&now_ms)
    }
}

/// Today's study counts: a queue's entries by kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct QueueCounts {
    pub new_count: u32,
    pub learn_count: u32,
    pub review_count: u32,
}

impl QueueCounts {
    pub(crate) fn of<'a, I>(queue: I) -> FfiResult<Self>
    where
        I: IntoIterator<Item = &'a QueuedCard>,
        I::IntoIter: Clone,
    {
        let queue = queue.into_iter();
        let count = |kind: QueueKind| -> FfiResult<u32> {
            let n = queue.clone().filter(|q| q.kind == kind).count();
            u32::try_from(n)
                .map_err(|_| MataFfiError::invalid(format!("{n} queued cards exceed u32")))
        };
        Ok(Self {
            new_count: count(QueueKind::New)?,
            learn_count: count(QueueKind::Learning)?,
            review_count: count(QueueKind::Review)?,
        })
    }
}

/// Today's queue for a scope.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StudyQueue {
    /// What a session may show now, in study order.
    pub cards: Vec<QueuedCard>,
    /// Learning cards due today that repeat spacing holds back until other answers or time
    /// allow (see `SpacedLearning`). The session shows them later, so they are left today.
    pub held: Vec<QueuedCard>,
}

impl StudyQueue {
    /// Everything left today, held learning cards included.
    pub(crate) fn left(&self) -> impl Iterator<Item = &QueuedCard> + Clone {
        self.cards.iter().chain(&self.held)
    }

    pub(crate) fn counts(&self) -> FfiResult<QueueCounts> {
        QueueCounts::of(self.left())
    }
}

/// Every review card in the collection, whatever deck is being studied, so one ranking
/// serves every deck.
fn review_card_ids(col: &Collection) -> FfiResult<Vec<i64>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT id FROM cards WHERE queue = ?1 ORDER BY id")
        .map_err(MataError::from)?;
    let ids = stmt
        .query_map([QUEUE_REVIEW], |row| row.get(0))
        .map_err(MataError::from)?
        .collect::<Result<Vec<i64>, _>>()
        .map_err(MataError::from)?;
    Ok(ids)
}

/// Today's study queue for `scope`, in study order. Reviews are every review card whose
/// predicted recall is below its deck's desired retention, weakest first. Until the model
/// has replayed the history (`prepare_scheduler`) they are calendar-due, so a large
/// collection opens at once instead of after the replay.
pub(crate) fn build_queue(
    state: &mut State,
    scope: StudyScope,
    now_ms: i64,
) -> FfiResult<StudyQueue> {
    let timing = timing(state, now_ms)?;
    // Upstream unburies when it builds the queues for a new study day.
    let today = u32::try_from(timing.days_elapsed).map_err(|_| {
        MataFfiError::invalid(format!(
            "study day {} is before the collection was created",
            timing.days_elapsed
        ))
    })?;
    state
        .col
        .unbury_if_day_rolled_over(today, state.clock.as_ref())?;
    let queue = queue_at(state, scope, now_ms, timing)?;
    if scope == StudyScope::Collection && queue.reviews_ranked {
        record_study_day(state, now_ms, &queue.queue)?;
    }
    Ok(queue.queue)
}

/// A queue build, and whether RWKV-Instant ranked its reviews.
struct Queue {
    queue: StudyQueue,
    /// `false` while the model replays history and reviews come in calendar order.
    reviews_ranked: bool,
    /// Review cards whose predicted recall was within the backends' tolerance of their
    /// deck's target (`mata_core::ReplayCheckpoint::borderline`).
    borderline: u32,
}

/// Keeps the fewest cards this study day's collection study has shown, when the sync
/// server shares them. Only queues the model ranked count: the calendar order shown while
/// it catches up holds other cards, possibly fewer, and the fewest would stick for the day.
fn record_study_day(state: &State, now_ms: i64, queue: &StudyQueue) -> FfiResult<()> {
    let sidecar = state.col.sidecar();
    if !sidecar.records_study_days()? {
        return Ok(());
    }
    // The day is named by the local date it starts on: until the rollover hour, local
    // time still belongs to the previous date's study day.
    let local_secs = now_ms.div_euclid(1000) + i64::from(state.utc_offset_secs);
    let since_rollover = local_secs - i64::from(rollover_hour(&state.col)?) * 3600;
    let day = i32::try_from(since_rollover.div_euclid(86_400)).map_err(|_| {
        MataFfiError::invalid(format!("study day at {local_secs}s local is out of range"))
    })?;
    // New cards are optional, so they never count against a day.
    let left = queue.left().filter(|q| q.kind != QueueKind::New).count();
    let record = mata_core::StudyDayRecord {
        day: mata_core::StudyDay(day),
        cards_left: u32::try_from(left)
            .map_err(|_| MataFfiError::invalid(format!("{left} queued cards exceed u32")))?,
        observed_at_ms: now_ms,
    };
    sidecar.merge_study_days(&mata_core::StudyDays::observed(record)?)?;
    Ok(())
}

/// What `scope` will hold when the next study day starts, if nothing is studied before
/// then: today's leftovers plus what falls due, with the limits renewed. Cards buried today
/// are left out though upstream unburies them at the rollover; a forecast changes nothing.
pub(crate) fn forecast_next_day(
    state: &mut State,
    scope: StudyScope,
    now_ms: i64,
) -> FfiResult<QueueCounts> {
    let today = timing(state, now_ms)?;
    let at_ms = today.next_day_at_secs.saturating_mul(1000);
    let next = timing(state, at_ms)?;
    // A forecast must not replace today's cached ranking.
    let cached = state.instant_ranking.take();
    let queue = queue_at(state, scope, at_ms, next);
    state.instant_ranking = cached;
    queue?.queue.counts()
}

/// Upstream's "Allow same day review for (re)learning steps" (on by default). Off, a review
/// card answered today is not offered again by RWKV-Instant until the next study day.
pub(crate) const SAME_DAY_REVIEWS_KEY: &str = "fsrsShortTermWithStepsEnabled";

/// Revlog rows that are genuine answers, as the model's history reads them.
const ANSWER_SQL: &str =
    "r.ease BETWEEN 1 AND 4 AND r.type IN (0, 1, 2, 3, 4, 5) AND NOT (r.type = 3 AND r.factor = 0)";

/// What RWKV-Instant's repeat spacing needs to know about recent answers.
struct RecentAnswers {
    /// Answers to other cards in the studied decks since each card's last answer.
    intervening: BTreeMap<i64, u32>,
    /// Last answer (seconds) of every card answered since the lookback start.
    last_answer_secs: BTreeMap<i64, i64>,
}

impl RecentAnswers {
    fn read(
        col: &Collection,
        decks: &BTreeSet<i64>,
        window: u32,
        since_secs: i64,
    ) -> FfiResult<Self> {
        let conn = col.anki_connection();
        let mut recent = Vec::new();
        if window > 0 {
            // Newest first, stopping once `window` answers in the studied decks are seen.
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT r.cid, CASE WHEN c.odid != 0 THEN c.odid ELSE c.did END \
                     FROM revlog r JOIN cards c ON c.id = r.cid WHERE {ANSWER_SQL} \
                     ORDER BY r.id DESC"
                ))
                .map_err(MataError::from)?;
            let mut rows = stmt.query([]).map_err(MataError::from)?;
            while recent.len() < window as usize {
                let Some(row) = rows.next().map_err(MataError::from)? else {
                    break;
                };
                let deck: i64 = row.get(1).map_err(MataError::from)?;
                if decks.contains(&deck) {
                    recent.push(row.get::<_, i64>(0).map_err(MataError::from)?);
                }
            }
        }
        let mut stmt = conn
            .prepare(&format!(
                "SELECT r.cid, MAX(r.id) FROM revlog r WHERE r.id >= ?1 AND {ANSWER_SQL} GROUP BY r.cid"
            ))
            .map_err(MataError::from)?;
        let last_answer_secs = stmt
            .query_map([since_secs.saturating_mul(1000)], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?.div_euclid(1000),
                ))
            })
            .map_err(MataError::from)?
            .collect::<Result<BTreeMap<_, _>, _>>()
            .map_err(MataError::from)?;
        Ok(Self {
            intervening: intervening_reviews(&recent, window),
            last_answer_secs,
        })
    }

    fn allows(&self, spacing: RepeatSpacing, card_id: i64, now_secs: i64) -> bool {
        let elapsed = self.last_answer_secs.get(&card_id).map(|&at| now_secs - at);
        spacing.allows(elapsed, self.intervening.get(&card_id).copied())
    }
}

/// The repeat spacing that governs each studied card. Studying a deck uses that deck's
/// preset for every card, as upstream's queue builder does (a filtered deck has none, so
/// nothing is spaced); the whole-collection session, which Anki lacks, uses each card's
/// home deck preset.
fn repeat_spacing(
    col: &Collection,
    scope: StudyScope,
    tree: &DeckTree,
    configs: &mut DeckConfigs,
) -> FfiResult<BTreeMap<i64, RepeatSpacing>> {
    let of = |config: Option<&DeckConfigProto>| -> FfiResult<RepeatSpacing> {
        match config {
            Some(cfg) => Ok(RepeatSpacing::from_deck_config_other(&cfg.other)?),
            None => Ok(RepeatSpacing {
                min_intervening_reviews: 0,
                min_elapsed_secs: 0,
            }),
        }
    };
    let mut out = BTreeMap::new();
    match scope {
        StudyScope::Deck { deck_id } => {
            let spacing = of(configs.for_deck(col, deck_id)?)?;
            for deck in tree.ids() {
                out.insert(deck, spacing);
            }
        }
        StudyScope::Collection => {
            for deck in tree.ids() {
                out.insert(deck, of(configs.for_deck(col, deck)?)?);
            }
        }
    }
    Ok(out)
}

fn queue_at(
    state: &mut State,
    scope: StudyScope,
    now_ms: i64,
    timing: SchedTiming,
) -> FfiResult<Queue> {
    let learn_ahead = learn_ahead_secs(&state.col)?;
    let tree = DeckTree::new(&state.col, scope)?;
    let mut configs = DeckConfigs::default();
    let mut limits = daily_allowance(&state.col, &tree, &mut configs, &timing)?;
    let cards = tree_cards(&state.col, &tree.ids())?;
    let chain = |deck: i64| -> &[i64] { tree.chains.get(&deck).map_or(&[], Vec::as_slice) };
    let now_secs = now_ms.div_euclid(1000);

    // RWKV-Instant's same-day repeat spacing (see `mata_scheduler::RepeatSpacing`).
    let spacings = repeat_spacing(&state.col, scope, &tree, &mut configs)?;
    let spacing_of = |c: &CardRow| -> RepeatSpacing {
        spacings
            .get(&c.home_deck_id)
            .or_else(|| spacings.get(&c.deck_id))
            .copied()
            .unwrap_or(RepeatSpacing {
                min_intervening_reviews: 0,
                min_elapsed_secs: 0,
            })
    };
    let same_day_reviews = config_bool(&state.col, SAME_DAY_REVIEWS_KEY, true)?;
    let day_start_secs = timing.next_day_at_secs - 86_400;
    let window = spacings
        .values()
        .map(|s| s.min_intervening_reviews)
        .max()
        .unwrap_or(0);
    let max_elapsed = spacings
        .values()
        .map(|s| i64::from(s.min_elapsed_secs))
        .max()
        .unwrap_or(0);
    let lookback = if same_day_reviews {
        now_secs - max_elapsed
    } else {
        (now_secs - max_elapsed).min(day_start_secs)
    };
    let recent = RecentAnswers::read(&state.col, &tree.ids(), window, lookback)?;
    let spaced = |c: &CardRow, relaxed: bool| -> bool {
        let spacing = spacing_of(c);
        let spacing = if relaxed {
            spacing.without_intervening_reviews()
        } else {
            spacing
        };
        recent.allows(spacing, c.id, now_secs)
    };
    let mut bury = sibling_bury(&state.col, &mut configs, day_start_secs)?;
    // Upstream gathers intraday learning first, so its notes bury siblings gathered later.
    for c in cards.iter().filter(|c| c.queue == QUEUE_LEARNING) {
        bury.record(
            c.id,
            c.note_id,
            bury_mode(&mut configs, &state.col, c.home_deck_id)?,
        );
    }

    // Upstream v3 presents intraday learning due *now* first, then the main queue,
    // and only shows cards within the learn-ahead window once the main queue is empty
    // (`CardQueues::iter`); otherwise a card answered at a 10m step would jump ahead
    // of every waiting review and new card.
    let mut in_window: Vec<&CardRow> = cards
        .iter()
        .filter(|c| c.queue == QUEUE_LEARNING && c.due <= now_secs + learn_ahead)
        .collect();
    in_window.sort_by_key(|c| (c.due, c.id));
    // Spacing holds learning cards back too, even when a step is due or learn-ahead would
    // offer it early; their due times are left alone.
    let intraday = SpacedLearning::split(in_window, |c| spaced(c, false));
    let (intraday_now, intraday_ahead): (Vec<&CardRow>, Vec<&CardRow>) = intraday
        .offered
        .iter()
        .copied()
        .partition(|c| c.due <= now_secs);
    let learning = |c: &&CardRow| QueuedCard {
        card_id: c.id,
        kind: QueueKind::Learning,
        retrievability: None,
    };
    let mut out: Vec<QueuedCard> = intraday_now.iter().map(learning).collect();

    let mut interday: Vec<&CardRow> = cards
        .iter()
        .filter(|c| c.queue == QUEUE_DAY_LEARNING && c.due <= timing.days_elapsed)
        .collect();
    interday.sort_by_key(|c| (c.due, c.id));
    // A held card takes its place in the review limit now: it is studied today either way.
    let mut interday_held: Vec<&CardRow> = Vec::new();
    for &c in &interday {
        if !bury.allows(c.id, c.note_id, StudyKind::InterdayLearning)
            || !limits.take_review(chain(c.deck_id))
        {
            continue;
        }
        if !spaced(c, false) {
            interday_held.push(c);
            continue;
        }
        bury.record(
            c.id,
            c.note_id,
            bury_mode(&mut configs, &state.col, c.home_deck_id)?,
        );
        out.push(QueuedCard {
            card_id: c.id,
            kind: QueueKind::Learning,
            retrievability: None,
        });
    }

    let reviews: Vec<&CardRow> = cards.iter().filter(|c| c.queue == QUEUE_REVIEW).collect();
    // A still-valid ranking needs no model work at all (see `RankingCache`). Otherwise,
    // until the model has replayed the history (seconds on a large, freshly downloaded
    // collection) reviews come in calendar order instead of blocking: a queue build only
    // starts the replay, and `MataCollection::prepare_scheduler` advances it in slices.
    let token = state.col.change_token()?;
    let window_ms = learn_ahead.saturating_mul(1000);
    let cache_valid = state
        .instant_ranking
        .as_ref()
        .is_some_and(|c| c.valid_for(token, timing, now_ms, window_ms));
    let model_ready = cache_valid || rwkv_ready(state, &timing, std::time::Duration::ZERO)?;
    let mut borderline: u32 = 0;
    if model_ready {
        let by_id: BTreeMap<i64, &CardRow> = reviews.iter().map(|c| (c.id, *c)).collect();
        let cached = state.instant_ranking.take().filter(|_| cache_valid);
        let cache = match cached {
            Some(cache) => cache,
            None => {
                // The day boundary feeds the model's features, so it must be the
                // collection's; the retention/interval fields are unused by ranking
                // (filtering below is per deck).
                let config = SchedulerConfig {
                    rollover_hour: rollover_hour(&state.col)?,
                    utc_offset_secs: state.utc_offset_secs,
                    ..SchedulerConfig::default()
                };
                let ids = review_card_ids(&state.col)?;
                let col = &state.col;
                let model = &mut state.model;
                let scores = rank_instant(
                    col,
                    &mut model.engine,
                    model.backend.as_ref(),
                    &ids,
                    now_ms,
                    &config,
                )?;
                RankingCache {
                    token,
                    timing,
                    built_at_ms: now_ms,
                    scores,
                }
            }
        };
        let cache = state.instant_ranking.insert(cache);
        for score in &cache.scores {
            let Some(card) = by_id.get(&score.card_id) else {
                continue;
            };
            let target = match configs.for_deck(&state.col, card.home_deck_id)? {
                Some(cfg) => retention(cfg)?,
                None => continue,
            };
            // Metal scores within this of the CPU reference, so a backend may put such a
            // card on either side of its target. Counted cards are review cards, which
            // number fewer than u32::MAX (`QueueCounts::of`).
            if (score.retrievability - target).abs() <= mata_metal::METAL_CPU_TOLERANCE {
                borderline += 1;
            }
            let answered_today = recent
                .last_answer_secs
                .get(&card.id)
                .is_some_and(|&at| at >= day_start_secs);
            if score.retrievability < target
                && !(answered_today && !same_day_reviews)
                && spaced(card, false)
                && bury.allows(card.id, card.note_id, StudyKind::Review)
                && limits.take_review(chain(card.deck_id))
            {
                bury.record(
                    card.id,
                    card.note_id,
                    bury_mode(&mut configs, &state.col, card.home_deck_id)?,
                );
                out.push(QueuedCard {
                    card_id: card.id,
                    kind: QueueKind::Review,
                    retrievability: Some(score.retrievability),
                });
            }
        }
    } else {
        let mut due: Vec<&CardRow> = reviews
            .into_iter()
            .filter(|c| c.due <= timing.days_elapsed)
            .collect();
        due.sort_by_key(|c| (c.due, c.id));
        for c in due {
            if bury.allows(c.id, c.note_id, StudyKind::Review)
                && limits.take_review(chain(c.deck_id))
            {
                bury.record(
                    c.id,
                    c.note_id,
                    bury_mode(&mut configs, &state.col, c.home_deck_id)?,
                );
                out.push(QueuedCard {
                    card_id: c.id,
                    kind: QueueKind::Review,
                    retrievability: None,
                });
            }
        }
    }

    let mut new: Vec<&CardRow> = cards.iter().filter(|c| c.queue == QUEUE_NEW).collect();
    new.sort_by_key(|c| (c.due, c.id));
    for c in new {
        // A note waiting for a prerequisite is not introduced, and does not use the limit.
        if bury.introduces(c.note_id)
            && bury.allows(c.id, c.note_id, StudyKind::New)
            && limits.take_new(chain(c.deck_id))
        {
            bury.record(
                c.id,
                c.note_id,
                bury_mode(&mut configs, &state.col, c.home_deck_id)?,
            );
            out.push(QueuedCard {
                card_id: c.id,
                kind: QueueKind::New,
                retrievability: None,
            });
        }
    }
    out.extend(intraday_ahead.iter().map(learning));
    // Upstream drops the intervening-answers minimum for learning cards when nothing else
    // could be shown: with no other card to answer it would never be met. If that frees
    // nothing, wall time alone holds them, and the session must not end with learning
    // cards due today (see `SpacedLearning::release_idle`).
    let mut held = intraday;
    held.held.extend(interday_held);
    while out.is_empty() && !held.held.is_empty() {
        let released = held.release_idle(|c| spaced(c, true));
        let (intraday_released, interday_released): (Vec<&CardRow>, Vec<&CardRow>) = released
            .into_iter()
            .partition(|c| c.queue == QUEUE_LEARNING);
        let (now_due, ahead): (Vec<&CardRow>, Vec<&CardRow>) = intraday_released
            .into_iter()
            .partition(|c| c.due <= now_secs);
        out.extend(now_due.iter().map(learning));
        for c in interday_released {
            if !bury.allows(c.id, c.note_id, StudyKind::InterdayLearning) {
                continue;
            }
            bury.record(
                c.id,
                c.note_id,
                bury_mode(&mut configs, &state.col, c.home_deck_id)?,
            );
            out.push(learning(&c));
        }
        out.extend(ahead.iter().map(learning));
    }
    let held = held.held.iter().map(learning).collect();
    Ok(Queue {
        queue: StudyQueue { cards: out, held },
        reviews_ranked: model_ready,
        borderline,
    })
}

pub(crate) fn model_info(state: &State) -> ModelInfo {
    state.model.info()
}
