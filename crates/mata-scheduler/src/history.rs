//! The canonical review history the model replays, selected from Anki's `revlog` with the
//! reference's rules: answers only (ease 1..=4, types 0..=5, no cram-without-reschedule),
//! cards that are no longer new, reviews after the card's latest Forget marker, and each
//! card's history restarting at its latest learning start.

use std::collections::BTreeMap;

use mata_core::schema_proto::{deck_kind, decode_deck_kind};
use mata_core::{Collection, MataError, MataResult};
use sha2::{Digest, Sha256};

use crate::features::{CARD_TYPE_LEARNING_START, ReviewInput, SECONDS_PER_DAY};

/// Anki's day boundaries for one moment: how many days the collection has existed and when
/// the next day starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedTiming {
    pub days_elapsed: i64,
    pub next_day_at_secs: i64,
}

impl SchedTiming {
    /// Day numbering for `now_ms` with days starting at `rollover_hour` local time
    /// (`utc_offset_secs` east of UTC), counted from the day containing `crt_secs`.
    pub fn new(
        now_ms: i64,
        crt_secs: i64,
        rollover_hour: u8,
        utc_offset_secs: i32,
    ) -> MataResult<Self> {
        if rollover_hour > 23 {
            return Err(MataError::InvalidInput(format!(
                "rollover_hour {rollover_hour} must be within 0..=23"
            )));
        }
        if !(-14 * 3600..=14 * 3600).contains(&utc_offset_secs) {
            return Err(MataError::InvalidInput(format!(
                "utc_offset_secs {utc_offset_secs} must be within ±14h"
            )));
        }
        let shift = i64::from(utc_offset_secs) - i64::from(rollover_hour) * 3600;
        let day = |secs: i64| (secs + shift).div_euclid(SECONDS_PER_DAY);
        let today = day(now_ms.div_euclid(1000));
        Ok(Self {
            days_elapsed: (today - day(crt_secs)).max(0),
            next_day_at_secs: (today + 1) * SECONDS_PER_DAY - shift,
        })
    }

    /// Reads `col.crt` and builds the timing for `now_ms`.
    pub fn for_collection(
        col: &Collection,
        now_ms: i64,
        rollover_hour: u8,
        utc_offset_secs: i32,
    ) -> MataResult<Self> {
        let crt: i64 =
            col.anki_connection()
                .query_row("SELECT crt FROM col WHERE id = 1", [], |row| row.get(0))?;
        Self::new(now_ms, crt, rollover_hour, utc_offset_secs)
    }

    /// Seconds from `now_ms` until the next day boundary, as upstream's
    /// `secs_until_rollover` (0 once past it).
    pub fn secs_until_rollover(&self, now_ms: i64) -> u32 {
        u32::try_from((self.next_day_at_secs - now_ms.div_euclid(1000)).max(0)).unwrap_or(u32::MAX)
    }

    /// Day number of a moment at or before now (a review id is its timestamp in ms).
    pub fn day_offset(&self, at_ms: i64) -> i64 {
        let secs = at_ms.div_euclid(1000);
        let days_before_today = (self.next_day_at_secs - 1 - secs).max(0) / SECONDS_PER_DAY;
        (self.days_elapsed - days_before_today).max(0)
    }
}

/// One answer of the canonical history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
    pub review_id: i64,
    pub card_id: i64,
    pub note_id: i64,
    /// Home deck (`odid` for cards in a filtered deck).
    pub deck_id: i64,
    /// Deck options preset of the home deck.
    pub preset_id: i64,
    pub ease: u8,
    pub duration_ms: i64,
    pub review_kind: i64,
    pub is_learning_start: bool,
}

const HISTORY_SQL: &str = "
WITH latest_resets AS (
  SELECT cid, MAX(id) AS reset_id FROM revlog
  WHERE type = 4 AND ease = 0 AND factor = 0 GROUP BY cid
)
SELECT r.id, r.cid, c.nid,
       CASE WHEN c.odid != 0 THEN c.odid ELSE c.did END,
       r.ease, r.time, r.type
FROM revlog r
JOIN cards c ON c.id = r.cid
LEFT JOIN latest_resets z ON z.cid = r.cid
WHERE r.ease BETWEEN 1 AND 4
  AND r.type IN (0, 1, 2, 3, 4, 5)
  AND NOT (r.type = 3 AND r.factor = 0)
  AND c.type != 0
  AND r.id > COALESCE(z.reset_id, 0)
ORDER BY r.id";

/// [`HISTORY_SQL`] restricted to one card: the same rows the full history holds for it,
/// read through upstream's `ix_revlog_cid` instead of scanning every review.
const CARD_HISTORY_SQL: &str = "
WITH latest_resets AS (
  SELECT cid, MAX(id) AS reset_id FROM revlog
  WHERE cid = ?1 AND type = 4 AND ease = 0 AND factor = 0 GROUP BY cid
)
SELECT r.id, r.cid, c.nid,
       CASE WHEN c.odid != 0 THEN c.odid ELSE c.did END,
       r.ease, r.time, r.type
FROM revlog r
JOIN cards c ON c.id = r.cid
LEFT JOIN latest_resets z ON z.cid = r.cid
WHERE r.cid = ?1
  AND r.ease BETWEEN 1 AND 4
  AND r.type IN (0, 1, 2, 3, 4, 5)
  AND NOT (r.type = 3 AND r.factor = 0)
  AND c.type != 0
  AND r.id > COALESCE(z.reset_id, 0)
ORDER BY r.id";

/// Preset (deck options id) of every normal deck; filtered decks have none.
fn deck_presets(col: &Collection) -> MataResult<BTreeMap<i64, i64>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT id, kind FROM decks")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut presets = BTreeMap::new();
    for row in rows {
        let (deck_id, kind) = row?;
        if let Some(deck_kind::Kind::Normal(normal)) = decode_deck_kind(&kind)?.kind {
            presets.insert(deck_id, normal.config_id);
        }
    }
    Ok(presets)
}

/// Reads one [`HISTORY_SQL`]-shaped row (a macro so `rusqlite`'s row type is inferred).
macro_rules! raw_history_row {
    () => {
        |row| -> Result<RawHistoryRow, _> {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        }
    };
}

/// The canonical history of the whole collection, in review order.
pub fn canonical_history(col: &Collection) -> MataResult<Vec<HistoryRow>> {
    let presets = deck_presets(col)?;
    let mut stmt = col.anki_connection().prepare(HISTORY_SQL)?;
    let raw = stmt.query_map([], raw_history_row!())?;
    history_rows(&presets, raw)
}

/// The canonical history of one card, in review order: exactly the rows of
/// [`canonical_history`] whose `card_id` is `card_id` (every filter there is per card).
pub fn card_history(col: &Collection, card_id: i64) -> MataResult<Vec<HistoryRow>> {
    let presets = deck_presets(col)?;
    let mut stmt = col.anki_connection().prepare(CARD_HISTORY_SQL)?;
    let raw = stmt.query_map([card_id], raw_history_row!())?;
    history_rows(&presets, raw)
}

type RawHistoryRow = (i64, i64, i64, i64, i64, i64, i64);

fn history_rows<E>(
    presets: &BTreeMap<i64, i64>,
    raw: impl Iterator<Item = Result<RawHistoryRow, E>>,
) -> MataResult<Vec<HistoryRow>>
where
    MataError: From<E>,
{
    let mut rows = Vec::new();
    for row in raw {
        let (review_id, card_id, note_id, deck_id, ease, duration_ms, review_kind) = row?;
        let preset_id = *presets.get(&deck_id).ok_or_else(|| {
            MataError::InvalidInput(format!(
                "card {card_id} home deck {deck_id} has no deck options preset"
            ))
        })?;
        rows.push(HistoryRow {
            review_id,
            card_id,
            note_id,
            deck_id,
            preset_id,
            ease: u8::try_from(ease).unwrap_or_else(|_| unreachable!("SQL filters ease 1..=4")),
            duration_ms,
            review_kind,
            is_learning_start: false,
        });
    }
    retain_from_latest_learning_start(&mut rows);
    Ok(rows)
}

/// A card's history restarts at its latest learning start: a learn-type answer that follows
/// a non-learn answer (or opens the history). Earlier answers belong to a forgotten past.
fn retain_from_latest_learning_start(rows: &mut Vec<HistoryRow>) {
    struct Start {
        previous_kind: i64,
        latest_learning_start: Option<i64>,
        first_review_id: i64,
    }
    let mut starts: BTreeMap<i64, Start> = BTreeMap::new();
    for row in rows.iter() {
        let may_start = row.review_kind == 0;
        starts
            .entry(row.card_id)
            .and_modify(|start| {
                if may_start && start.previous_kind != 0 {
                    start.latest_learning_start = Some(row.review_id);
                }
                start.previous_kind = row.review_kind;
            })
            .or_insert(Start {
                previous_kind: row.review_kind,
                latest_learning_start: may_start.then_some(row.review_id),
                first_review_id: row.review_id,
            });
    }
    rows.retain_mut(|row| {
        let start = &starts[&row.card_id];
        row.is_learning_start = Some(row.review_id) == start.latest_learning_start;
        row.review_id >= start.latest_learning_start.unwrap_or(start.first_review_id)
    });
}

/// Converts canonical rows to model inputs. Elapsed time is measured from the card's
/// previous canonical answer; a card's first answer has none.
pub fn review_inputs(rows: &[HistoryRow], timing: &SchedTiming) -> Vec<ReviewInput> {
    let mut previous: BTreeMap<i64, i64> = BTreeMap::new();
    rows.iter()
        .map(|row| {
            let day_offset = timing.day_offset(row.review_id);
            let elapsed = previous.insert(row.card_id, row.review_id).map(|prev| {
                (
                    (day_offset - timing.day_offset(prev)).max(0),
                    ((row.review_id - prev) / 1000).max(0),
                )
            });
            ReviewInput {
                card_id: row.card_id,
                note_id: row.note_id,
                deck_id: row.deck_id,
                preset_id: row.preset_id,
                is_query: false,
                ease: Some(row.ease),
                duration_millis: Some(row.duration_ms),
                card_type: Some(if row.is_learning_start {
                    CARD_TYPE_LEARNING_START
                } else {
                    row.review_kind + 1
                }),
                day_offset,
                elapsed_days: Some(elapsed.map_or(-1, |e| e.0)),
                elapsed_seconds: Some(elapsed.map_or(-1, |e| e.1)),
            }
        })
        .collect()
}

const HISTORY_HASH_DOMAIN: &[u8] = b"mata-rwkv-history-v1";

pub(crate) fn empty_history_hash() -> [u8; 32] {
    Sha256::digest(HISTORY_HASH_DOMAIN).into()
}

/// Chains one replayed input onto a history fingerprint. Everything the model reads is
/// hashed, so a change to any past input (undo, sync, timezone) invalidates the cache.
pub(crate) fn history_hash_after(
    previous: [u8; 32],
    review_id: i64,
    input: &ReviewInput,
) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(HISTORY_HASH_DOMAIN);
    digest.update(previous);
    for value in [
        review_id,
        input.card_id,
        input.note_id,
        input.deck_id,
        input.preset_id,
        i64::from(input.ease.unwrap_or(0)),
        input.duration_millis.unwrap_or(-1),
        input.card_type.unwrap_or(-1),
        input.day_offset,
        input.elapsed_days.unwrap_or(-2),
        input.elapsed_seconds.unwrap_or(-2),
    ] {
        digest.update(value.to_le_bytes());
    }
    digest.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_offsets_follow_rollover() {
        // Collection created at 2023-11-14 00:00 UTC; rollover at 04:00 UTC.
        let crt = 1_699_920_000;
        let now_ms = (crt + 10 * SECONDS_PER_DAY + 5 * 3600) * 1000;
        let timing = SchedTiming::new(now_ms, crt, 4, 0).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(timing.days_elapsed, 11);
        assert_eq!(timing.day_offset(now_ms), 11);
        // 03:59 today belongs to the previous Anki day.
        assert_eq!(timing.day_offset(now_ms - 66 * 60 * 1000), 10);
        assert_eq!(timing.day_offset(now_ms - 3 * SECONDS_PER_DAY * 1000), 8);
    }

    #[test]
    fn history_restarts_at_latest_learning_start() {
        let row = |id: i64, kind: i64| HistoryRow {
            review_id: id,
            card_id: 1,
            note_id: 2,
            deck_id: 3,
            preset_id: 1,
            ease: 3,
            duration_ms: 1000,
            review_kind: kind,
            is_learning_start: false,
        };
        let mut rows = vec![row(1, 0), row(2, 0), row(3, 1), row(4, 0), row(5, 1)];
        retain_from_latest_learning_start(&mut rows);
        let ids: Vec<i64> = rows.iter().map(|r| r.review_id).collect();
        assert_eq!(ids, vec![4, 5]);
        assert!(rows[0].is_learning_start && !rows[1].is_learning_start);
    }
}
