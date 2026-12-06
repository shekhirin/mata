//! Per-step study queue counts: `(new, learning, review)` cards left in the collection
//! after each review, keyed by `revlog.id`, and the same queue split by home deck.
//!
//! Each row is append-only once synced (`MergePolicy::AppendOnly`). Undoing an unsynced
//! review deletes its `revlog` row, and the `AFTER DELETE` triggers remove the matching
//! unsynced (`lusn = -1`) count rows in the same transaction.

use rusqlite::{Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::error::{MataError, MataResult};
use crate::format::Component;
use crate::format::replicate::{MergePolicy, SyncedTable};

pub const COMPONENT: Component = Component {
    name: "step_counts",
    migrations: &[MIGRATION_1, MIGRATION_2],
    triggers: UNDO_TRIGGERS,
    synced: &[
        SyncedTable {
            table: "review_step_counts",
            key: &["revlog_id"],
            columns: &["revlog_id", "new_count", "learn_count", "review_count"],
            policy: MergePolicy::AppendOnly,
        },
        SyncedTable {
            table: "review_step_deck_counts",
            key: &["revlog_id"],
            columns: &["revlog_id", "decks"],
            policy: MergePolicy::AppendOnly,
        },
    ],
    adopt,
};

// 1: per-step collection queue counts, keyed by revlog.id.
const MIGRATION_1: &str = r#"
    CREATE TABLE mata.review_step_counts (
        revlog_id    INTEGER NOT NULL PRIMARY KEY,
        new_count    INTEGER NOT NULL CHECK (new_count >= 0),
        learn_count  INTEGER NOT NULL CHECK (learn_count >= 0),
        review_count INTEGER NOT NULL CHECK (review_count >= 0),
        lusn         INTEGER NOT NULL DEFAULT -1
    ) STRICT;
    CREATE INDEX mata.ix_review_step_counts_lusn ON review_step_counts (lusn);
    "#;

// 2: the same queue by home deck, one row per review so that a missing row (not
// recorded) differs from a deck with nothing queued (absent from `decks`). `decks` is a
// JSON array of `[deck_id, new, learn, review]` in ascending deck id.
const MIGRATION_2: &str = r#"
    CREATE TABLE mata.review_step_deck_counts (
        revlog_id INTEGER NOT NULL PRIMARY KEY,
        decks     TEXT    NOT NULL,
        lusn      INTEGER NOT NULL DEFAULT -1
    ) STRICT;
    CREATE INDEX mata.ix_review_step_deck_counts_lusn ON review_step_deck_counts (lusn);
    "#;

/// Local undo removes an unsynced `revlog` row; drop its unsynced step counts atomically
/// so undone answers never replicate. One trigger per table, so a simulation canary can
/// remove either.
const UNDO_TRIGGERS: &str = r#"
CREATE TEMP TRIGGER IF NOT EXISTS mata_review_step_counts_on_revlog_delete
AFTER DELETE ON main.revlog
BEGIN
    DELETE FROM review_step_counts WHERE revlog_id = OLD.id AND lusn = -1;
END;
CREATE TEMP TRIGGER IF NOT EXISTS mata_review_step_deck_counts_on_revlog_delete
AFTER DELETE ON main.revlog
BEGIN
    DELETE FROM review_step_deck_counts WHERE revlog_id = OLD.id AND lusn = -1;
END;
"#;

/// Past reviews written outside Mata have no recorded queue snapshot to backfill.
fn adopt(_conn: &Connection) -> MataResult<()> {
    Ok(())
}

/// Collection-wide queue counts observed immediately after one review step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCounts {
    pub revlog_id: i64,
    pub new_count: u32,
    pub learn_count: u32,
    pub review_count: u32,
}

/// One home deck's share of the queue after a review: its own cards, not its subdecks'.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckQueueCounts {
    pub deck_id: i64,
    pub new_count: u32,
    pub learn_count: u32,
    pub review_count: u32,
}

/// The queue after one review split by home deck; decks with nothing queued are absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeckStepCounts {
    pub revlog_id: i64,
    /// Ascending deck id, each deck once.
    pub decks: Vec<DeckQueueCounts>,
}

fn encode_decks(decks: &[DeckQueueCounts]) -> MataResult<String> {
    let rows: Vec<(i64, u32, u32, u32)> = decks
        .iter()
        .map(|d| (d.deck_id, d.new_count, d.learn_count, d.review_count))
        .collect();
    serde_json::to_string(&rows).map_err(|e| {
        MataError::InvalidInput(format!("deck step counts do not encode as JSON: {e}"))
    })
}

fn decode_decks(revlog_id: i64, json: &str) -> MataResult<Vec<DeckQueueCounts>> {
    let rows: Vec<(i64, u32, u32, u32)> = serde_json::from_str(json).map_err(|e| {
        MataError::SchemaViolation(format!(
            "review_step_deck_counts.decks for revlog {revlog_id} is not [[deck, new, learn, review], ...]: {e}"
        ))
    })?;
    let decks: Vec<DeckQueueCounts> = rows
        .into_iter()
        .map(
            |(deck_id, new_count, learn_count, review_count)| DeckQueueCounts {
                deck_id,
                new_count,
                learn_count,
                review_count,
            },
        )
        .collect();
    check_deck_order(revlog_id, &decks)?;
    Ok(decks)
}

/// Rows replicate as text, so a peer's row is checked as strictly as a local one.
fn check_deck_order(revlog_id: i64, decks: &[DeckQueueCounts]) -> MataResult<()> {
    if let Some(pair) = decks.windows(2).find(|p| p[0].deck_id >= p[1].deck_id) {
        return Err(MataError::InvalidInput(format!(
            "deck step counts for revlog {revlog_id} list deck {} before deck {}",
            pair[0].deck_id, pair[1].deck_id
        )));
    }
    Ok(())
}

fn decode_row(row: &Row<'_>) -> rusqlite::Result<(i64, i64, i64, i64)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn to_step_counts((revlog_id, new, learn, review): (i64, i64, i64, i64)) -> MataResult<StepCounts> {
    let as_u32 = |field: &str, v: i64| -> MataResult<u32> {
        u32::try_from(v).map_err(|_| {
            MataError::SchemaViolation(format!(
                "review_step_counts.{field} for revlog {revlog_id} out of u32 range: {v}"
            ))
        })
    };
    Ok(StepCounts {
        revlog_id,
        new_count: as_u32("new_count", new)?,
        learn_count: as_u32("learn_count", learn)?,
        review_count: as_u32("review_count", review)?,
    })
}

/// Records the collection queue counts after `counts.revlog_id`.
pub fn record(conn: &Connection, counts: StepCounts) -> MataResult<()> {
    conn.execute(
        "INSERT INTO mata.review_step_counts (revlog_id, new_count, learn_count, review_count, lusn)
         VALUES (?1, ?2, ?3, ?4, -1)",
        (
            counts.revlog_id,
            i64::from(counts.new_count),
            i64::from(counts.learn_count),
            i64::from(counts.review_count),
        ),
    )?;
    Ok(())
}

/// Records the collection queue counts after `counts.revlog_id` and their split by home
/// deck in one transaction, so a review never has one without the other. The decks must
/// add up to the collection: every queued card has exactly one home deck.
pub fn record_with_decks(
    conn: &Connection,
    counts: StepCounts,
    decks: &[DeckQueueCounts],
) -> MataResult<()> {
    check_deck_order(counts.revlog_id, decks)?;
    let sum = |field: fn(&DeckQueueCounts) -> u32| -> u64 {
        decks.iter().map(|d| u64::from(field(d))).sum()
    };
    let summed = (
        sum(|d| d.new_count),
        sum(|d| d.learn_count),
        sum(|d| d.review_count),
    );
    let total = (
        u64::from(counts.new_count),
        u64::from(counts.learn_count),
        u64::from(counts.review_count),
    );
    if summed != total {
        return Err(MataError::InvalidInput(format!(
            "deck step counts for revlog {} add up to {summed:?}, the collection's are {total:?}",
            counts.revlog_id
        )));
    }
    let tx = conn.unchecked_transaction()?;
    record(&tx, counts)?;
    tx.execute(
        "INSERT INTO mata.review_step_deck_counts (revlog_id, decks, lusn) VALUES (?1, ?2, -1)",
        (counts.revlog_id, encode_decks(decks)?),
    )?;
    tx.commit()?;
    Ok(())
}

/// Recorded per-deck counts for reviews with `revlog_id` in `[from_ms, to_ms)`, ascending.
pub fn decks_in_range(
    conn: &Connection,
    from_ms: i64,
    to_ms: i64,
) -> MataResult<Vec<DeckStepCounts>> {
    if to_ms < from_ms {
        return Err(MataError::InvalidInput(format!(
            "step count range [{from_ms}, {to_ms}) is inverted"
        )));
    }
    let mut stmt = conn.prepare(
        "SELECT revlog_id, decks FROM mata.review_step_deck_counts
         WHERE revlog_id >= ?1 AND revlog_id < ?2
         ORDER BY revlog_id",
    )?;
    let rows = stmt.query_map((from_ms, to_ms), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (revlog_id, json) = row?;
        out.push(DeckStepCounts {
            revlog_id,
            decks: decode_decks(revlog_id, &json)?,
        });
    }
    Ok(out)
}

/// Recorded counts for one review, if any.
pub fn for_revlog(conn: &Connection, revlog_id: i64) -> MataResult<Option<StepCounts>> {
    let row = conn
        .query_row(
            "SELECT revlog_id, new_count, learn_count, review_count
             FROM mata.review_step_counts
             WHERE revlog_id = ?1",
            [revlog_id],
            decode_row,
        )
        .optional()?;
    row.map(to_step_counts).transpose()
}

/// Recorded counts for reviews with `revlog_id` in `[from_ms, to_ms)`, ascending.
pub fn in_range(conn: &Connection, from_ms: i64, to_ms: i64) -> MataResult<Vec<StepCounts>> {
    if to_ms < from_ms {
        return Err(MataError::InvalidInput(format!(
            "step count range [{from_ms}, {to_ms}) is inverted"
        )));
    }
    let mut stmt = conn.prepare(
        "SELECT revlog_id, new_count, learn_count, review_count
         FROM mata.review_step_counts
         WHERE revlog_id >= ?1 AND revlog_id < ?2
         ORDER BY revlog_id",
    )?;
    let rows = stmt.query_map((from_ms, to_ms), decode_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(to_step_counts(row?)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Collection, DeterministicClock, DeterministicRng, NewNote, ReviewCommit, ReviewKind,
        RevlogInterval, TemplateSpec,
    };

    const START_MS: i64 = 1_700_000_000_000;

    fn fixture() -> MataResult<(Collection, DeterministicClock, i64)> {
        let clock = DeterministicClock::new(START_MS);
        let mut rng = DeterministicRng::from_seed(1);
        let mut col = Collection::open_in_memory(&clock)?;
        let basic_id = col
            .create_notetype(
                "Basic",
                &["Front".to_string(), "Back".to_string()],
                &[TemplateSpec {
                    name: "Card 1".into(),
                    qfmt: "{{Front}}".into(),
                    afmt: "{{Back}}".into(),
                }],
                &clock,
            )?
            .id;
        let fields = ["front".to_string(), "back".to_string()];
        let (_, cards) = col.add_note(
            &NewNote {
                notetype_id: basic_id,
                deck_id: 1,
                fields: &fields,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        Ok((col, clock, cards[0].id))
    }

    fn review(card_id: i64, now_ms: i64) -> ReviewCommit {
        ReviewCommit {
            card_id,
            now_epoch_ms: now_ms,
            ease: 3,
            kind: ReviewKind::Learning,
            time_ms: 1_200,
            revlog_ivl: RevlogInterval::Days(1),
            revlog_last_ivl: RevlogInterval::Days(0),
            next_card_type: 2,
            next_queue: 2,
            next_due: 1,
            next_ivl: 1,
            next_factor: 2500,
            next_reps: 1,
            next_lapses: 0,
            next_left: 0,
        }
    }

    #[test]
    fn record_query_and_undo_delete_trigger() -> MataResult<()> {
        let (mut col, _clock, card_id) = fixture()?;
        let rev = col.commit_review(review(card_id, START_MS + 1_000), None)?;
        let counts = StepCounts {
            revlog_id: rev.id,
            new_count: 10,
            learn_count: 2,
            review_count: 45,
        };
        col.record_step_counts(counts)?;
        assert_eq!(col.step_count_for(rev.id)?, Some(counts));
        assert_eq!(
            col.step_counts_in_range(START_MS, START_MS + 2_000)?,
            vec![counts]
        );
        assert!(
            col.step_counts_in_range(START_MS + 2_000, START_MS + 1_000)
                .is_err()
        );

        // Undoing the unsynced review deletes its step counts atomically via trigger.
        col.undo_last_review()?;
        assert_eq!(col.step_count_for(rev.id)?, None);
        assert!(
            col.step_counts_in_range(START_MS, START_MS + 2_000)?
                .is_empty()
        );
        Ok(())
    }

    fn deck(deck_id: i64, new_count: u32, learn_count: u32, review_count: u32) -> DeckQueueCounts {
        DeckQueueCounts {
            deck_id,
            new_count,
            learn_count,
            review_count,
        }
    }

    #[test]
    fn deck_counts_add_up_record_together_and_undo_together() -> MataResult<()> {
        let (mut col, _clock, card_id) = fixture()?;
        let rev = col.commit_review(review(card_id, START_MS + 1_000), None)?;
        let counts = StepCounts {
            revlog_id: rev.id,
            new_count: 3,
            learn_count: 1,
            review_count: 7,
        };
        let decks = [deck(1, 1, 1, 2), deck(5, 2, 0, 5)];

        // Decks that don't add up to the collection, or out of order, write nothing.
        assert!(
            col.record_step_counts_with_decks(counts, &[deck(1, 1, 1, 2)])
                .is_err()
        );
        assert!(
            col.record_step_counts_with_decks(counts, &[decks[1], decks[0]])
                .is_err()
        );
        assert_eq!(col.step_count_for(rev.id)?, None);
        assert!(
            col.deck_step_counts_in_range(START_MS, START_MS + 2_000)?
                .is_empty()
        );

        col.record_step_counts_with_decks(counts, &decks)?;
        assert_eq!(col.step_count_for(rev.id)?, Some(counts));
        assert_eq!(
            col.deck_step_counts_in_range(START_MS, START_MS + 2_000)?,
            vec![DeckStepCounts {
                revlog_id: rev.id,
                decks: decks.to_vec(),
            }]
        );

        col.undo_last_review()?;
        assert_eq!(col.step_count_for(rev.id)?, None);
        assert!(
            col.deck_step_counts_in_range(START_MS, START_MS + 2_000)?
                .is_empty()
        );
        Ok(())
    }
}
