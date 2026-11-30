//! Three-way merges of notes and cards that two sides changed since they last agreed.
//!
//! Anki resolves such a pair by keeping the whole newer row and dropping the other.
//! Given the version both sides started from (the base, see [`super::history`]), most of
//! those pairs touched different parts of the row and merge without loss: different
//! fields, tags added on one side and removed on the other, a review on one device and a
//! flag on another. What genuinely collides is still decided newest-wins, as Anki does,
//! but the losing value is reported so it can be kept rather than destroyed.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use unicase::UniCase;

use crate::collection::CardRecord;

/// Which side of a merge a value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Local,
    Remote,
}

/// The parts of a note a merge decides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteContent {
    pub notetype_id: i64,
    pub fields: Vec<String>,
    pub tags: Vec<String>,
    pub mod_secs: i64,
}

/// A part of a note both sides changed to different values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoteConflictPart {
    Field {
        ord: usize,
    },
    /// Notetype or field count differ, so fields cannot be paired up: the whole note
    /// was decided at once.
    WholeNote,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteConflict {
    pub part: NoteConflictPart,
    pub kept: Side,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteMerge {
    pub merged: NoteContent,
    pub conflicts: Vec<NoteConflict>,
}

impl NoteMerge {
    /// The merge equals one side unchanged.
    pub fn equals(&self, side: &NoteContent) -> bool {
        self.merged.notetype_id == side.notetype_id
            && self.merged.fields == side.fields
            && tags_equal(&self.merged.tags, &side.tags)
    }
}

/// Newest-wins between the two sides, the remote side on a tie (as Anki's sync applies
/// an incoming row unless the local one is strictly newer).
fn newer(local_mod: i64, remote_mod: i64) -> Side {
    if local_mod > remote_mod {
        Side::Local
    } else {
        Side::Remote
    }
}

/// Merges `local` and `remote`, both changed from `base`. Without a base (the note was
/// added on both sides, or the base was pruned) every difference is a conflict.
pub fn merge_note(
    base: Option<&NoteContent>,
    local: &NoteContent,
    remote: &NoteContent,
) -> NoteMerge {
    let winner = newer(local.mod_secs, remote.mod_secs);
    let mod_secs = local.mod_secs.max(remote.mod_secs);
    let shape_matches = |a: &NoteContent, b: &NoteContent| {
        a.notetype_id == b.notetype_id && a.fields.len() == b.fields.len()
    };
    let base = base.filter(|b| shape_matches(b, local) && shape_matches(b, remote));
    let Some(base) = base else {
        let (kept, other) = match winner {
            Side::Local => (local, remote),
            Side::Remote => (remote, local),
        };
        let identical = kept.notetype_id == other.notetype_id && kept.fields == other.fields;
        let conflicts = if !shape_matches(local, remote) {
            vec![NoteConflict {
                part: NoteConflictPart::WholeNote,
                kept: winner,
            }]
        } else if identical {
            Vec::new()
        } else {
            (0..kept.fields.len())
                .filter(|&ord| kept.fields[ord] != other.fields[ord])
                .map(|ord| NoteConflict {
                    part: NoteConflictPart::Field { ord },
                    kept: winner,
                })
                .collect()
        };
        let tags = if shape_matches(local, remote) {
            merge_tags(None, &local.tags, &remote.tags)
        } else {
            kept.tags.clone()
        };
        return NoteMerge {
            merged: NoteContent {
                notetype_id: kept.notetype_id,
                fields: kept.fields.clone(),
                tags,
                mod_secs,
            },
            conflicts,
        };
    };

    let mut conflicts = Vec::new();
    let fields = (0..base.fields.len())
        .map(|ord| {
            let (b, l, r) = (&base.fields[ord], &local.fields[ord], &remote.fields[ord]);
            if l == r || r == b {
                l.clone()
            } else if l == b {
                r.clone()
            } else {
                conflicts.push(NoteConflict {
                    part: NoteConflictPart::Field { ord },
                    kept: winner,
                });
                match winner {
                    Side::Local => l.clone(),
                    Side::Remote => r.clone(),
                }
            }
        })
        .collect();
    NoteMerge {
        merged: NoteContent {
            notetype_id: base.notetype_id,
            fields,
            tags: merge_tags(Some(&base.tags), &local.tags, &remote.tags),
            mod_secs,
        },
        conflicts,
    }
}

fn tag_key(tag: &str) -> UniCase<&str> {
    UniCase::new(tag)
}

pub(crate) fn tags_equal(a: &[String], b: &[String]) -> bool {
    let a: BTreeMap<_, _> = a.iter().map(|t| (tag_key(t), ())).collect();
    let b: BTreeMap<_, _> = b.iter().map(|t| (tag_key(t), ())).collect();
    a.len() == b.len() && a.keys().zip(b.keys()).all(|(x, y)| x == y)
}

/// Tags merge as sets, compared case-insensitively as Anki compares them. A tag is kept
/// if both sides have it, or one side added it; removing a tag on either side removes
/// it. Without a base, the union is kept: a tag can only be added, never lost.
pub fn merge_tags(base: Option<&[String]>, local: &[String], remote: &[String]) -> Vec<String> {
    let in_set = |set: &[String], tag: &str| set.iter().any(|t| tag_key(t) == tag_key(tag));
    // Local spelling first: `BTreeMap` keyed case-insensitively keeps the first insert.
    let mut out: BTreeMap<UniCase<String>, String> = BTreeMap::new();
    for tag in local.iter().chain(remote.iter()) {
        let in_local = in_set(local, tag);
        let in_remote = in_set(remote, tag);
        let keep = match base {
            None => true,
            Some(base) if in_set(base, tag) => in_local && in_remote,
            Some(_) => true,
        };
        if keep && (in_local || in_remote) {
            out.entry(UniCase::new(tag.clone()))
                .or_insert_with(|| tag.clone());
        }
    }
    out.into_values().collect()
}

/// Card parts that change independently: answering a card changes `Schedule`, moving
/// it `Deck`, suspending or burying `Override`, flagging `Flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CardPart {
    Schedule,
    Deck,
    Override,
    Flags,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardConflict {
    pub part: CardPart,
    pub kept: Side,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardMerge {
    pub merged: CardRecord,
    pub conflicts: Vec<CardConflict>,
}

/// `queue` values below zero (suspended, buried) override the queue the schedule implies.
fn queue_override(card: &CardRecord) -> Option<i64> {
    (card.queue < 0).then_some(card.queue)
}

/// The queue a card's schedule implies once no override applies. Anki stores only the
/// effective queue, so for an overridden card it is recovered from the card type, as
/// upstream's unsuspend/unbury does (`restore_queue_after_bury_or_suspend`).
fn scheduled_queue(card: &CardRecord) -> i64 {
    if card.queue >= 0 {
        return card.queue;
    }
    match card.card_type {
        // Relearning cards sit in the learning queue.
        3 => 1,
        other => other,
    }
}

#[derive(PartialEq, Eq)]
struct Schedule {
    card_type: i64,
    queue: i64,
    due: i64,
    ivl: i64,
    factor: i64,
    reps: i64,
    lapses: i64,
    left: i64,
    odue: i64,
    odid: i64,
    data: String,
    /// While a card is in a filtered deck, `did` is that deck: part of the schedule.
    filtered_did: Option<i64>,
}

fn schedule(card: &CardRecord) -> Schedule {
    Schedule {
        card_type: card.card_type,
        queue: scheduled_queue(card),
        due: card.due,
        ivl: card.ivl,
        factor: card.factor,
        reps: card.reps,
        lapses: card.lapses,
        left: card.left,
        odue: card.odue,
        odid: card.odid,
        data: card.data.clone(),
        filtered_did: (card.odid != 0).then_some(card.deck_id),
    }
}

/// The home deck: `did` normally, `odid` while in a filtered deck.
fn home_deck(card: &CardRecord) -> i64 {
    if card.odid != 0 {
        card.odid
    } else {
        card.deck_id
    }
}

/// Merges a card both sides changed since `base`. The review log is merged separately
/// (it only grows), so a schedule conflict loses no answer, only the losing side's view
/// of the card's next due date.
pub fn merge_card(base: Option<&CardRecord>, local: &CardRecord, remote: &CardRecord) -> CardMerge {
    let winner = newer(local.mod_secs, remote.mod_secs);
    let mut conflicts = Vec::new();
    let mut pick = |part: CardPart, changed_l: bool, changed_r: bool, equal: bool| -> Side {
        match (changed_l, changed_r) {
            (true, false) => Side::Local,
            (false, true) => Side::Remote,
            _ if equal => winner,
            (false, false) => winner,
            (true, true) => {
                conflicts.push(CardConflict { part, kept: winner });
                winner
            }
        }
    };
    let changed = |f: &dyn Fn(&CardRecord) -> bool| match base {
        Some(_) => f(local),
        None => true,
    };
    let changed_r = |f: &dyn Fn(&CardRecord) -> bool| match base {
        Some(_) => f(remote),
        None => true,
    };

    let base_sched = base.map(schedule);
    let (ls, rs) = (schedule(local), schedule(remote));
    let sched_side = pick(
        CardPart::Schedule,
        changed(&|c| base_sched.as_ref() != Some(&schedule(c))),
        changed_r(&|c| base_sched.as_ref() != Some(&schedule(c))),
        ls == rs,
    );
    let deck_side = pick(
        CardPart::Deck,
        changed(&|c| base.map(home_deck) != Some(home_deck(c))),
        changed_r(&|c| base.map(home_deck) != Some(home_deck(c))),
        home_deck(local) == home_deck(remote),
    );
    let override_side = pick(
        CardPart::Override,
        changed(&|c| base.map(queue_override) != Some(queue_override(c))),
        changed_r(&|c| base.map(queue_override) != Some(queue_override(c))),
        queue_override(local) == queue_override(remote),
    );
    let flags_side = pick(
        CardPart::Flags,
        changed(&|c| base.map(|b| b.flags) != Some(c.flags)),
        changed_r(&|c| base.map(|b| b.flags) != Some(c.flags)),
        local.flags == remote.flags,
    );
    let side = |s: Side| match s {
        Side::Local => local,
        Side::Remote => remote,
    };

    let sched = side(sched_side);
    let mut merged = sched.clone();
    merged.mod_secs = local.mod_secs.max(remote.mod_secs);
    merged.usn = -1;
    merged.queue = queue_override(side(override_side)).unwrap_or_else(|| scheduled_queue(sched));
    merged.flags = side(flags_side).flags;
    let home = home_deck(side(deck_side));
    if merged.odid != 0 {
        merged.odid = home;
    } else {
        merged.deck_id = home;
    }
    conflicts.sort_by_key(|c| c.part);
    CardMerge { merged, conflicts }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(fields: &[&str], tags: &[&str], mod_secs: i64) -> NoteContent {
        NoteContent {
            notetype_id: 1,
            fields: fields.iter().map(|s| s.to_string()).collect(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            mod_secs,
        }
    }

    #[test]
    fn different_fields_merge_without_conflict() {
        let base = note(&["a", "b"], &[], 1);
        let local = note(&["A", "b"], &[], 3);
        let remote = note(&["a", "B"], &[], 2);
        let m = merge_note(Some(&base), &local, &remote);
        assert_eq!(m.merged.fields, vec!["A", "B"]);
        assert!(m.conflicts.is_empty());
        assert_eq!(m.merged.mod_secs, 3);
    }

    #[test]
    fn same_field_collision_keeps_newer_and_reports_it() {
        let base = note(&["a"], &[], 1);
        let local = note(&["local"], &[], 2);
        let remote = note(&["remote"], &[], 5);
        let m = merge_note(Some(&base), &local, &remote);
        assert_eq!(m.merged.fields, vec!["remote"]);
        assert_eq!(
            m.conflicts,
            vec![NoteConflict {
                part: NoteConflictPart::Field { ord: 0 },
                kept: Side::Remote
            }]
        );
    }

    #[test]
    fn tie_goes_to_remote_like_anki() {
        let base = note(&["a"], &[], 1);
        let m = merge_note(Some(&base), &note(&["l"], &[], 4), &note(&["r"], &[], 4));
        assert_eq!(m.merged.fields, vec!["r"]);
    }

    #[test]
    fn identical_changes_are_not_conflicts() {
        let base = note(&["a"], &[], 1);
        let m = merge_note(Some(&base), &note(&["x"], &[], 4), &note(&["x"], &[], 2));
        assert!(m.conflicts.is_empty());
    }

    #[test]
    fn tags_merge_as_sets_case_insensitively() {
        let base = ["keep", "drop_local", "drop_remote"].map(String::from);
        let local = ["Keep", "drop_remote", "new_local"].map(String::from);
        let remote = ["keep", "drop_local", "new_remote"].map(String::from);
        let merged = merge_tags(Some(&base), &local, &remote);
        assert_eq!(merged, vec!["Keep", "new_local", "new_remote"]);
    }

    #[test]
    fn without_base_tags_union_and_fields_conflict() {
        let m = merge_note(
            None,
            &note(&["l", "same"], &["a"], 9),
            &note(&["r", "same"], &["b"], 1),
        );
        assert_eq!(m.merged.fields, vec!["l", "same"]);
        assert_eq!(m.merged.tags, vec!["a", "b"]);
        assert_eq!(
            m.conflicts,
            vec![NoteConflict {
                part: NoteConflictPart::Field { ord: 0 },
                kept: Side::Local
            }]
        );
    }

    #[test]
    fn notetype_change_is_decided_whole() {
        let base = note(&["a"], &[], 1);
        let mut remote = note(&["a", "extra"], &[], 5);
        remote.notetype_id = 2;
        let m = merge_note(Some(&base), &note(&["edited"], &[], 3), &remote);
        assert_eq!(m.merged.notetype_id, 2);
        assert_eq!(
            m.conflicts,
            vec![NoteConflict {
                part: NoteConflictPart::WholeNote,
                kept: Side::Remote
            }]
        );
    }

    fn card(mod_secs: i64) -> CardRecord {
        CardRecord {
            id: 1,
            note_id: 1,
            deck_id: 10,
            ord: 0,
            mod_secs,
            usn: 5,
            card_type: 2,
            queue: 2,
            due: 100,
            ivl: 10,
            factor: 2500,
            reps: 5,
            lapses: 0,
            left: 0,
            odue: 0,
            odid: 0,
            flags: 0,
            data: String::new(),
        }
    }

    #[test]
    fn review_and_flag_and_move_merge() {
        let base = card(1);
        let mut local = card(5);
        local.due = 130;
        local.ivl = 30;
        local.reps = 6;
        let mut remote = card(9);
        remote.flags = 3;
        remote.deck_id = 11;
        remote.queue = -1;
        let m = merge_card(Some(&base), &local, &remote);
        assert!(m.conflicts.is_empty(), "{:?}", m.conflicts);
        assert_eq!((m.merged.due, m.merged.ivl, m.merged.reps), (130, 30, 6));
        assert_eq!(
            (m.merged.flags, m.merged.deck_id, m.merged.queue),
            (3, 11, -1)
        );
        assert_eq!((m.merged.mod_secs, m.merged.usn), (9, -1));
    }

    #[test]
    fn unsuspend_restores_queue_from_merged_schedule() {
        let mut base = card(1);
        base.queue = -1;
        let mut local = base.clone();
        local.queue = 2;
        local.mod_secs = 3;
        let mut remote = base.clone();
        remote.card_type = 3;
        remote.due = 7;
        remote.mod_secs = 4;
        let m = merge_card(Some(&base), &local, &remote);
        assert!(m.conflicts.is_empty());
        assert_eq!(
            (m.merged.card_type, m.merged.queue, m.merged.due),
            (3, 1, 7)
        );
    }

    #[test]
    fn two_reviews_conflict_on_schedule() {
        let base = card(1);
        let mut local = card(5);
        local.due = 120;
        let mut remote = card(4);
        remote.due = 140;
        let m = merge_card(Some(&base), &local, &remote);
        assert_eq!(m.merged.due, 120);
        assert_eq!(
            m.conflicts,
            vec![CardConflict {
                part: CardPart::Schedule,
                kept: Side::Local
            }]
        );
    }
}
