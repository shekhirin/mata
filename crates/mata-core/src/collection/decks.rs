//! Deck list edits exactly as upstream Anki makes them (rslib `decks/name.rs`,
//! `decks/addupdate.rs`, `decks/reparent.rs`, `decks/remove.rs`), so a rename, move or
//! removal made here syncs as the same rows Anki itself would have written.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension};

use super::{Collection, DeckRecord};
use crate::error::{MataError, MataResult};
use crate::platform::{Clock, IdGenerator, MonotonicIdGenerator};
use crate::schema_proto::{
    DeckKind, deck_kind, decode_deck_kind, default_deck_common_bytes, default_deck_kind_bytes,
    encode_deck_kind,
};
use crate::schema11::{DECK_NAME_SEPARATOR, human_deck_name, native_deck_name};

const DEFAULT_DECK_ID: i64 = 1;
const DEFAULT_DECK_CONFIG_ID: i64 = 1;
/// Upstream resets the undeletable Default deck to its translated preset name; Mata
/// ships English only.
const DEFAULT_DECK_NAME: &str = "Default";
/// Upstream's `first_existing_parent` refuses to look past this many missing ancestors
/// ("deck nesting level too deep"); matching it rejects the same names.
const MISSING_PARENT_LOOKUPS_MAX: usize = 11;
/// Upstream's `is_unix_epoch_timestamp`: learning cards due above this are due at a
/// time of day, below it on a day number.
const DUE_EPOCH_SECS_MIN: i64 = 1_000_000_000;

pub(super) const GRAVE_CARD: i64 = 0;
pub(super) const GRAVE_NOTE: i64 = 1;
const GRAVE_DECK: i64 = 2;

/// What [`Collection::remove_decks`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RemoveDecksReport {
    /// Decks deleted, subdecks included. The Default deck is emptied and renamed back
    /// to "Default" instead, and is not counted.
    pub removed_decks: usize,
    /// Cards deleted from normal decks; cards in filtered decks go back home instead.
    pub removed_cards: usize,
}

pub(super) struct DeckRow {
    id: i64,
    /// Native `\x1f`-separated form.
    name: String,
    pub(super) filtered: bool,
}

type RawDeckRow = (i64, String, Vec<u8>);

fn raw_deck_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawDeckRow> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn to_deck_row((id, name, kind): RawDeckRow) -> MataResult<DeckRow> {
    let filtered = matches!(
        decode_deck_kind(&kind)?.kind,
        Some(deck_kind::Kind::Filtered(_))
    );
    Ok(DeckRow { id, name, filtered })
}

pub(super) fn get_deck_row(conn: &Connection, id: i64) -> MataResult<Option<DeckRow>> {
    conn.query_row(
        "SELECT id, name, kind FROM decks WHERE id = ?1",
        [id],
        raw_deck_row,
    )
    .optional()?
    .map(to_deck_row)
    .transpose()
}

/// `decks.name` is `COLLATE unicase`, so this matches case-insensitively like upstream's
/// `get_deck_id`.
fn deck_id_by_native_name(conn: &Connection, native: &str) -> MataResult<Option<i64>> {
    Ok(conn
        .query_row("SELECT id FROM decks WHERE name = ?1", [native], |r| {
            r.get(0)
        })
        .optional()?)
}

/// Upstream `child_decks`: every descendant in name order, so parents come before their
/// children. `\x20` is the byte after the `\x1f` separator, bounding exactly the names
/// below `parent`.
fn child_decks(conn: &Connection, parent: &str) -> MataResult<Vec<DeckRow>> {
    let start = format!("{parent}{DECK_NAME_SEPARATOR}");
    let end = format!("{parent}\x20");
    let mut stmt = conn
        .prepare("SELECT id, name, kind FROM decks WHERE name >= ?1 AND name < ?2 ORDER BY name")?;
    let rows = stmt.query_map([start, end], raw_deck_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(to_deck_row(row?)?);
    }
    Ok(out)
}

fn immediate_parent_name(native: &str) -> Option<&str> {
    native
        .rsplit_once(DECK_NAME_SEPARATOR)
        .map(|(parent, _)| parent)
}

fn depth(native: &str) -> usize {
    native.split(DECK_NAME_SEPARATOR).count()
}

fn first_existing_parent(conn: &Connection, native: &str) -> MataResult<Option<DeckRow>> {
    let mut name = native;
    for _ in 0..MISSING_PARENT_LOOKUPS_MAX {
        let Some(parent) = immediate_parent_name(name) else {
            return Ok(None);
        };
        if let Some(id) = deck_id_by_native_name(conn, parent)? {
            return get_deck_row(conn, id);
        }
        name = parent;
    }
    Err(MataError::BoundExceeded {
        name: "missing parent decks",
        limit: MISSING_PARENT_LOOKUPS_MAX,
    })
}

/// Upstream `ensure_deck_name_unique`: a name another deck already has gets `+` appended
/// until it is free.
fn unique_name(conn: &Connection, deck_id: i64, mut native: String) -> MataResult<String> {
    while let Some(existing) = deck_id_by_native_name(conn, &native)?
        && existing != deck_id
    {
        native.push('+');
    }
    Ok(native)
}

/// Upstream `NativeDeckName::reparented_name`: `None` when the deck would move onto
/// itself or into its own subtree.
fn reparented_name(dragged: &str, target: Option<&str>) -> Option<String> {
    let base = dragged
        .rsplit(DECK_NAME_SEPARATOR)
        .next()
        .unwrap_or(dragged);
    match target {
        Some(target) => {
            let root = |name: &str| name.split(DECK_NAME_SEPARATOR).next().map(str::to_owned);
            if target.starts_with(dragged) && root(target) == root(dragged) {
                None
            } else {
                Some(format!("{target}{DECK_NAME_SEPARATOR}{base}"))
            }
        }
        None => Some(base.to_string()),
    }
}

fn set_deck_name(conn: &Connection, id: i64, native: &str, mtime_secs: i64) -> MataResult<()> {
    conn.execute(
        "UPDATE decks SET name = ?2, mtime_secs = ?3, usn = -1 WHERE id = ?1",
        (id, native, mtime_secs),
    )?;
    Ok(())
}

/// Upstream `rename_child_decks`: descendants keep their path below the renamed deck.
fn rename_child_decks(
    conn: &Connection,
    old_parent: &str,
    new_parent: &str,
    mtime_secs: i64,
) -> MataResult<()> {
    let old_depth = depth(old_parent);
    let separator = DECK_NAME_SEPARATOR.to_string();
    for child in child_decks(conn, old_parent)? {
        let below: Vec<&str> = child
            .name
            .split(DECK_NAME_SEPARATOR)
            .skip(old_depth)
            .collect();
        let name = format!("{new_parent}{separator}{}", below.join(&separator));
        set_deck_name(conn, child.id, &name, mtime_secs)?;
    }
    Ok(())
}

fn create_missing_parents(
    conn: &Connection,
    id_gen: &mut MonotonicIdGenerator,
    native: &str,
    clock: &dyn Clock,
) -> MataResult<()> {
    let mut name = native;
    while let Some(parent) = immediate_parent_name(name) {
        if deck_id_by_native_name(conn, parent)?.is_none() {
            insert_normal_deck(conn, id_gen, parent, clock)?;
        }
        name = parent;
    }
    Ok(())
}

pub(super) fn insert_normal_deck(
    conn: &Connection,
    id_gen: &mut MonotonicIdGenerator,
    native: &str,
    clock: &dyn Clock,
) -> MataResult<DeckRecord> {
    let id = id_gen.next_id(clock);
    let mtime_secs = clock.now_epoch_secs();
    let usn = -1i64;
    conn.execute(
        "INSERT INTO decks (id, name, mtime_secs, usn, common, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        (
            id,
            native,
            mtime_secs,
            usn,
            default_deck_common_bytes(),
            default_deck_kind_bytes(DEFAULT_DECK_CONFIG_ID),
        ),
    )?;
    Ok(DeckRecord {
        id,
        name: human_deck_name(native),
        mtime_secs,
        usn,
    })
}

pub(super) fn add_grave(conn: &Connection, oid: i64, kind: i64) -> MataResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO graves (oid, type, usn) VALUES (?1, ?2, -1)",
        (oid, kind),
    )?;
    Ok(())
}

/// Upstream `all_cards_in_single_deck`: cards homed here, including those lent to a
/// filtered deck.
fn cards_in_single_deck(conn: &Connection, deck_id: i64) -> MataResult<Vec<i64>> {
    let mut stmt = conn
        .prepare("SELECT id FROM cards WHERE did = ?1 OR (odid != 0 AND odid = ?1) ORDER BY id")?;
    let rows = stmt.query_map([deck_id], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Upstream `remove_cards_and_orphaned_notes`; returns how many notes it removed.
pub(super) fn remove_cards_and_orphaned_notes(
    conn: &Connection,
    card_ids: &[i64],
) -> MataResult<usize> {
    let mut note_ids = BTreeSet::new();
    let mut removed_notes = 0;
    for &card_id in card_ids {
        let note_id: Option<i64> = conn
            .query_row("SELECT nid FROM cards WHERE id = ?1", [card_id], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(note_id) = note_id {
            note_ids.insert(note_id);
            add_grave(conn, card_id, GRAVE_CARD)?;
            conn.execute("DELETE FROM cards WHERE id = ?1", [card_id])?;
        }
    }
    for note_id in note_ids {
        let orphaned: bool = conn.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM cards WHERE nid = ?1)",
            [note_id],
            |r| r.get(0),
        )?;
        if orphaned && conn.execute("DELETE FROM notes WHERE id = ?1", [note_id])? > 0 {
            add_grave(conn, note_id, GRAVE_NOTE)?;
            removed_notes += 1;
        }
    }
    Ok(removed_notes)
}

/// Upstream `return_all_cards_in_filtered_deck` via
/// `remove_from_filtered_deck_restoring_queue`.
fn return_filtered_cards_home(conn: &Connection, deck_id: i64, mtime_secs: i64) -> MataResult<()> {
    for card_id in cards_in_single_deck(conn, deck_id)? {
        let (odid, odue, due, ctype, queue): (i64, i64, i64, i64, i64) = conn.query_row(
            "SELECT odid, odue, due, type, queue FROM cards WHERE id = ?1",
            [card_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        if odid == 0 {
            // Not lent to a filtered deck; upstream still marks it modified.
            conn.execute(
                "UPDATE cards SET mod = ?2, usn = -1 WHERE id = ?1",
                (card_id, mtime_secs),
            )?;
            continue;
        }
        let due = if odue != 0 { odue } else { due };
        // Negative queues (suspended, buried) are user state the return keeps.
        let queue = if queue >= 0 {
            match ctype {
                1 | 3 if due > DUE_EPOCH_SECS_MIN => 1,
                1 | 3 => 3,
                other => other,
            }
        } else {
            queue
        };
        conn.execute(
            "UPDATE cards SET did = ?2, odid = 0, due = ?3, odue = 0, queue = ?4,
                 mod = ?5, usn = -1 WHERE id = ?1",
            (card_id, odid, due, queue, mtime_secs),
        )?;
    }
    Ok(())
}

fn filtered_parent_error(parent: &DeckRow) -> MataError {
    MataError::InvalidInput(format!(
        "filtered deck {} cannot have subdecks",
        human_deck_name(&parent.name)
    ))
}

impl Collection {
    /// Upstream's deck list (`deck_tree` via `hide_default_deck`) leaves out the Default
    /// deck while it is a top-level leaf without cards of its own and another top-level
    /// deck exists. Deleting Default empties it rather than removing it, so this is what
    /// makes that deletion visible.
    pub fn default_deck_hidden(&self) -> MataResult<bool> {
        let Some(default) = get_deck_row(&self.anki_conn, DEFAULT_DECK_ID)? else {
            return Ok(false);
        };
        let has_cards: bool = self.anki_conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM cards WHERE did = ?1)",
            [DEFAULT_DECK_ID],
            |r| r.get(0),
        )?;
        if has_cards
            || depth(&default.name) != 1
            || !child_decks(&self.anki_conn, &default.name)?.is_empty()
        {
            return Ok(false);
        }
        let other_top_level: bool = self.anki_conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM decks WHERE id != ?1 AND instr(name, ?2) = 0)",
            (DEFAULT_DECK_ID, DECK_NAME_SEPARATOR.to_string()),
            |r| r.get(0),
        )?;
        Ok(other_top_level)
    }

    /// Upstream `rename_deck`: the name is normalized, made unique with `+`, takes the
    /// case of its nearest existing parent, and missing parents are created; subdecks
    /// move with it. Renaming a deck below itself (`A` to `A::B`) recreates `A`.
    pub fn rename_deck(
        &mut self,
        deck_id: i64,
        new_name: &str,
        clock: &dyn Clock,
    ) -> MataResult<DeckRecord> {
        let mtime_secs = clock.now_epoch_secs();
        let tx = self.anki_conn.unchecked_transaction()?;
        let original = get_deck_row(&tx, deck_id)?
            .ok_or_else(|| MataError::NotFound(format!("deck {deck_id}")))?;
        let mut name = unique_name(&tx, deck_id, native_deck_name(new_name))?;
        if name != original.name {
            if let Some(parent) = first_existing_parent(&tx, &name)? {
                if parent.filtered {
                    return Err(filtered_parent_error(&parent));
                }
                let parent_depth = depth(&parent.name);
                let below: Vec<&str> = name.split(DECK_NAME_SEPARATOR).skip(parent_depth).collect();
                let separator = DECK_NAME_SEPARATOR.to_string();
                let matched = format!("{}{separator}{}", parent.name, below.join(&separator));
                if below.len() > 1 {
                    create_missing_parents(&tx, &mut self.id_gen, &matched, clock)?;
                }
                name = matched;
            } else {
                create_missing_parents(&tx, &mut self.id_gen, &name, clock)?;
            }
            rename_child_decks(&tx, &original.name, &name, mtime_secs)?;
            set_deck_name(&tx, deck_id, &name, mtime_secs)?;
            // A deck renamed below itself left its old path without a deck.
            create_missing_parents(&tx, &mut self.id_gen, &name, clock)?;
            tx.execute(
                "UPDATE col SET mod = ?1 WHERE id = 1",
                [clock.now_epoch_ms()],
            )?;
        }
        tx.commit()?;
        self.get_deck(deck_id)?
            .ok_or_else(|| MataError::NotFound(format!("deck {deck_id}")))
    }

    /// Upstream `reparent_decks`: each deck (with its subdecks) moves under `new_parent`,
    /// or to the top level for `None` or a parent that no longer exists. Moves onto
    /// itself or into its own subtree are skipped. Returns how many decks moved.
    pub fn reparent_decks(
        &mut self,
        deck_ids: &[i64],
        new_parent: Option<i64>,
        clock: &dyn Clock,
    ) -> MataResult<usize> {
        let mtime_secs = clock.now_epoch_secs();
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut target = None;
        if let Some(parent_id) = new_parent
            && let Some(parent) = get_deck_row(&tx, parent_id)?
        {
            if parent.filtered {
                return Err(filtered_parent_error(&parent));
            }
            target = Some(parent.name);
        }

        let mut moved = 0;
        for &deck_id in deck_ids {
            let Some(deck) = get_deck_row(&tx, deck_id)? else {
                continue;
            };
            let Some(name) = reparented_name(&deck.name, target.as_deref()) else {
                continue;
            };
            if name == deck.name {
                continue;
            }
            let name = unique_name(&tx, deck_id, name)?;
            rename_child_decks(&tx, &deck.name, &name, mtime_secs)?;
            set_deck_name(&tx, deck_id, &name, mtime_secs)?;
            moved += 1;
        }
        if moved > 0 {
            tx.execute(
                "UPDATE col SET mod = ?1 WHERE id = 1",
                [clock.now_epoch_ms()],
            )?;
        }
        tx.commit()?;
        Ok(moved)
    }

    /// Sets the deck's own new-cards-per-day limit (upstream deck options, "This deck"), or
    /// clears it with `None` so the preset's limit applies. Any today-only override is
    /// cleared too, since it would otherwise win until the day ends. Like every daily
    /// limit, it also caps new cards from the deck's subdecks.
    pub fn set_deck_new_limit(
        &mut self,
        deck_id: i64,
        limit: Option<u32>,
        clock: &dyn Clock,
    ) -> MataResult<()> {
        let tx = self.anki_conn.unchecked_transaction()?;
        let blob: Vec<u8> = tx
            .query_row("SELECT kind FROM decks WHERE id = ?1", [deck_id], |r| {
                r.get(0)
            })
            .optional()?
            .ok_or_else(|| MataError::NotFound(format!("deck {deck_id}")))?;
        let Some(deck_kind::Kind::Normal(mut normal)) = decode_deck_kind(&blob)?.kind else {
            return Err(MataError::InvalidInput(format!(
                "deck {deck_id} is filtered; its search bounds it, not daily limits"
            )));
        };
        if normal.new_limit == limit && normal.new_limit_today.is_none() {
            return Ok(());
        }
        normal.new_limit = limit;
        normal.new_limit_today = None;
        let kind = encode_deck_kind(&DeckKind {
            kind: Some(deck_kind::Kind::Normal(normal)),
        });
        tx.execute(
            "UPDATE decks SET kind = ?2, mtime_secs = ?3, usn = -1 WHERE id = ?1",
            (deck_id, kind, clock.now_epoch_secs()),
        )?;
        tx.execute(
            "UPDATE col SET mod = ?1 WHERE id = 1",
            [clock.now_epoch_ms()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Upstream `remove_decks_and_child_decks`: each deck and its subdecks go, deleting
    /// the cards homed in them (and notes left without cards); filtered decks return
    /// their cards home. The Default deck cannot be deleted: it is emptied and renamed
    /// back to "Default".
    pub fn remove_decks(
        &mut self,
        deck_ids: &[i64],
        clock: &dyn Clock,
    ) -> MataResult<RemoveDecksReport> {
        let mtime_secs = clock.now_epoch_secs();
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut report = RemoveDecksReport::default();
        let mut removed_card_ids = Vec::new();
        let mut changed = false;
        for &deck_id in deck_ids {
            let Some(deck) = get_deck_row(&tx, deck_id)? else {
                continue;
            };
            let children = child_decks(&tx, &deck.name)?;
            for deck in std::iter::once(deck).chain(children) {
                changed = true;
                if deck.filtered {
                    return_filtered_cards_home(&tx, deck.id, mtime_secs)?;
                } else {
                    let card_ids = cards_in_single_deck(&tx, deck.id)?;
                    remove_cards_and_orphaned_notes(&tx, &card_ids)?;
                    report.removed_cards += card_ids.len();
                    removed_card_ids.extend(card_ids);
                }
                // Upstream `clear_aux_config_for_deck` drops the `_deck_{id}_` keys; the
                // backtick is the byte after `_`, bounding exactly that prefix.
                tx.execute(
                    "DELETE FROM config WHERE KEY > ?1 AND KEY < ?2",
                    (format!("_deck_{}_", deck.id), format!("_deck_{}`", deck.id)),
                )?;
                if deck.id == DEFAULT_DECK_ID {
                    let name = unique_name(&tx, deck.id, DEFAULT_DECK_NAME.to_string())?;
                    set_deck_name(&tx, deck.id, &name, mtime_secs)?;
                } else {
                    tx.execute("DELETE FROM decks WHERE id = ?1", [deck.id])?;
                    add_grave(&tx, deck.id, GRAVE_DECK)?;
                    report.removed_decks += 1;
                }
            }
        }
        if changed {
            tx.execute(
                "UPDATE col SET mod = ?1 WHERE id = 1",
                [clock.now_epoch_ms()],
            )?;
        }
        tx.commit()?;

        self.sidecar
            .delete_undo_checkpoints_for_cards(&removed_card_ids)?;
        if self.get_deck(self.current_deck_id)?.is_none() {
            self.current_deck_id = DEFAULT_DECK_ID;
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{DeterministicClock, DeterministicRng};
    use crate::schema_proto::{DeckKind, FilteredDeck, encode_deck_kind};
    use crate::{NewNote, TemplateSpec};

    fn found<T>(value: Option<T>, what: &str) -> MataResult<T> {
        value.ok_or_else(|| MataError::InvalidInput(format!("{what} deck is missing")))
    }

    fn setup() -> MataResult<(Collection, DeterministicClock, DeterministicRng, i64)> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let nt = col.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        Ok((col, clock, DeterministicRng::from_seed(7), nt.id))
    }

    fn add_note(
        col: &mut Collection,
        clock: &mut DeterministicClock,
        rng: &mut DeterministicRng,
        notetype_id: i64,
        deck_id: i64,
    ) -> MataResult<(i64, i64)> {
        clock.advance_ms(1_000);
        let (note, cards) = col.add_note(
            &NewNote {
                deck_id,
                notetype_id,
                fields: &["front".to_string(), "back".to_string()],
                tags: &[],
                allow_duplicate: true,
            },
            clock,
            rng,
        )?;
        Ok((note.id, cards[0].id))
    }

    fn count(col: &Collection, sql: &str) -> MataResult<i64> {
        Ok(col.anki_connection().query_row(sql, [], |r| r.get(0))?)
    }

    #[test]
    fn deck_new_limit_is_stored_in_the_deck_kind_and_marked_for_sync() -> MataResult<()> {
        let (mut col, mut clock, _, _) = setup()?;
        let deck = col.create_deck("Japanese", &clock)?.id;
        let normal = |col: &Collection| -> MataResult<crate::schema_proto::NormalDeck> {
            let blob: Vec<u8> = col.anki_connection().query_row(
                "SELECT kind FROM decks WHERE id = ?1",
                [deck],
                |r| r.get(0),
            )?;
            match decode_deck_kind(&blob)?.kind {
                Some(deck_kind::Kind::Normal(n)) => Ok(n),
                other => Err(MataError::InvalidInput(format!("not normal: {other:?}"))),
            }
        };
        let mut today = normal(&col)?;
        today.new_limit_today = Some(crate::schema_proto::DayLimit { limit: 3, today: 0 });
        col.anki_connection().execute(
            "UPDATE decks SET kind = ?2, usn = 5 WHERE id = ?1",
            (
                deck,
                encode_deck_kind(&DeckKind {
                    kind: Some(deck_kind::Kind::Normal(today)),
                }),
            ),
        )?;
        clock.advance_ms(5_000);
        col.set_deck_new_limit(deck, Some(15), &clock)?;
        let stored = normal(&col)?;
        assert_eq!(stored.new_limit, Some(15));
        assert_eq!(stored.new_limit_today, None);
        assert_eq!(
            count(&col, &format!("SELECT usn FROM decks WHERE id = {deck}"))?,
            -1
        );
        col.set_deck_new_limit(deck, None, &clock)?;
        assert_eq!(normal(&col)?.new_limit, None);
        assert!(matches!(
            col.set_deck_new_limit(-deck, Some(1), &clock),
            Err(MataError::NotFound(_))
        ));
        Ok(())
    }

    #[test]
    fn rename_carries_subdecks_and_removal_deletes_their_cards() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup()?;
        let child = col.create_deck("A::B", &clock)?;
        let parent = found(col.get_deck_by_name("A")?, "parent")?.id;
        let (note, card) = add_note(&mut col, &mut clock, &mut rng, nt, child.id)?;

        col.rename_deck(parent, "Z", &clock)?;
        assert_eq!(found(col.get_deck(child.id)?, "child")?.name, "Z::B");

        col.set_current_deck(child.id)?;
        let report = col.remove_decks(&[parent], &clock)?;
        assert_eq!(
            report,
            RemoveDecksReport {
                removed_decks: 2,
                removed_cards: 1
            }
        );
        assert!(col.get_deck(child.id)?.is_none());
        assert_eq!(col.current_deck_id(), DEFAULT_DECK_ID);
        assert_eq!(count(&col, "SELECT COUNT(*) FROM notes")?, 0);
        let graves = |kind: i64, oid: i64| {
            count(
                &col,
                &format!("SELECT COUNT(*) FROM graves WHERE type = {kind} AND oid = {oid}"),
            )
        };
        assert_eq!(graves(GRAVE_CARD, card)?, 1);
        assert_eq!(graves(GRAVE_NOTE, note)?, 1);
        assert_eq!(graves(GRAVE_DECK, parent)?, 1);
        assert_eq!(graves(GRAVE_DECK, child.id)?, 1);
        Ok(())
    }

    #[test]
    fn removing_a_filtered_deck_returns_its_cards_home() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup()?;
        let home = col.create_deck("Home", &clock)?;
        let (note, card) = add_note(&mut col, &mut clock, &mut rng, nt, home.id)?;
        let filtered_id = 42;
        let kind = DeckKind {
            kind: Some(deck_kind::Kind::Filtered(FilteredDeck::default())),
        };
        col.anki_connection().execute(
            "INSERT INTO decks (id, name, mtime_secs, usn, common, kind)
             VALUES (?1, 'Filtered', 0, 0, ?2, ?3)",
            (
                filtered_id,
                default_deck_common_bytes(),
                encode_deck_kind(&kind),
            ),
        )?;
        // Lent out as a learning card due by timestamp, as rescheduling in it would.
        col.anki_connection().execute(
            "UPDATE cards SET did = ?2, odid = ?3, odue = 1700001000, due = -5, type = 1,
                 queue = 0 WHERE id = ?1",
            (card, filtered_id, home.id),
        )?;

        assert!(col.rename_deck(home.id, "Filtered::Sub", &clock).is_err());
        assert!(
            col.reparent_decks(&[home.id], Some(filtered_id), &clock)
                .is_err()
        );

        let report = col.remove_decks(&[filtered_id], &clock)?;
        assert_eq!(
            report,
            RemoveDecksReport {
                removed_decks: 1,
                removed_cards: 0
            }
        );
        let (did, odid, due, odue, queue): (i64, i64, i64, i64, i64) =
            col.anki_connection().query_row(
                "SELECT did, odid, due, odue, queue FROM cards WHERE id = ?1",
                [card],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
        assert_eq!(
            (did, odid, due, odue, queue),
            (home.id, 0, 1_700_001_000, 0, 1)
        );
        assert!(col.get_note(note)?.is_some());
        Ok(())
    }

    #[test]
    fn empty_default_deck_is_hidden_like_upstream() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup()?;
        assert!(!col.default_deck_hidden()?, "the only top-level deck stays");
        let other = col.create_deck("Other", &clock)?;
        assert!(col.default_deck_hidden()?);

        let child = col.create_deck("Default::Child", &clock)?;
        assert!(!col.default_deck_hidden()?, "a deck with subdecks stays");
        col.remove_decks(&[child.id], &clock)?;
        assert!(col.default_deck_hidden()?);

        add_note(&mut col, &mut clock, &mut rng, nt, DEFAULT_DECK_ID)?;
        assert!(!col.default_deck_hidden()?, "a deck with cards stays");
        col.remove_decks(&[DEFAULT_DECK_ID], &clock)?;
        assert!(col.default_deck_hidden()?, "deleting Default hides it");

        col.reparent_decks(&[DEFAULT_DECK_ID], Some(other.id), &clock)?;
        assert!(
            !col.default_deck_hidden()?,
            "only a top-level Default hides"
        );
        Ok(())
    }

    #[test]
    fn default_deck_is_emptied_and_renamed_back_not_deleted() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup()?;
        add_note(&mut col, &mut clock, &mut rng, nt, DEFAULT_DECK_ID)?;
        col.rename_deck(DEFAULT_DECK_ID, "Mine", &clock)?;
        let report = col.remove_decks(&[DEFAULT_DECK_ID], &clock)?;
        assert_eq!(
            report,
            RemoveDecksReport {
                removed_decks: 0,
                removed_cards: 1
            }
        );
        let default = found(col.get_deck(DEFAULT_DECK_ID)?, "Default")?;
        assert_eq!(default.name, "Default");
        assert_eq!(count(&col, "SELECT COUNT(*) FROM cards")?, 0);
        Ok(())
    }

    #[test]
    fn reparented_name_matches_upstream() {
        let n = |s: &str| s.replace(':', "\x1f");
        let r = |drag: &str, drop: Option<&str>| reparented_name(&n(drag), drop.map(n).as_deref());
        assert_eq!(r("drag", Some("drop")), Some(n("drop:drag")));
        assert_eq!(r("drag", None), Some(n("drag")));
        assert_eq!(r("drag:child", None), Some(n("child")));
        assert_eq!(
            r("drag:child", Some("drop:deck")),
            Some(n("drop:deck:child"))
        );
        assert_eq!(r("drag:child", Some("drag")), Some(n("drag:child")));
        assert_eq!(
            r("drag:child:grandchild", Some("drag")),
            Some(n("drag:grandchild"))
        );
        assert_eq!(r("drag", Some("drag:child:grandchild")), None);
        assert_eq!(r("foo:bar", Some("foo:bar")), None);
        assert_eq!(r("a", Some("ab")), Some(n("ab:a")));
    }
}
