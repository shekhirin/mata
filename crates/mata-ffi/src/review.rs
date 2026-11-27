//! Review session: study queue, interval preview, answering and LIFO undo.

use crate::error::{FfiResult, MataFfiError};
use crate::scheduling::{self, QueueCounts, QueuedCard, Rating, SchedulerKind};
use crate::types::{CardInfo, CardQueue, RenderedCard};
use crate::worker::Worker;

/// Delay until the card is shown again for each answer, in seconds (learning steps are
/// minutes; review intervals are whole days).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct IntervalPreview {
    pub again_secs: i64,
    pub hard_secs: i64,
    pub good_secs: i64,
    pub easy_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ReviewResult {
    pub card_id: i64,
    pub rating: Rating,
    pub queue: CardQueue,
    /// Seconds until the card is due again (whole days for review cards).
    pub interval_secs: i64,
    /// `cards.due` after the answer: epoch seconds (intraday learning) or day number.
    pub due: i64,
    pub revlog_id: i64,
}

/// Everything the study screen needs to show the next card, gathered in one worker call:
/// a transition costs one queue build and one round trip instead of five.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct NextCard {
    pub queued: QueuedCard,
    pub card: CardInfo,
    pub rendered: RenderedCard,
    pub preview: IntervalPreview,
    /// What is left of today's queue, this card included.
    pub counts: QueueCounts,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct UndoInfo {
    /// The card as it was before the undone answer.
    pub card: CardInfo,
    pub removed_revlog_id: i64,
}

fn queue_of(raw: i64) -> FfiResult<CardQueue> {
    Ok(match raw {
        0 => CardQueue::New,
        1 => CardQueue::Learning,
        2 => CardQueue::Review,
        3 => CardQueue::DayLearning,
        other => {
            return Err(MataFfiError::invalid(format!(
                "unexpected planned queue {other}"
            )));
        }
    })
}

/// Study session over one deck tree with a fixed scheduler.
#[derive(uniffi::Object)]
pub struct ReviewSession {
    worker: Worker,
    deck_id: i64,
    kind: SchedulerKind,
}

impl ReviewSession {
    pub(crate) fn new(worker: Worker, deck_id: i64, kind: SchedulerKind) -> Self {
        Self {
            worker,
            deck_id,
            kind,
        }
    }
}

#[uniffi::export]
impl ReviewSession {
    pub fn scheduler(&self) -> SchedulerKind {
        self.kind
    }

    /// Today's queue in study order, after deck-options daily limits: due learning cards,
    /// then reviews (weakest predicted recall first under RWKV-Instant, calendar-due
    /// otherwise), then new cards. At most `limit` entries.
    pub async fn queue(&self, limit: u32) -> FfiResult<Vec<QueuedCard>> {
        let (deck_id, kind) = (self.deck_id, self.kind);
        self.worker
            .call(move |state| {
                let now = state.clock.now_epoch_ms();
                let mut queue = scheduling::build_queue(state, deck_id, kind, true, now)?;
                queue.truncate(limit as usize);
                Ok(queue)
            })
            .await
    }

    /// What is left of today's queue, by kind: the whole of [`Self::queue`], counted.
    /// Under RWKV-Instant every answer re-ranks, so reviews can change by more than one.
    pub async fn counts(&self) -> FfiResult<QueueCounts> {
        let (deck_id, kind) = (self.deck_id, self.kind);
        self.worker
            .call(move |state| {
                let now = state.clock.now_epoch_ms();
                QueueCounts::of(&scheduling::build_queue(state, deck_id, kind, true, now)?)
            })
            .await
    }

    /// The first card of [`Self::queue`] with its render, interval preview and the counts
    /// of the whole queue; `None` when the session is done.
    pub async fn next_card(&self) -> FfiResult<Option<NextCard>> {
        let (deck_id, kind) = (self.deck_id, self.kind);
        self.worker
            .call(move |state| {
                let now = state.clock.now_epoch_ms();
                let queue = scheduling::build_queue(state, deck_id, kind, true, now)?;
                let counts = QueueCounts::of(&queue)?;
                let Some(queued) = queue.into_iter().next() else {
                    return Ok(None);
                };
                let record = state
                    .col
                    .get_card(queued.card_id)?
                    .ok_or_else(|| MataFfiError::not_found(format!("card {}", queued.card_id)))?;
                // As `preview`: the answer time is unknown before answering.
                let plans = scheduling::plan_answers(state, kind, &record, now, 0)?;
                let rendered = crate::collection::render_card(state, queued.card_id)?;
                Ok(Some(NextCard {
                    queued,
                    card: CardInfo::try_from(record)?,
                    rendered,
                    preview: IntervalPreview {
                        again_secs: plans[0].interval_secs,
                        hard_secs: plans[1].interval_secs,
                        good_secs: plans[2].interval_secs,
                        easy_secs: plans[3].interval_secs,
                    },
                    counts,
                }))
            })
            .await
    }

    pub async fn preview(&self, card_id: i64) -> FfiResult<IntervalPreview> {
        let kind = self.kind;
        self.worker
            .call(move |state| {
                let card = state
                    .col
                    .get_card(card_id)?
                    .ok_or_else(|| MataFfiError::not_found(format!("card {card_id}")))?;
                let now = state.clock.now_epoch_ms();
                // The answer time is unknown before answering; 0 matches how the reference
                // previews intervals before the user responds.
                let plans = scheduling::plan_answers(state, kind, &card, now, 0)?;
                Ok(IntervalPreview {
                    again_secs: plans[0].interval_secs,
                    hard_secs: plans[1].interval_secs,
                    good_secs: plans[2].interval_secs,
                    easy_secs: plans[3].interval_secs,
                })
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
        let kind = self.kind;
        self.worker
            .call(move |state| {
                let now = state.clock.now_epoch_ms();
                let (planned, revlog_id) = scheduling::answer(
                    state,
                    kind,
                    card_id,
                    rating,
                    now,
                    i64::from(answer_time_ms),
                )?;
                Ok(ReviewResult {
                    card_id,
                    rating,
                    queue: queue_of(planned.queue)?,
                    interval_secs: planned.interval_secs,
                    due: planned.due,
                    revlog_id,
                })
            })
            .await
    }

    /// Undoes the most recent answer in the collection (LIFO), restoring the card. RWKV
    /// state follows on the next scheduling call: its cache is keyed by the review history,
    /// which no longer contains the undone answer.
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
