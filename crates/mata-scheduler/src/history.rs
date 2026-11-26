//! Card review history (`revlog`) and the cached recurrent state in `mata_state.db`.
//!
//! States are a cache: they are always derivable by replaying `revlog`, so a state written
//! by another model (or missing after a sync from an official Anki client) is rebuilt rather
//! than trusted.

use mata_core::{CardRecord, Collection, MataError, MataResult, RwkvStateRecord};

use crate::Rating;
use crate::model::{self, MS_PER_DAY, RecurrentState, STATE_BLOB_HEADER_BYTES, Scratch, Token};
use crate::weights::WeightPackage;

/// `rwkv_states.scope_kind` for per-card states written by Mata.
pub const RWKV_SCOPE_CARD: i64 = 2;
/// Earlier per-card scope still read for compatibility with pre-M2 sidecar rows.
pub const RWKV_SCOPE_CARD_LEGACY: i64 = 1;

/// One answered review recovered from `revlog`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviewEvent {
    pub revlog_id: i64,
    pub grade: Rating,
    pub time_ms: i64,
}

/// A card's answered reviews in `revlog.id` (timestamp) order.
#[derive(Debug, Clone, PartialEq)]
pub struct CardHistory {
    pub card: CardRecord,
    pub events: Vec<ReviewEvent>,
}

impl CardHistory {
    pub fn load(col: &Collection, card_id: i64) -> MataResult<Self> {
        let card = col
            .get_card(card_id)?
            .ok_or_else(|| MataError::NotFound(format!("card {card_id}")))?;
        let mut stmt = col
            .anki_connection()
            .prepare("SELECT id, ease, time FROM revlog WHERE cid = ?1 ORDER BY id")?;
        let rows = stmt.query_map([card_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut events = Vec::new();
        for row in rows {
            let (revlog_id, ease, time_ms) = row?;
            // ease 0 marks manual reschedules, which are not answers.
            let Some(grade) = Rating::from_ease(ease) else {
                continue;
            };
            if time_ms < 0 {
                return Err(MataError::InvalidInput(format!(
                    "revlog {revlog_id} has negative answer time"
                )));
            }
            events.push(ReviewEvent {
                revlog_id,
                grade,
                time_ms,
            });
        }
        Ok(Self { card, events })
    }

    pub fn last_review_ms(&self) -> Option<i64> {
        self.events.last().map(|e| e.revlog_id)
    }

    /// Token for a review answered at `at_ms` after the first `prior` recorded events.
    pub fn token_at(&self, prior: usize, grade: Rating, at_ms: i64, time_ms: i64) -> Token {
        assert!(prior <= self.events.len());
        assert!(u32::try_from(prior).is_ok(), "review count exceeds u32");
        let interval_days = match prior {
            0 => 0.0,
            _ => days_between(self.events[prior - 1].revlog_id, at_ms),
        };
        let first_interval_days = match prior {
            0 => 0.0,
            1 => days_between(self.events[0].revlog_id, at_ms),
            _ => days_between(self.events[0].revlog_id, self.events[1].revlog_id),
        };
        Token::Review {
            interval_days,
            first_interval_days,
            grade,
            prior_reviews: prior as u32,
            answer_seconds: time_ms as f32 / 1000.0,
        }
    }

    fn token_for_event(&self, index: usize) -> Token {
        let e = self.events[index];
        self.token_at(index, e.grade, e.revlog_id, e.time_ms)
    }

    /// Recurrent state after all recorded reviews, reusing a valid cached prefix when present.
    pub fn state(
        &self,
        col: &Collection,
        weights: &WeightPackage,
        basis: &[f32],
    ) -> MataResult<RecurrentState> {
        let mut state = RecurrentState::zeros(weights);
        let mut replay_from = 0usize;
        if let Some(record) = cached_record(col, self.card.id)?
            && let Some((cached, covered)) = self.resume_point(weights, &record)?
        {
            state = cached;
            replay_from = covered;
        }
        let mut scratch = Scratch::new(weights);
        for index in replay_from..self.events.len() {
            model::step(
                weights,
                basis,
                &mut state.values,
                &self.token_for_event(index),
                &mut scratch,
            );
        }
        Ok(state)
    }

    /// Returns the cached state and the number of events it already covers, or `None` when the
    /// cache must be ignored (other model, or it does not correspond to any recorded review).
    fn resume_point(
        &self,
        weights: &WeightPackage,
        record: &RwkvStateRecord,
    ) -> MataResult<Option<(RecurrentState, usize)>> {
        // Shorter than the envelope header: no Mata version could have written it.
        if record.state_blob.len() < STATE_BLOB_HEADER_BYTES {
            return Err(MataError::InvalidInput(format!(
                "rwkv state for card {} is corrupt ({} bytes)",
                self.card.id,
                record.state_blob.len()
            )));
        }
        if record.model_hash != weights.model_hash() {
            return Ok(None);
        }
        let state = model::decode_state(weights, &record.state_blob)?;
        let covered = self
            .events
            .iter()
            .position(|e| e.revlog_id == record.last_revlog_id)
            .map(|index| index + 1);
        Ok(covered.map(|count| (state, count)))
    }
}

fn cached_record(col: &Collection, card_id: i64) -> MataResult<Option<RwkvStateRecord>> {
    let sidecar = col.sidecar();
    match sidecar.get_rwkv_state(RWKV_SCOPE_CARD, card_id)? {
        Some(record) => Ok(Some(record)),
        None => sidecar.get_rwkv_state(RWKV_SCOPE_CARD_LEGACY, card_id),
    }
}

pub fn days_between(from_ms: i64, to_ms: i64) -> f32 {
    assert!(to_ms >= from_ms, "revlog ids must be non-decreasing");
    ((to_ms - from_ms) as f64 / MS_PER_DAY as f64) as f32
}

/// Days since `crt` in Anki's day numbering (`cards.due` for review cards).
pub fn today_day(col: &Collection, now_epoch_ms: i64) -> MataResult<i64> {
    let crt: i64 =
        col.anki_connection()
            .query_row("SELECT crt FROM col WHERE id = 1", [], |row| row.get(0))?;
    let elapsed_secs = now_epoch_ms.div_euclid(1000) - crt;
    if elapsed_secs < 0 {
        return Err(MataError::InvalidInput(format!(
            "now_epoch_ms {now_epoch_ms} is before the collection creation time"
        )));
    }
    Ok(elapsed_secs / 86_400)
}
