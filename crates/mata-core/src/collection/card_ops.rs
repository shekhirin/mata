//! Note and card management operations matching upstream Anki's Schema v18 writes:
//! atomic note update, change deck, forget/reset to new, reposition new cards, and
//! find-and-replace.

use std::collections::{BTreeMap, BTreeSet};

use regex::{NoExpand, RegexBuilder};
use rusqlite::OptionalExtension;

use super::decks::get_deck_row;
use super::{
    ANKI_FIELD_SEPARATOR, Collection, NoteRecord, derive_note_keys, format_anki_tags,
    parse_anki_tags,
};
use crate::cardgen::{CardGenRequest, generate_cards};
use crate::error::{MataError, MataResult};
use crate::platform::{Clock, Rng};
use crate::search::SEARCH_REGEX_SIZE_LIMIT;

const QUEUE_SUSPENDED: i64 = -1;
const QUEUE_NEW: i64 = 0;
const QUEUE_LEARNING: i64 = 1;
const QUEUE_REVIEW: i64 = 2;
const QUEUE_DAY_LEARNING: i64 = 3;
const QUEUE_PREVIEW: i64 = 4;
const DUE_EPOCH_SECS_MIN: i64 = 1_000_000_000;

/// Summary returned by [`Collection::find_and_replace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FindReplaceReport {
    pub updated_notes: usize,
    pub replacements: usize,
}

fn restored_queue(card_type: i64, due: i64) -> MataResult<i64> {
    Ok(match card_type {
        0 => QUEUE_NEW,
        1 | 3 if due > DUE_EPOCH_SECS_MIN => QUEUE_LEARNING,
        1 | 3 => QUEUE_DAY_LEARNING,
        2 => QUEUE_REVIEW,
        other => {
            return Err(MataError::InvalidInput(format!(
                "card type {other} has no queue to return to (expected 0..=3)"
            )));
        }
    })
}

fn next_new_position(conn: &rusqlite::Connection) -> MataResult<i64> {
    let max_pos: Option<i64> = conn.query_row(
        "SELECT MAX(due) FROM cards WHERE type = 0 AND odid = 0",
        [],
        |r| r.get(0),
    )?;
    Ok(max_pos.unwrap_or(0).saturating_add(1).max(1))
}

/// Reads Anki's optional `"pos"` key from `cards.data` JSON (stored by upstream when a
/// new card is first studied so Forget can restore its original position).
fn original_pos_from_data(data: &str) -> Option<i64> {
    if data.is_empty() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(data).ok()?;
    val.get("pos").and_then(|v| v.as_i64()).filter(|&p| p >= 0)
}

impl Collection {
    /// Atomically updates a note's fields and tags in one transaction so `mata.note_history`
    /// records a single revision. No-op when both fields and canonicalized tags are unchanged.
    pub fn update_note(
        &mut self,
        note_id: i64,
        fields: &[String],
        tags: &[String],
        clock: &dyn Clock,
    ) -> MataResult<NoteRecord> {
        let existing = self
            .get_note(note_id)?
            .ok_or_else(|| MataError::NotFound(format!("note {note_id}")))?;
        let expected_field_count: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM fields WHERE ntid = ?1",
            [existing.notetype_id],
            |row| row.get(0),
        )?;
        if fields.len() != expected_field_count as usize {
            return Err(MataError::InvalidInput(format!(
                "expected {expected_field_count} fields for notetype {}, got {}",
                existing.notetype_id,
                fields.len()
            )));
        }
        for field in fields {
            if field.contains(ANKI_FIELD_SEPARATOR) {
                return Err(MataError::InvalidInput(
                    "field value cannot contain ASCII unit separator (0x1f)".to_string(),
                ));
            }
        }

        let mod_secs = clock.now_epoch_secs();
        let mod_ms = clock.now_epoch_ms();
        let tx = self.anki_conn.unchecked_transaction()?;
        let canonical_tags = crate::tags::canonify_tags(&tx, tags, -1)?;

        let fields_changed = existing.fields != fields;
        let tags_changed = existing.tags != canonical_tags;
        if !fields_changed && !tags_changed {
            tx.commit()?;
            return Ok(existing);
        }

        let joined_fields = fields.join(&ANKI_FIELD_SEPARATOR.to_string());
        let keys = derive_note_keys(&tx, existing.notetype_id, fields)?;
        let formatted_tags = format_anki_tags(&canonical_tags);

        tx.execute(
            "UPDATE notes SET flds = ?1, sfld = ?2, csum = ?3, tags = ?4, mod = ?5, usn = -1
             WHERE id = ?6",
            (
                &joined_fields,
                &keys.sort_field,
                keys.checksum,
                &formatted_tags,
                mod_secs,
                note_id,
            ),
        )?;
        if fields_changed || tags_changed {
            generate_cards(
                &tx,
                &mut self.id_gen,
                clock,
                &CardGenRequest {
                    note_id,
                    notetype_id: existing.notetype_id,
                    fields,
                    has_tags: !canonical_tags.is_empty(),
                    target_deck_id: None,
                    mod_secs,
                },
            )?;
        }
        tx.execute("UPDATE col SET mod = ?1 WHERE id = 1", [mod_ms])?;
        tx.commit()?;

        Ok(NoteRecord {
            id: existing.id,
            guid: existing.guid,
            notetype_id: existing.notetype_id,
            mod_secs,
            usn: -1,
            tags: canonical_tags,
            fields: fields.to_vec(),
            sort_field: keys.sort_field,
            checksum: keys.checksum,
        })
    }

    /// Moves cards to `target_deck_id` (upstream `set_deck`). Refuses filtered decks as
    /// targets; cards currently lent to a filtered deck are returned to their normal due/queue
    /// in the new deck. Returns how many cards changed.
    pub fn change_deck(
        &mut self,
        card_ids: &[i64],
        target_deck_id: i64,
        clock: &dyn Clock,
    ) -> MataResult<usize> {
        let tx = self.anki_conn.unchecked_transaction()?;
        let target = get_deck_row(&tx, target_deck_id)?
            .ok_or_else(|| MataError::NotFound(format!("deck {target_deck_id}")))?;
        if target.filtered {
            return Err(MataError::InvalidInput(
                "cannot move cards directly into a filtered deck".to_string(),
            ));
        }

        let mod_secs = clock.now_epoch_secs();
        let mod_ms = clock.now_epoch_ms();
        let mut stmt =
            tx.prepare("SELECT id, did, type, queue, due, odue, odid FROM cards WHERE id = ?1")?;
        let mut changed = 0usize;

        for card_id in card_ids.iter().copied().collect::<BTreeSet<i64>>() {
            let row = stmt
                .query_row([card_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                    ))
                })
                .optional()?;
            let Some((id, did, card_type, queue, due, odue, odid)) = row else {
                continue;
            };
            if did == target_deck_id && odid == 0 {
                continue;
            }
            let (next_due, next_queue) = if odid > 0 {
                let q = if queue == QUEUE_PREVIEW {
                    restored_queue(card_type, odue)?
                } else {
                    queue
                };
                (odue, q)
            } else {
                (due, queue)
            };
            tx.execute(
                "UPDATE cards SET did = ?2, due = ?3, queue = ?4, odue = 0, odid = 0, mod = ?5, usn = -1
                 WHERE id = ?1",
                (id, target_deck_id, next_due, next_queue, mod_secs),
            )?;
            changed += 1;
        }
        drop(stmt);

        if changed > 0 {
            tx.execute("UPDATE col SET mod = ?1 WHERE id = 1", [mod_ms])?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Resets cards back to New (upstream `forget_cards`), preserving suspended state and
    /// leaving `revlog` intact. Returns how many cards were reset.
    pub fn forget_cards(
        &mut self,
        card_ids: &[i64],
        restore_original_position: bool,
        clock: &dyn Clock,
    ) -> MataResult<usize> {
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut next_pos = next_new_position(&tx)?;
        let mod_secs = clock.now_epoch_secs();
        let mod_ms = clock.now_epoch_ms();

        let mut stmt = tx.prepare(
            "SELECT id, did, type, queue, due, ivl, factor, reps, lapses, left, odid, data
             FROM cards WHERE id = ?1",
        )?;
        let mut changed_ids = Vec::new();

        for card_id in card_ids.iter().copied().collect::<BTreeSet<i64>>() {
            let row = stmt
                .query_row([card_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, i64>(9)?,
                        r.get::<_, i64>(10)?,
                        r.get::<_, String>(11)?,
                    ))
                })
                .optional()?;
            let Some((
                id,
                did,
                card_type,
                queue,
                _due,
                ivl,
                factor,
                reps,
                lapses,
                left,
                odid,
                data,
            )) = row
            else {
                continue;
            };
            let home_did = if odid > 0 { odid } else { did };
            let next_queue = if queue == QUEUE_SUSPENDED {
                QUEUE_SUSPENDED
            } else {
                QUEUE_NEW
            };
            let already_fresh_new = card_type == 0
                && queue == next_queue
                && ivl == 0
                && factor == 0
                && reps == 0
                && lapses == 0
                && left == 0
                && odid == 0
                && data.is_empty();
            if already_fresh_new {
                continue;
            }
            let new_due = if restore_original_position {
                if let Some(orig) = original_pos_from_data(&data) {
                    orig
                } else {
                    let pos = next_pos;
                    next_pos = next_pos.saturating_add(1);
                    pos
                }
            } else {
                let pos = next_pos;
                next_pos = next_pos.saturating_add(1);
                pos
            };

            tx.execute(
                "UPDATE cards
                 SET did = ?2, type = 0, queue = ?3, due = ?4, ivl = 0, factor = 0,
                     reps = 0, lapses = 0, left = 0, odue = 0, odid = 0, data = '',
                     mod = ?5, usn = -1
                 WHERE id = ?1",
                (id, home_did, next_queue, new_due, mod_secs),
            )?;
            changed_ids.push(id);
        }
        drop(stmt);

        if !changed_ids.is_empty() {
            tx.execute("UPDATE col SET mod = ?1 WHERE id = 1", [mod_ms])?;
        }
        tx.commit()?;

        if !changed_ids.is_empty() {
            self.sidecar
                .delete_undo_checkpoints_for_cards(&changed_ids)?;
        }
        Ok(changed_ids.len())
    }

    /// Repositions new cards (`type == 0` and not in a filtered deck), matching upstream
    /// `reposition_new_cards`. Preserves caller order unless `randomize` is true (using
    /// injected `rng`). Returns how many cards had their `due` updated.
    #[allow(clippy::too_many_arguments)]
    pub fn reposition_new_cards(
        &mut self,
        card_ids: &[i64],
        start: i64,
        step: i64,
        randomize: bool,
        shift: bool,
        rng: &mut dyn Rng,
        clock: &dyn Clock,
    ) -> MataResult<usize> {
        if start < 0 {
            return Err(MataError::InvalidInput(
                "reposition start must be non-negative".to_string(),
            ));
        }
        if step < 1 {
            return Err(MataError::InvalidInput(
                "reposition step must be at least 1".to_string(),
            ));
        }

        let tx = self.anki_conn.unchecked_transaction()?;
        let mut seen = BTreeSet::new();
        let mut targets: Vec<(i64, i64)> = Vec::new();
        {
            let mut stmt =
                tx.prepare("SELECT due FROM cards WHERE id = ?1 AND type = 0 AND odid = 0")?;
            for &cid in card_ids {
                if !seen.insert(cid) {
                    continue;
                }
                if let Some(due) = stmt.query_row([cid], |r| r.get::<_, i64>(0)).optional()? {
                    targets.push((cid, due));
                }
            }
        }
        if targets.is_empty() {
            tx.commit()?;
            return Ok(0);
        }

        if randomize && targets.len() > 1 {
            // Deterministic Fisher-Yates shuffle.
            for i in (1..targets.len()).rev() {
                let j = (rng.next_u64() as usize) % (i + 1);
                targets.swap(i, j);
            }
        }

        let mod_secs = clock.now_epoch_secs();
        let mod_ms = clock.now_epoch_ms();
        let mut changed = 0usize;

        if shift {
            let delta = step.saturating_mul(targets.len() as i64);
            let target_set: BTreeSet<i64> = targets.iter().map(|(id, _)| *id).collect();
            let others: Vec<(i64, i64)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, due FROM cards
                     WHERE type = 0 AND odid = 0 AND due >= ?1
                     ORDER BY id ASC",
                )?;
                let rows =
                    stmt.query_map([start], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
                rows.collect::<Result<Vec<_>, _>>()?
            };
            for (oid, odue) in others {
                if target_set.contains(&oid) {
                    continue;
                }
                let shifted_due = odue.saturating_add(delta);
                tx.execute(
                    "UPDATE cards SET due = ?2, mod = ?3, usn = -1 WHERE id = ?1",
                    (oid, shifted_due, mod_secs),
                )?;
                changed += 1;
            }
        }

        for (idx, (cid, current_due)) in targets.into_iter().enumerate() {
            let next_due = start.saturating_add((idx as i64).saturating_mul(step));
            if next_due == current_due {
                continue;
            }
            tx.execute(
                "UPDATE cards SET due = ?2, mod = ?3, usn = -1 WHERE id = ?1",
                (cid, next_due, mod_secs),
            )?;
            changed += 1;
        }

        if changed > 0 {
            tx.execute("UPDATE col SET mod = ?1 WHERE id = 1", [mod_ms])?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Runs literal or regex find-and-replace across `note_ids`, optionally scoped to a
    /// single field name. Updates notes atomically in one transaction and regenerates any
    /// newly non-empty cards.
    #[allow(clippy::too_many_arguments)]
    pub fn find_and_replace(
        &mut self,
        note_ids: &[i64],
        field_name: Option<&str>,
        pattern: &str,
        replacement: &str,
        use_regex: bool,
        ignore_case: bool,
        clock: &dyn Clock,
    ) -> MataResult<FindReplaceReport> {
        if pattern.is_empty() {
            return Err(MataError::InvalidInput(
                "find pattern cannot be empty".to_string(),
            ));
        }
        let regex_src = if use_regex {
            pattern.to_string()
        } else {
            regex::escape(pattern)
        };
        let re = RegexBuilder::new(&regex_src)
            .case_insensitive(ignore_case)
            .size_limit(SEARCH_REGEX_SIZE_LIMIT)
            .build()
            .map_err(|e| MataError::InvalidInput(format!("invalid search pattern: {e}")))?;

        let mod_secs = clock.now_epoch_secs();
        let mod_ms = clock.now_epoch_ms();
        let tx = self.anki_conn.unchecked_transaction()?;

        // Cache field names per notetype when scoped to a single field.
        let mut field_ord_cache: BTreeMap<i64, Option<usize>> = BTreeMap::new();
        let mut report = FindReplaceReport::default();

        for note_id in note_ids.iter().copied().collect::<BTreeSet<i64>>() {
            let row: Option<(i64, String, String)> = tx
                .query_row(
                    "SELECT mid, flds, tags FROM notes WHERE id = ?1",
                    [note_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((notetype_id, raw_flds, raw_tags)) = row else {
                continue;
            };
            let target_ord: Option<usize> = if let Some(target_name) = field_name {
                if let Some(&cached) = field_ord_cache.get(&notetype_id) {
                    cached
                } else {
                    let ord: Option<i64> = tx
                        .query_row(
                            "SELECT ord FROM fields WHERE ntid = ?1 AND name = ?2",
                            (notetype_id, target_name),
                            |r| r.get(0),
                        )
                        .optional()?;
                    let resolved = ord.and_then(|o| usize::try_from(o).ok());
                    field_ord_cache.insert(notetype_id, resolved);
                    resolved
                }
            } else {
                None
            };
            if field_name.is_some() && target_ord.is_none() {
                continue;
            }

            let mut fields: Vec<String> = raw_flds
                .split(ANKI_FIELD_SEPARATOR)
                .map(str::to_string)
                .collect();
            let mut note_replacements = 0usize;

            for (idx, field) in fields.iter_mut().enumerate() {
                if let Some(only) = target_ord
                    && idx != only
                {
                    continue;
                }
                let matches = re.find_iter(field).count();
                if matches == 0 {
                    continue;
                }
                let replaced = if use_regex {
                    re.replace_all(field, replacement).into_owned()
                } else {
                    re.replace_all(field, NoExpand(replacement)).into_owned()
                };
                if replaced.contains(ANKI_FIELD_SEPARATOR) {
                    return Err(MataError::InvalidInput(
                        "replacement cannot introduce ASCII unit separator (0x1f)".to_string(),
                    ));
                }
                if replaced != *field {
                    *field = replaced;
                    note_replacements += matches;
                }
            }

            if note_replacements == 0 {
                continue;
            }

            let joined_fields = fields.join(&ANKI_FIELD_SEPARATOR.to_string());
            let keys = derive_note_keys(&tx, notetype_id, &fields)?;
            tx.execute(
                "UPDATE notes SET flds = ?1, sfld = ?2, csum = ?3, mod = ?4, usn = -1
                 WHERE id = ?5",
                (
                    &joined_fields,
                    &keys.sort_field,
                    keys.checksum,
                    mod_secs,
                    note_id,
                ),
            )?;
            let has_tags = !parse_anki_tags(&raw_tags).is_empty();
            generate_cards(
                &tx,
                &mut self.id_gen,
                clock,
                &CardGenRequest {
                    note_id,
                    notetype_id,
                    fields: &fields,
                    has_tags,
                    target_deck_id: None,
                    mod_secs,
                },
            )?;
            report.updated_notes += 1;
            report.replacements += note_replacements;
        }

        if report.updated_notes > 0 {
            tx.execute("UPDATE col SET mod = ?1 WHERE id = 1", [mod_ms])?;
        }
        tx.commit()?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{NewNote, ReviewCommit};
    use crate::platform::{DeterministicClock, DeterministicRng};
    use crate::revlog::{ReviewKind, RevlogInterval};

    fn add_basic(
        col: &mut Collection,
        deck_id: i64,
        front: &str,
        back: &str,
        tags: &[&str],
        clock: &DeterministicClock,
        rng: &mut DeterministicRng,
    ) -> MataResult<(i64, i64)> {
        let nt_id = match col.list_notetypes()?.first() {
            Some(nt) => nt.id,
            None => {
                col.create_notetype(
                    "Basic",
                    &["Front".to_string(), "Back".to_string()],
                    &[crate::TemplateSpec {
                        name: "Card 1".to_string(),
                        qfmt: "{{Front}}".to_string(),
                        afmt: "{{Back}}".to_string(),
                    }],
                    clock,
                )?
                .id
            }
        };
        let fields = vec![front.to_string(), back.to_string()];
        let tags: Vec<String> = tags.iter().map(|s| (*s).to_string()).collect();
        let (note, cards) = col.add_note(
            &NewNote {
                notetype_id: nt_id,
                deck_id,
                fields: &fields,
                tags: &tags,
                allow_duplicate: true,
            },
            clock,
            rng,
        )?;
        Ok((note.id, cards[0].id))
    }

    #[test]
    fn update_note_is_atomic_single_history_revision() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(1);
        let mut col = Collection::open_in_memory(&clock)?;
        let (note_id, _) = add_basic(&mut col, 1, "front", "back", &["a"], &clock, &mut rng)?;

        let updated = col.update_note(
            note_id,
            &["front2".into(), "back2".into()],
            &["b".into(), "a".into()],
            &clock,
        )?;
        assert_eq!(updated.fields, vec!["front2", "back2"]);
        assert_eq!(updated.tags, vec!["a", "b"]);
        assert_eq!(col.note_history(note_id)?.len(), 1);

        // No-op update does not append another revision.
        col.update_note(
            note_id,
            &["front2".into(), "back2".into()],
            &["a".into(), "b".into()],
            &clock,
        )?;
        assert_eq!(col.note_history(note_id)?.len(), 1);
        Ok(())
    }

    #[test]
    fn change_deck_and_forget_and_reposition() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(42);
        let mut col = Collection::open_in_memory(&clock)?;
        let deck2 = col.create_deck("Target", &clock)?.id;

        let (_, cid1) = add_basic(&mut col, 1, "one", "1", &[], &clock, &mut rng)?;
        let (_, cid2) = add_basic(&mut col, 1, "two", "2", &[], &clock, &mut rng)?;

        assert_eq!(col.change_deck(&[cid1], deck2, &clock)?, 1);
        assert_eq!(
            col.get_card(cid1)?
                .ok_or_else(|| MataError::NotFound("card".into()))?
                .deck_id,
            deck2
        );
        // No-op when already in deck2.
        assert_eq!(col.change_deck(&[cid1], deck2, &clock)?, 0);

        // Review cid1, suspend it, then forget it: should stay suspended, reset to type 0.
        col.commit_review(
            ReviewCommit {
                card_id: cid1,
                now_epoch_ms: clock.now_epoch_ms() + 1000,
                ease: 3,
                kind: ReviewKind::Learning,
                time_ms: 1000,
                revlog_ivl: RevlogInterval::Days(5),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                next_card_type: 2,
                next_queue: 2,
                next_due: 10,
                next_ivl: 5,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )?;
        col.suspend_cards(&[cid1], &clock)?;
        assert_eq!(col.forget_cards(&[cid1], false, &clock)?, 1);
        let reset = col
            .get_card(cid1)?
            .ok_or_else(|| MataError::NotFound("card".into()))?;
        assert_eq!(reset.card_type, 0);
        assert_eq!(reset.queue, -1);
        assert_eq!(reset.ivl, 0);
        assert_eq!(reset.reps, 0);

        // Reposition both new cards with step 10.
        let moved =
            col.reposition_new_cards(&[cid2, cid1], 100, 10, false, false, &mut rng, &clock)?;
        assert_eq!(moved, 2);
        assert_eq!(
            col.get_card(cid2)?
                .ok_or_else(|| MataError::NotFound("card".into()))?
                .due,
            100
        );
        assert_eq!(
            col.get_card(cid1)?
                .ok_or_else(|| MataError::NotFound("card".into()))?
                .due,
            110
        );
        Ok(())
    }

    #[test]
    fn find_and_replace_literal_regex_and_field_scope() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(3);
        let mut col = Collection::open_in_memory(&clock)?;
        let (note_id, _) = add_basic(
            &mut col,
            1,
            "Hello world",
            "world hello",
            &[],
            &clock,
            &mut rng,
        )?;

        // Scoped to Front only, case-insensitive literal.
        let r1 = col.find_and_replace(
            &[note_id],
            Some("Front"),
            "WORLD",
            "$1",
            false,
            true,
            &clock,
        )?;
        assert_eq!(r1.updated_notes, 1);
        assert_eq!(r1.replacements, 1);
        let n1 = col
            .get_note(note_id)?
            .ok_or_else(|| MataError::NotFound("note".into()))?;
        assert_eq!(n1.fields, vec!["Hello $1", "world hello"]);

        // Regex across all fields.
        let r2 = col.find_and_replace(&[note_id], None, r"(\w+)", "[$1]", true, false, &clock)?;
        assert_eq!(r2.updated_notes, 1);
        let n2 = col
            .get_note(note_id)?
            .ok_or_else(|| MataError::NotFound("note".into()))?;
        assert_eq!(n2.fields[1], "[world] [hello]");
        Ok(())
    }
}
