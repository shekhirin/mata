//! Seeded DST for Phase 4 collection maintenance: search operators that split states
//! (`is:buried-manually`/`-sibling`, `prop:pos`, `prop:rated`) checked against the
//! card rows; the tag manager's collection-wide ops checked against the notes they
//! match; empty-card removal checked against the fields; and card type edits checked
//! against the cards they add, remove and move; and notetype changes checked against
//! their field and card type maps; plus a canary per
//! invariant proving the checker catches a violation.

use std::collections::BTreeSet;

use mata_core::{
    Clock, Collection, DeterministicClock, DeterministicRng, NewNote, NotetypeRecord, ReviewCommit,
    ReviewKind, RevlogInterval, Rng, TemplateSpec, export_sqlite_bytes,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// A broken `is:buried-sibling` that also matches manually buried cards.
    SiblingSearchMatchesManual,
    /// A broken tag rename that leaves the old tag on one of the notes it matched.
    RenameMissesNote,
    /// Empty-card removal that ignores "keep notes" and deletes all-empty notes.
    EmptyCardsIgnoreKeepNotes,
    /// A card type removal that leaves one later card at its old ordinal.
    TemplateRemovalSkipsShift,
    /// A notetype change that leaves one moved note's first card one ordinal off.
    ChangeNotetypeSkipsMove,
}

struct World {
    col: Collection,
    clock: DeterministicClock,
    rng: DeterministicRng,
    notetype: NotetypeRecord,
    note_ids: Vec<i64>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn setup(seed: u64) -> Result<World, String> {
    let rng = DeterministicRng::from_seed(seed ^ 0x4D41_494E_5434_0001);
    let clock = DeterministicClock::new(1_700_000_000_000 + ((seed % 7_919) as i64) * 60_000);
    let mut col = Collection::open_in_memory(&clock).map_err(err)?;
    let notetype = col
        .create_notetype(
            "Two Way",
            &["Front".to_string(), "Back".to_string(), "Extra".to_string()],
            &[
                TemplateSpec {
                    name: "Forward".to_string(),
                    qfmt: "{{Front}}".to_string(),
                    afmt: "{{Back}}".to_string(),
                },
                TemplateSpec {
                    name: "Reverse".to_string(),
                    qfmt: "{{#Extra}}{{Back}}{{/Extra}}".to_string(),
                    afmt: "{{Front}}".to_string(),
                },
            ],
            &clock,
        )
        .map_err(err)?;
    Ok(World {
        col,
        clock,
        rng,
        notetype,
        note_ids: Vec::new(),
    })
}

fn add_notes(w: &mut World, count: usize) -> Result<(), String> {
    const WORDS: [&str; 5] = ["alpha", "beta", "食べる", "カタカナ", "delta"];
    const TAGS: [&str; 5] = ["jlpt::n5", "jlpt::n4", "verb", "Verb::irregular", "misc"];
    for i in 0..count {
        let word = WORDS[w.rng.next_range_u64(WORDS.len() as u64) as usize];
        let extra = if w.rng.next_range_u64(2) == 0 {
            "x"
        } else {
            ""
        };
        let tags: Vec<String> = (0..w.rng.next_range_u64(3))
            .map(|_| TAGS[w.rng.next_range_u64(TAGS.len() as u64) as usize].to_string())
            .collect();
        let fields = vec![format!("{word}{i}"), format!("back{i}"), extra.to_string()];
        let (note, _) = w
            .col
            .add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: w.notetype.id,
                    fields: &fields,
                    tags: &tags,
                    allow_duplicate: true,
                },
                &w.clock,
                &mut w.rng,
            )
            .map_err(err)?;
        w.note_ids.push(note.id);
    }
    Ok(())
}

fn all_cards(w: &World) -> Result<Vec<mata_core::CardRecord>, String> {
    let mut cards = Vec::new();
    for &nid in &w.note_ids {
        cards.extend(w.col.list_cards_for_note(nid).map_err(err)?);
    }
    Ok(cards)
}

fn found(w: &World, query: &str) -> Result<BTreeSet<i64>, String> {
    Ok(w.col
        .find_cards(query, &w.clock)
        .map_err(|e| format!("{query}: {e}"))?
        .into_iter()
        .collect())
}

/// Reviews, manual and sibling buries and manual reschedules spread over a few days,
/// then checks the state-splitting search operators against the card rows.
fn check_search(w: &mut World, seed: u64, fault: Fault) -> Result<(), String> {
    let card_ids: Vec<i64> = all_cards(w)?.iter().map(|c| c.id).collect();
    for step in 0..18 {
        w.clock
            .advance_ms(3_600_000 * (1 + w.rng.next_range_u64(20) as i64));
        let cid = card_ids[w.rng.next_range_u64(card_ids.len() as u64) as usize];
        match w.rng.next_range_u64(4) {
            0 => {
                w.col
                    .commit_review(
                        ReviewCommit {
                            card_id: cid,
                            now_epoch_ms: w.clock.now_epoch_ms(),
                            ease: 1 + w.rng.next_range_u64(4) as i64,
                            kind: ReviewKind::Learning,
                            time_ms: 1_000,
                            revlog_ivl: RevlogInterval::Days(2),
                            revlog_last_ivl: RevlogInterval::Seconds(0),
                            next_card_type: 2,
                            next_queue: 2,
                            next_due: 3,
                            next_ivl: 2,
                            next_factor: 2_500,
                            next_reps: 1,
                            next_lapses: 0,
                            next_left: 0,
                        },
                        None,
                    )
                    .map_err(|e| format!("seed {seed} step {step}: review: {e}"))?;
            }
            1 => {
                w.col.bury_cards(&[cid], &w.clock).map_err(err)?;
            }
            2 => {
                // Sibling burying happens inside the scheduler; set the queue it leaves.
                w.col
                    .anki_connection()
                    .execute("UPDATE cards SET queue = -2 WHERE id = ?1", [cid])
                    .map_err(err)?;
            }
            _ => {
                // A manual reschedule leaves an `ease = 0` revlog row.
                w.col
                    .anki_connection()
                    .execute(
                        "INSERT INTO revlog VALUES (?1, ?2, -1, 0, 0, 0, 0, 0, 4)",
                        (w.clock.now_epoch_ms() + step, cid),
                    )
                    .map_err(err)?;
            }
        }
    }

    let cards = all_cards(w)?;
    let by_queue = |q: i64| -> BTreeSet<i64> {
        cards
            .iter()
            .filter(|c| c.queue == q)
            .map(|c| c.id)
            .collect()
    };
    let manual = found(w, "is:buried-manually")?;
    let sibling = if fault == Fault::SiblingSearchMatchesManual {
        found(w, "is:buried")?
    } else {
        found(w, "is:buried-sibling")?
    };
    let buried = found(w, "is:buried")?;
    if manual != by_queue(-3) || sibling != by_queue(-2) {
        return Err(format!(
            "seed {seed}: buried kinds disagree with queues: manual {manual:?} vs {:?}, \
             sibling {sibling:?} vs {:?}",
            by_queue(-3),
            by_queue(-2)
        ));
    }
    if !manual.is_disjoint(&sibling)
        || manual.union(&sibling).copied().collect::<BTreeSet<_>>() != buried
    {
        return Err(format!("seed {seed}: is:buried is not manual + sibling"));
    }

    for pos in [0_u32, 1, 3, 7, 20] {
        let want: BTreeSet<i64> = cards
            .iter()
            .filter(|c| c.card_type == 0 && c.due <= i64::from(pos))
            .map(|c| c.id)
            .collect();
        if found(w, &format!("prop:pos<={pos}"))? != want {
            return Err(format!(
                "seed {seed}: prop:pos<={pos} disagrees with new card positions"
            ));
        }
    }
    for days in 1..=3 {
        let relative = found(w, &format!("prop:rated>-{days}"))?;
        let rated = found(w, &format!("rated:{days}"))?;
        if relative != rated {
            return Err(format!(
                "seed {seed}: prop:rated>-{days} {relative:?} != rated:{days} {rated:?}"
            ));
        }
    }
    Ok(())
}

/// Upstream's tag matching: the tag itself or one nested under it, ignoring case.
fn under(tag: &str, prefix: &str) -> bool {
    let (tag, prefix) = (tag.to_lowercase(), prefix.to_lowercase());
    tag == prefix || tag.starts_with(&format!("{prefix}::"))
}

type NoteTags = Vec<(i64, Vec<String>, i64)>;

fn note_tags(w: &World) -> Result<NoteTags, String> {
    let mut out = Vec::new();
    for &nid in &w.note_ids {
        let note = w
            .col
            .get_note(nid)
            .map_err(err)?
            .ok_or_else(|| format!("note {nid} vanished"))?;
        out.push((nid, note.tags, note.usn));
    }
    Ok(out)
}

fn registered(w: &World) -> Result<Vec<String>, String> {
    let conn = w.col.anki_connection();
    let mut stmt = conn.prepare("SELECT tag FROM tags").map_err(err)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(err)?;
    rows.collect::<Result<_, _>>().map_err(err)
}

fn tagged(notes: &NoteTags, prefix: &str) -> BTreeSet<i64> {
    notes
        .iter()
        .filter(|(_, tags, _)| tags.iter().any(|t| under(t, prefix)))
        .map(|(id, _, _)| *id)
        .collect()
}

/// Random tag manager ops (renames that merge and reparent, deletes, clearing unused
/// tags), each checked against the notes' tags before it: exactly the matched notes
/// change, the old names are gone, nothing else moves, and every tag a note uses stays
/// registered (what Anki's sync and "check database" expect).
fn check_tags(w: &mut World, seed: u64, fault: Fault) -> Result<(), String> {
    const NAMES: [&str; 8] = [
        "jlpt",
        "JLPT::n3",
        "verb",
        "Verb::irregular",
        "grammar",
        "misc::old",
        "jlpt::n5",
        "misc",
    ];
    for step in 0..12 {
        w.clock.advance_ms(60_000);
        let before = note_tags(w)?;
        let pick =
            |rng: &mut DeterministicRng| NAMES[rng.next_range_u64(NAMES.len() as u64) as usize];
        let op = w.rng.next_range_u64(4);
        let ctx = |what: &str| format!("seed {seed} step {step}: {what}");
        // Notes the op may change, and the prefixes that must match nothing afterwards.
        let (touched, gone) = match op {
            0 | 1 => {
                let (old, new) = (pick(&mut w.rng), pick(&mut w.rng));
                if under(old, new) || under(new, old) {
                    continue;
                }
                let matched = tagged(&before, old);
                let mut changed = w.col.rename_tag(old, new, &w.clock).map_err(err)?;
                if fault == Fault::RenameMissesNote
                    && let Some(&first) = matched.first()
                {
                    w.col
                        .add_tags(&[first], &[old.to_string()], &w.clock)
                        .map_err(err)?;
                    changed = matched.len();
                }
                if changed != matched.len() {
                    return Err(ctx(&format!(
                        "rename {old} -> {new} reported {changed} notes, {} matched",
                        matched.len()
                    )));
                }
                let after = note_tags(w)?;
                let want: BTreeSet<i64> = tagged(&before, new).union(&matched).copied().collect();
                if tagged(&after, new) != want {
                    return Err(ctx(&format!(
                        "rename {old} -> {new} lost or invented notes"
                    )));
                }
                (matched, Some(old))
            }
            2 => {
                let name = pick(&mut w.rng);
                let matched = tagged(&before, name);
                let changed = w
                    .col
                    .delete_tags(&[name.to_string()], &w.clock)
                    .map_err(err)?;
                if changed != matched.len() {
                    return Err(ctx(&format!("delete {name} reported {changed} notes")));
                }
                if registered(w)?.iter().any(|t| under(t, name)) {
                    return Err(ctx(&format!("delete {name} left it registered")));
                }
                (matched, Some(name))
            }
            _ => {
                w.col.clear_unused_tags(&w.clock).map_err(err)?;
                let after = note_tags(w)?;
                for tag in registered(w)? {
                    if tagged(&after, &tag).is_empty() {
                        return Err(ctx(&format!("clear unused kept unused {tag}")));
                    }
                }
                (BTreeSet::new(), None)
            }
        };
        let after = note_tags(w)?;
        if let Some(name) = gone
            && !tagged(&after, name).is_empty()
        {
            return Err(ctx(&format!(
                "{name} is still on notes {:?}",
                tagged(&after, name)
            )));
        }
        for (b, a) in before.iter().zip(&after) {
            if !touched.contains(&b.0) && b != a {
                return Err(ctx(&format!("note {} changed without matching", b.0)));
            }
            if touched.contains(&b.0) && a.2 != -1 {
                return Err(ctx(&format!("note {} changed without usn -1", b.0)));
            }
        }
        let names = registered(w)?;
        for (_, tags, _) in &after {
            for tag in tags {
                if !names.iter().any(|r| r.to_lowercase() == tag.to_lowercase()) {
                    return Err(ctx(&format!("note tag {tag} is not registered")));
                }
            }
        }
    }
    Ok(())
}

/// Whether the "Two Way" card at `ord` has content, judged from the fields alone (the
/// checker's own model of upstream's rule; `<br>` and spaces count as empty).
fn card_filled(fields: &[String], ord: i64) -> bool {
    let filled = |s: &str| !s.replace("<br>", "").trim().is_empty();
    match ord {
        0 => filled(&fields[0]),
        _ => filled(&fields[2]) && filled(&fields[1]),
    }
}

/// Edits fields so cards lose (and regain) their content, then removes empty cards with
/// and without keeping notes, checking the removal against the fields.
fn check_empty_cards(w: &mut World, seed: u64, fault: Fault) -> Result<(), String> {
    const TEXTS: [&str; 4] = ["", "word", " <br> ", "x"];
    for round in 0..4 {
        let ctx = |what: &str| format!("seed {seed} empty-cards round {round}: {what}");
        for &nid in &w.note_ids.clone() {
            if w.col.get_note(nid).map_err(err)?.is_none() || w.rng.next_range_u64(3) != 0 {
                continue;
            }
            let fields: Vec<String> = (0..3)
                .map(|_| TEXTS[w.rng.next_range_u64(TEXTS.len() as u64) as usize].to_string())
                .collect();
            w.clock.advance_ms(1_000);
            w.col
                .update_note_fields(nid, &fields, &w.clock)
                .map_err(err)?;
        }
        let keep_notes = w.rng.next_range_u64(2) == 0;
        // (card, note, filled), and each live note's card count.
        let mut cards = Vec::new();
        let mut expected_cards = BTreeSet::new();
        let mut expected_notes = BTreeSet::new();
        for &nid in &w.note_ids {
            let Some(note) = w.col.get_note(nid).map_err(err)? else {
                continue;
            };
            let note_cards = w.col.list_cards_for_note(nid).map_err(err)?;
            let mut empty: Vec<(i64, i64)> = note_cards
                .iter()
                .filter(|c| !card_filled(&note.fields, c.ord))
                .map(|c| (c.ord, c.id))
                .collect();
            empty.sort_unstable();
            let all_empty = empty.len() == note_cards.len();
            let skip = usize::from(keep_notes && all_empty);
            expected_cards.extend(empty.iter().skip(skip).map(|(_, id)| *id));
            if all_empty && !keep_notes {
                expected_notes.insert(nid);
            }
            cards.extend(note_cards.iter().map(|c| (c.id, nid)));
        }
        let reported: usize = w
            .col
            .empty_cards()
            .map_err(err)?
            .iter()
            .map(|n| n.empty_cards.len())
            .sum();
        w.clock.advance_ms(1_000);
        let removal = if fault == Fault::EmptyCardsIgnoreKeepNotes {
            w.col.remove_empty_cards(false, &w.clock)
        } else {
            w.col.remove_empty_cards(keep_notes, &w.clock)
        }
        .map_err(err)?;
        if removal.removed_cards != expected_cards.len()
            || removal.removed_notes != expected_notes.len()
        {
            return Err(ctx(&format!(
                "removed {} cards / {} notes, expected {} / {} (keep notes {keep_notes}, {reported} reported)",
                removal.removed_cards,
                removal.removed_notes,
                expected_cards.len(),
                expected_notes.len()
            )));
        }
        let graves: BTreeSet<(i64, i64)> = {
            let conn = w.col.anki_connection();
            let mut stmt = conn.prepare("SELECT oid, type FROM graves").map_err(err)?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(err)?
                .collect::<Result<_, _>>()
                .map_err(err)?
        };
        for (card, nid) in cards {
            let exists = w.col.get_card(card).map_err(err)?.is_some();
            if exists == expected_cards.contains(&card) {
                return Err(ctx(&format!("card {card} exists: {exists}")));
            }
            if !exists && !graves.contains(&(card, 0)) {
                return Err(ctx(&format!("removed card {card} left no grave")));
            }
            let note_exists = w.col.get_note(nid).map_err(err)?.is_some();
            if note_exists == expected_notes.contains(&nid) {
                return Err(ctx(&format!("note {nid} exists: {note_exists}")));
            }
            if !note_exists && !graves.contains(&(nid, 1)) {
                return Err(ctx(&format!("removed note {nid} left no grave")));
            }
        }
        // What stays empty is only the kept card of an all-empty note.
        for note in w.col.empty_cards().map_err(err)? {
            if !(keep_notes && note.card_count == 1 && note.will_delete_note()) {
                return Err(ctx(&format!("note {} still has empty cards", note.note_id)));
            }
        }
    }
    Ok(())
}

type CardMap = std::collections::BTreeMap<i64, (i64, i64)>;

/// Every card of the world's notes as id → (note, ordinal).
fn card_map(w: &World) -> Result<CardMap, String> {
    Ok(all_cards(w)?
        .into_iter()
        .map(|c| (c.id, (c.note_id, c.ord)))
        .collect())
}

fn scm(w: &World) -> Result<i64, String> {
    w.col
        .anki_connection()
        .query_row("SELECT scm FROM col WHERE id = 1", [], |r| r.get(0))
        .map_err(err)
}

/// Adds, edits and removes card types of "Two Way", checking each against the fields:
/// existing cards never move or vanish except the removed type's, which leave graves,
/// later types' cards move down one ordinal keeping their ids, and every note gets the
/// cards a new or edited type's front fills.
fn check_card_types(w: &mut World, seed: u64, fault: Fault) -> Result<(), String> {
    let ctx = |what: &str| format!("seed {seed} card types: {what}");
    let id = w.notetype.id;
    let spec = |name: &str, qfmt: &str| TemplateSpec {
        name: name.to_string(),
        qfmt: qfmt.to_string(),
        afmt: "{{Front}}".to_string(),
    };
    let filled = |s: &str| !s.replace("<br>", "").trim().is_empty();
    // A new type, then an edit that fills more notes: cards are only ever added.
    for (step, qfmt) in [(0, "{{Extra}}"), (1, "{{Back}}{{Extra}}")] {
        let before = card_map(w)?;
        w.clock.advance_ms(1_000);
        let edited = if step == 0 {
            w.col
                .add_card_template(id, &spec("Extra", qfmt), &w.clock, &mut w.rng)
        } else {
            w.col
                .update_card_template(id, 2, &spec("Extra", qfmt), &w.clock)
        }
        .map_err(err)?;
        if edited.templates.len() != 3 {
            return Err(ctx(&format!(
                "{} card types after step {step}",
                edited.templates.len()
            )));
        }
        let after = card_map(w)?;
        for (card, place) in &before {
            if after.get(card) != Some(place) {
                return Err(ctx(&format!(
                    "step {step} moved card {card}: {:?}",
                    after.get(card)
                )));
            }
        }
        for &nid in &w.note_ids {
            let Some(note) = w.col.get_note(nid).map_err(err)? else {
                continue;
            };
            let wants = if step == 0 {
                filled(&note.fields[2])
            } else {
                filled(&note.fields[1]) || filled(&note.fields[2])
            };
            let has = after.values().any(|&(n, ord)| n == nid && ord == 2);
            // Only a new or edited type adds; a card that exists already stays.
            if wants && !has || has && !wants && !before.values().any(|&(n, o)| n == nid && o == 2)
            {
                return Err(ctx(&format!(
                    "step {step}: note {nid} has the Extra card: {has}, fields fill it: {wants}"
                )));
            }
        }
    }
    // Removing a type: its cards go with graves; later cards move down, keeping ids.
    let before = card_map(w)?;
    let scm_before = scm(w)?;
    let removed_ord = w.rng.next_range_u64(3) as i64;
    w.clock.advance_ms(1_000);
    w.col
        .remove_card_template(id, removed_ord as u32, &w.clock)
        .map_err(err)?;
    if fault == Fault::TemplateRemovalSkipsShift {
        w.col
            .anki_connection()
            .execute(
                "UPDATE cards SET ord = ord + 1 WHERE id = (SELECT MIN(id) FROM cards WHERE ord >= ?1)",
                [removed_ord],
            )
            .map_err(err)?;
    }
    let after = card_map(w)?;
    let graves: BTreeSet<i64> = {
        let conn = w.col.anki_connection();
        let mut stmt = conn
            .prepare("SELECT oid FROM graves WHERE type = 0")
            .map_err(err)?;
        stmt.query_map([], |r| r.get(0))
            .map_err(err)?
            .collect::<Result<_, _>>()
            .map_err(err)?
    };
    for (card, &(nid, ord)) in &before {
        let expected = match ord.cmp(&removed_ord) {
            std::cmp::Ordering::Less => Some((nid, ord)),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some((nid, ord - 1)),
        };
        if after.get(card).copied() != expected {
            return Err(ctx(&format!(
                "removing ordinal {removed_ord}: card {card} at {:?}, expected {expected:?}",
                after.get(card)
            )));
        }
        if expected.is_none() && !graves.contains(card) {
            return Err(ctx(&format!("removed card {card} left no grave")));
        }
    }
    if after.len() != before.len() - before.values().filter(|p| p.1 == removed_ord).count() {
        return Err(ctx("removing a card type added cards"));
    }
    if scm(w)? <= scm_before {
        return Err(ctx("removing a card type kept the schema stamp"));
    }
    Ok(())
}

/// Moves a random subset of notes from "Two Way" to a new two-field notetype with
/// random field and card type maps, checking against the maps: notes take the new
/// notetype and the mapped fields, mapped cards move keeping their ids, unmapped ones
/// go with graves, the only new cards are those an unoccupied card type's front fills,
/// other notes are untouched, and the schema stamp moves.
fn check_change_notetype(w: &mut World, seed: u64, fault: Fault) -> Result<(), String> {
    let ctx = |what: &str| format!("seed {seed} change notetype: {what}");
    let old = w
        .col
        .get_notetype(w.notetype.id)
        .map_err(err)?
        .ok_or_else(|| ctx("Two Way is gone"))?;
    w.clock.advance_ms(1_000);
    let target = w
        .col
        .create_notetype(
            "Target",
            &["Word".to_string(), "Meaning".to_string()],
            &[
                TemplateSpec {
                    name: "Recall".to_string(),
                    qfmt: "{{Meaning}}".to_string(),
                    afmt: "{{Word}}".to_string(),
                },
                TemplateSpec {
                    name: "Recognize".to_string(),
                    qfmt: "{{Word}}".to_string(),
                    afmt: "{{Meaning}}".to_string(),
                },
            ],
            &w.clock,
        )
        .map_err(err)?;
    let mut live = Vec::new();
    for &nid in &w.note_ids {
        if let Some(note) = w.col.get_note(nid).map_err(err)? {
            live.push((nid, note.fields));
        }
    }
    let moved: BTreeSet<i64> = live
        .iter()
        .filter(|_| w.rng.next_range_u64(3) != 0)
        .map(|(nid, _)| *nid)
        .collect();
    let old_fields = old.fields.len() as u64;
    let fields: Vec<Option<u32>> = (0..2)
        .map(|_| {
            let k = w.rng.next_range_u64(old_fields + 1);
            (k < old_fields).then_some(k as u32)
        })
        .collect();
    let mut free: Vec<u32> = (0..old.templates.len() as u32).collect();
    let templates: Vec<Option<u32>> = (0..2)
        .map(|_| {
            if free.is_empty() || w.rng.next_range_u64(4) == 0 {
                None
            } else {
                Some(free.remove(w.rng.next_range_u64(free.len() as u64) as usize))
            }
        })
        .collect();
    let before = card_map(w)?;
    let scm_before = scm(w)?;
    let ids: Vec<i64> = moved.iter().copied().collect();
    let map = mata_core::NotetypeChangeMap {
        fields: fields.clone(),
        templates: Some(templates.clone()),
    };
    w.clock.advance_ms(1_000);
    w.col
        .change_notetype(&ids, old.id, target.id, &map, &w.clock)
        .map_err(|e| ctx(&e.to_string()))?;
    if fault == Fault::ChangeNotetypeSkipsMove {
        w.col
            .anki_connection()
            .execute(
                &format!(
                    "UPDATE cards SET ord = ord + 1 WHERE id = (SELECT MIN(id) FROM cards WHERE nid IN ({}))",
                    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
                ),
                [],
            )
            .map_err(err)?;
    }
    let after = card_map(w)?;
    let graves: BTreeSet<i64> = {
        let conn = w.col.anki_connection();
        let mut stmt = conn
            .prepare("SELECT oid FROM graves WHERE type = 0")
            .map_err(err)?;
        stmt.query_map([], |r| r.get(0))
            .map_err(err)?
            .collect::<Result<_, _>>()
            .map_err(err)?
    };
    let filled = |s: &str| !s.replace("<br>", "").trim().is_empty();
    for (card, &(nid, ord)) in &before {
        let expected = if !moved.contains(&nid) || ord >= old.templates.len() as i64 {
            Some((nid, ord))
        } else {
            templates
                .iter()
                .position(|from| *from == Some(ord as u32))
                .map(|to| (nid, to as i64))
        };
        if after.get(card).copied() != expected {
            return Err(ctx(&format!(
                "card {card} (note {nid}, ordinal {ord}) at {:?}, expected {expected:?}",
                after.get(card)
            )));
        }
        if expected.is_none() && !graves.contains(card) {
            return Err(ctx(&format!("removed card {card} left no grave")));
        }
    }
    for (nid, old_values) in &live {
        let note = w
            .col
            .get_note(*nid)
            .map_err(err)?
            .ok_or_else(|| ctx(&format!("note {nid} vanished")))?;
        if !moved.contains(nid) {
            if note.notetype_id != old.id || &note.fields != old_values {
                return Err(ctx(&format!("note {nid} changed but was not moved")));
            }
            continue;
        }
        let want: Vec<String> = fields
            .iter()
            .map(|from| from.map_or_else(String::new, |o| old_values[o as usize].clone()))
            .collect();
        if note.notetype_id != target.id || note.fields != want {
            return Err(ctx(&format!(
                "note {nid}: notetype {} fields {:?}, expected {} {want:?}",
                note.notetype_id, note.fields, target.id
            )));
        }
        // Recall asks Meaning, Recognize asks Word.
        let mut fronts = [filled(&want[1]), filled(&want[0])];
        // Upstream cardgen never leaves a note without cards: one that kept none and
        // fills no front gets its first card type's.
        let kept = before
            .keys()
            .any(|c| after.get(c).is_some_and(|p| p.0 == *nid));
        if !kept && fronts == [false, false] {
            fronts[0] = true;
        }
        for (card, &(n, ord)) in &after {
            if n != *nid || before.contains_key(card) {
                continue;
            }
            let occupied = before
                .iter()
                .any(|(c, _)| after.get(c) == Some(&(n, ord)) && c != card);
            if !(0..2).contains(&ord) || !fronts[ord as usize] || occupied {
                return Err(ctx(&format!(
                    "note {nid} gained card {card} at ordinal {ord}"
                )));
            }
        }
        for (ord, &wants) in fronts.iter().enumerate() {
            if wants && !after.values().any(|&p| p == (*nid, ord as i64)) {
                return Err(ctx(&format!(
                    "note {nid} has no card at filled ordinal {ord}"
                )));
            }
        }
    }
    if scm(w)? <= scm_before {
        return Err(ctx("changing notetype kept the schema stamp"));
    }
    Ok(())
}

fn check_seed(seed: u64, fault: Fault) -> Result<Vec<u8>, String> {
    let mut w = setup(seed)?;
    let count = 6 + w.rng.next_range_u64(8) as usize;
    add_notes(&mut w, count)?;
    check_search(&mut w, seed, fault)?;
    check_tags(&mut w, seed, fault)?;
    check_empty_cards(&mut w, seed, fault)?;
    check_card_types(&mut w, seed, fault)?;
    check_change_notetype(&mut w, seed, fault)?;
    export_sqlite_bytes(&w.col).map_err(err)
}

pub fn run_collection_maintenance(seed: u64) -> Result<(), String> {
    let a = check_seed(seed, Fault::None)?;
    let b = check_seed(seed, Fault::None)?;
    if a != b {
        return Err(format!(
            "seed {seed}: maintenance ops were not deterministic"
        ));
    }
    Ok(())
}

fn caught(fault: Fault, what: &str) -> Result<(), String> {
    if (0..16).any(|seed| check_seed(seed, fault).is_err()) {
        Ok(())
    } else {
        Err(format!("canary failed: {what} was not caught"))
    }
}

pub fn canary_maintenance_tag_rename_detected() -> Result<(), String> {
    caught(
        Fault::RenameMissesNote,
        "a tag rename leaving the old tag on a note",
    )
}

pub fn canary_maintenance_empty_cards_keep_notes_detected() -> Result<(), String> {
    caught(
        Fault::EmptyCardsIgnoreKeepNotes,
        "empty-card removal deleting notes it was told to keep",
    )
}

pub fn canary_maintenance_template_removal_detected() -> Result<(), String> {
    caught(
        Fault::TemplateRemovalSkipsShift,
        "a card type removal leaving a later card at its old ordinal",
    )
}

pub fn canary_maintenance_change_notetype_detected() -> Result<(), String> {
    caught(
        Fault::ChangeNotetypeSkipsMove,
        "a notetype change leaving a card at the wrong ordinal",
    )
}

pub fn canary_maintenance_sibling_search_detected() -> Result<(), String> {
    caught(
        Fault::SiblingSearchMatchesManual,
        "is:buried-sibling matching manual buries",
    )
}
