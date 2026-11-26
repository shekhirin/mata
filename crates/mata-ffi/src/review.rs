//! Review session: study queue, interval preview, answering and LIFO undo.
//!
//! Scheduling sits behind [`CardScheduler`] so the RWKV engines can slot in without changing
//! the Swift API. Today only FSRS-5 is wired: the RWKV implementation is being rebuilt
//! around native `anki-rwkv` bundles.
// TODO(rwkv): add `SchedulerKind::RwkvInstant`/`RwkvCurve` backed by `mata-scheduler` (and
// `mata-metal` on Apple targets) once the native anki-rwkv bundle loader lands; the queue
// for RWKV-Instant must rank by live retrievability instead of `cards.due`.

use std::collections::BTreeSet;
use std::sync::Arc;

use mata_core::{CardRecord, Collection, ReviewCommit};
use mata_scheduler::{FsrsMemoryState, FsrsScheduler};

use crate::error::{FfiResult, MataFfiError};
use crate::types::CardInfo;
use crate::worker::{State, Worker};

const MS_PER_DAY: f64 = 86_400_000.0;
const SECS_PER_DAY: i64 = 86_400;

/// Anki `cards.type` / `cards.queue` / `revlog.type` values written by FSRS reviews.
const CARD_TYPE_NEW: i64 = 0;
const CARD_TYPE_REVIEW: i64 = 2;
const QUEUE_NEW: i64 = 0;
const QUEUE_REVIEW: i64 = 2;
const REVLOG_TYPE_LEARN: i64 = 0;
const REVLOG_TYPE_REVIEW: i64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Rating {
    Again,
    Hard,
    Good,
    Easy,
}

impl Rating {
    fn to_core(self) -> mata_scheduler::Rating {
        match self {
            Rating::Again => mata_scheduler::Rating::Again,
            Rating::Hard => mata_scheduler::Rating::Hard,
            Rating::Good => mata_scheduler::Rating::Good,
            Rating::Easy => mata_scheduler::Rating::Easy,
        }
    }
}

/// Scheduler selection for a review session.
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Enum)]
pub enum SchedulerKind {
    /// FSRS-5 with default weights; `desired_retention` must be within (0, 1).
    Fsrs5 { desired_retention: f32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct IntervalPreview {
    pub again_days: i64,
    pub hard_days: i64,
    pub good_days: i64,
    pub easy_days: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ReviewResult {
    pub card_id: i64,
    pub rating: Rating,
    pub interval_days: i64,
    /// Anki day number (days since collection creation) when the card is next due.
    pub due_day: i64,
    pub revlog_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct UndoInfo {
    /// The card as it was before the undone answer.
    pub card: CardInfo,
    pub removed_revlog_id: i64,
}

/// Narrow scheduling seam: every engine answers the same three questions.
pub(crate) trait CardScheduler: Send + Sync {
    fn preview(
        &self,
        col: &Collection,
        card: &CardRecord,
        now_ms: i64,
    ) -> FfiResult<IntervalPreview>;

    /// Next interval in whole days (>= 1) for answering `card` with `rating` at `now_ms`.
    fn interval_days(
        &self,
        col: &Collection,
        card: &CardRecord,
        rating: Rating,
        now_ms: i64,
    ) -> FfiResult<i64>;
}

struct Fsrs5 {
    fsrs: FsrsScheduler,
}

impl Fsrs5 {
    fn new(desired_retention: f32) -> FfiResult<Self> {
        if !(desired_retention > 0.0 && desired_retention < 1.0) {
            return Err(MataFfiError::invalid(format!(
                "desired_retention {desired_retention} must be within (0, 1)"
            )));
        }
        Ok(Self {
            fsrs: FsrsScheduler::default_with_retention(desired_retention),
        })
    }

    /// Replays the card's answered reviews (oldest first) into an FSRS memory state.
    fn memory(&self, col: &Collection, card_id: i64) -> FfiResult<Option<(FsrsMemoryState, i64)>> {
        let mut memory: Option<(FsrsMemoryState, i64)> = None;
        for (at_ms, ease) in answered_reviews(col, card_id)? {
            let Some(rating) = mata_scheduler::Rating::from_ease(ease) else {
                continue;
            };
            let elapsed = memory.map_or(0.0, |(_, prev_ms)| days_between(prev_ms, at_ms));
            let step = self.fsrs.step(memory.map(|(m, _)| m), rating, elapsed)?;
            memory = Some((step.memory_state, at_ms));
        }
        Ok(memory)
    }
}

impl CardScheduler for Fsrs5 {
    fn preview(
        &self,
        col: &Collection,
        card: &CardRecord,
        now_ms: i64,
    ) -> FfiResult<IntervalPreview> {
        let memory = self.memory(col, card.id)?;
        let next = |rating: Rating| -> FfiResult<i64> { self.next(memory, rating, now_ms) };
        Ok(IntervalPreview {
            again_days: next(Rating::Again)?,
            hard_days: next(Rating::Hard)?,
            good_days: next(Rating::Good)?,
            easy_days: next(Rating::Easy)?,
        })
    }

    fn interval_days(
        &self,
        col: &Collection,
        card: &CardRecord,
        rating: Rating,
        now_ms: i64,
    ) -> FfiResult<i64> {
        let memory = self.memory(col, card.id)?;
        self.next(memory, rating, now_ms)
    }
}

impl Fsrs5 {
    fn next(
        &self,
        memory: Option<(FsrsMemoryState, i64)>,
        rating: Rating,
        now_ms: i64,
    ) -> FfiResult<i64> {
        let elapsed = match memory {
            Some((_, last_ms)) if now_ms < last_ms => {
                return Err(MataFfiError::invalid(format!(
                    "answer time {now_ms} precedes the card's last review {last_ms}"
                )));
            }
            Some((_, last_ms)) => days_between(last_ms, now_ms),
            None => 0.0,
        };
        let step = self
            .fsrs
            .step(memory.map(|(m, _)| m), rating.to_core(), elapsed)?;
        assert!(step.interval_days >= 1.0 && step.interval_days.is_finite());
        Ok((step.interval_days as i64).min(i64::from(mata_scheduler::ANKI_IVL_MAX_DAYS)))
    }
}

fn answered_reviews(col: &Collection, card_id: i64) -> FfiResult<Vec<(i64, i64)>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT id, ease FROM revlog WHERE cid = ?1 ORDER BY id")
        .map_err(mata_core::MataError::from)?;
    let rows = stmt
        .query_map([card_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(mata_core::MataError::from)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(mata_core::MataError::from)?);
    }
    Ok(out)
}

fn days_between(from_ms: i64, to_ms: i64) -> f32 {
    assert!(to_ms >= from_ms, "review timestamps must be non-decreasing");
    ((to_ms - from_ms) as f64 / MS_PER_DAY) as f32
}

/// Days since `col.crt` in Anki's day numbering (`cards.due` for review cards).
// Anki also shifts the day boundary by the user's rollover hour; Mata uses midnight UTC
// until deck/collection config exposes `rollover`, matching mata-scheduler.
fn today_day(col: &Collection, now_ms: i64) -> FfiResult<i64> {
    let crt: i64 = col
        .anki_connection()
        .query_row("SELECT crt FROM col WHERE id = 1", [], |row| row.get(0))
        .map_err(mata_core::MataError::from)?;
    let elapsed = now_ms.div_euclid(1000) - crt;
    if elapsed < 0 {
        return Err(MataFfiError::invalid(format!(
            "time {now_ms} is before the collection creation time"
        )));
    }
    Ok(elapsed / SECS_PER_DAY)
}

/// Deck plus all `deck::*` descendants, matching how Anki studies a parent deck.
pub(crate) fn deck_with_children(col: &Collection, deck_id: i64) -> FfiResult<BTreeSet<i64>> {
    let decks = col.list_decks()?;
    let root = decks
        .iter()
        .find(|d| d.id == deck_id)
        .ok_or_else(|| MataFfiError::not_found(format!("deck {deck_id}")))?;
    let prefix = format!("{}::", root.name);
    Ok(decks
        .iter()
        .filter(|d| d.id == deck_id || d.name.starts_with(&prefix))
        .map(|d| d.id)
        .collect())
}

/// Study session over one deck tree with a fixed scheduler.
#[derive(uniffi::Object)]
pub struct ReviewSession {
    worker: Worker,
    deck_ids: Arc<BTreeSet<i64>>,
    scheduler: Arc<dyn CardScheduler>,
}

impl ReviewSession {
    pub(crate) fn new(
        worker: Worker,
        deck_ids: BTreeSet<i64>,
        kind: SchedulerKind,
    ) -> FfiResult<Self> {
        let scheduler: Arc<dyn CardScheduler> = match kind {
            SchedulerKind::Fsrs5 { desired_retention } => Arc::new(Fsrs5::new(desired_retention)?),
        };
        Ok(Self {
            worker,
            deck_ids: Arc::new(deck_ids),
            scheduler,
        })
    }
}

#[uniffi::export]
impl ReviewSession {
    /// Cards to study now: due learning/review cards (earliest first), then new cards in
    /// position order, at most `limit` in total.
    // Deck-config daily limits (new/reviews per day) are not applied yet: callers pass
    // the limit they want to show.
    pub async fn queue(&self, limit: u32) -> FfiResult<Vec<i64>> {
        let deck_ids = Arc::clone(&self.deck_ids);
        self.worker
            .call(move |state| {
                let col = &state.col;
                let clock = state.clock.as_ref();
                let mut due = Vec::new();
                for id in col.find_cards("is:due", clock)? {
                    if let Some(card) = col.get_card(id)?
                        && deck_ids.contains(&card.deck_id)
                    {
                        due.push(card);
                    }
                }
                due.sort_by_key(|c| (c.queue, c.due, c.id));
                let mut new = Vec::new();
                for id in col.find_cards("is:new", clock)? {
                    if let Some(card) = col.get_card(id)?
                        && card.queue == QUEUE_NEW
                        && deck_ids.contains(&card.deck_id)
                    {
                        new.push(card);
                    }
                }
                new.sort_by_key(|c| (c.due, c.id));
                Ok(due
                    .iter()
                    .chain(&new)
                    .take(limit as usize)
                    .map(|c| c.id)
                    .collect())
            })
            .await
    }

    pub async fn preview(&self, card_id: i64) -> FfiResult<IntervalPreview> {
        let scheduler = Arc::clone(&self.scheduler);
        self.worker
            .call(move |state| {
                let card = load_card(&state.col, card_id)?;
                let now = state.clock.now_epoch_ms();
                scheduler.preview(&state.col, &card, now)
            })
            .await
    }

    /// Records an answer. `answer_time_ms` is how long the user took (Anki `revlog.time`).
    pub async fn answer(
        &self,
        card_id: i64,
        rating: Rating,
        answer_time_ms: u32,
    ) -> FfiResult<ReviewResult> {
        let scheduler = Arc::clone(&self.scheduler);
        self.worker
            .call(move |state| {
                let now = state.clock.now_epoch_ms();
                answer_card(
                    state,
                    scheduler.as_ref(),
                    card_id,
                    rating,
                    answer_time_ms,
                    now,
                )
            })
            .await
    }

    /// Undoes the most recent answer in the collection (LIFO), restoring card and state.
    pub async fn undo(&self) -> FfiResult<UndoInfo> {
        self.worker
            .call(|state| {
                let undone = state.col.undo_last_review()?;
                Ok(UndoInfo {
                    card: CardInfo::try_from(undone.restored_card)?,
                    removed_revlog_id: undone.removed_revlog_id,
                })
            })
            .await
    }
}

fn load_card(col: &Collection, card_id: i64) -> FfiResult<CardRecord> {
    col.get_card(card_id)?
        .ok_or_else(|| MataFfiError::not_found(format!("card {card_id}")))
}

fn answer_card(
    state: &mut State,
    scheduler: &dyn CardScheduler,
    card_id: i64,
    rating: Rating,
    answer_time_ms: u32,
    now_ms: i64,
) -> FfiResult<ReviewResult> {
    let card = load_card(&state.col, card_id)?;
    let ivl = scheduler.interval_days(&state.col, &card, rating, now_ms)?;
    let due = today_day(&state.col, now_ms)? + ivl;
    let lapsed = rating == Rating::Again && card.card_type == CARD_TYPE_REVIEW;
    // FSRS schedules in whole days; learning steps are not modelled, so every answer
    // graduates to the review queue (as mata-scheduler's RWKV paths do).
    let review = ReviewCommit {
        card_id,
        now_epoch_ms: now_ms,
        ease: rating.to_core().ease(),
        rev_type: if card.card_type == CARD_TYPE_NEW {
            REVLOG_TYPE_LEARN
        } else {
            REVLOG_TYPE_REVIEW
        },
        time_ms: i64::from(answer_time_ms),
        next_card_type: CARD_TYPE_REVIEW,
        next_queue: QUEUE_REVIEW,
        next_due: due,
        next_ivl: ivl,
        next_factor: card.factor,
        next_reps: card.reps + 1,
        next_lapses: card.lapses + i64::from(lapsed),
        next_left: 0,
    };
    let revlog = state.col.commit_review(review, None)?;
    Ok(ReviewResult {
        card_id,
        rating,
        interval_days: ivl,
        due_day: due,
        revlog_id: revlog.id,
    })
}
