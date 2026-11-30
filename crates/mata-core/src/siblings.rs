//! Which of a study day's cards bury their siblings, as upstream's v3 queue builder and
//! answering decide it (rslib `scheduler/queue/builder`, `answering` `bury_siblings`),
//! with siblings being cards of one note or of notes linked as
//! [`LinkKind::Sibling`](crate::format::links::LinkKind::Sibling).
//!
//! Upstream writes a bury when a card is answered; Mata derives the same outcome from
//! today's answers instead, so an undo (which drops the revlog row) unburies too and no
//! card row changes that an Anki client would then sync.

use std::collections::{BTreeMap, BTreeSet};

use crate::format::links::StudyLinks;

/// A deck preset's bury options (`DeckConfigProto` `bury_new`, `bury_reviews`,
/// `bury_interday_learning`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuryMode {
    pub new: bool,
    pub reviews: bool,
    pub interday_learning: bool,
}

impl BuryMode {
    fn union(self, other: BuryMode) -> BuryMode {
        BuryMode {
            new: self.new || other.new,
            reviews: self.reviews || other.reviews,
            interday_learning: self.interday_learning || other.interday_learning,
        }
    }
}

/// What a card is in today's queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StudyKind {
    /// Answered earlier today; buries as if it were just answered.
    AnsweredToday,
    /// Never buried: upstream shows a step that is due regardless of siblings.
    IntradayLearning,
    InterdayLearning,
    Review,
    New,
}

#[derive(Debug, Clone, Default)]
struct Seen {
    /// Union of the presets of the cards that showed, as upstream merges them.
    mode: BuryMode,
    cards: BTreeSet<i64>,
}

/// Feed cards in queue order: ask [`SiblingBury::allows`], and [`SiblingBury::record`] the
/// ones that made it into the queue.
#[derive(Debug, Clone)]
pub struct SiblingBury {
    links: StudyLinks,
    seen: BTreeMap<i64, Seen>,
}

impl SiblingBury {
    pub fn new(links: StudyLinks) -> Self {
        Self {
            links,
            seen: BTreeMap::new(),
        }
    }

    /// Whether a card of `note_id` shows given the siblings already seen. A card never
    /// buries itself: a review answered today may be due again.
    pub fn allows(&self, card_id: i64, note_id: i64, kind: StudyKind) -> bool {
        let Some(seen) = self.seen.get(&self.links.sibling_group(note_id)) else {
            return true;
        };
        if seen.cards.iter().all(|&card| card == card_id) {
            return true;
        }
        match kind {
            StudyKind::AnsweredToday | StudyKind::IntradayLearning => true,
            StudyKind::InterdayLearning => !seen.mode.interday_learning,
            StudyKind::Review => !seen.mode.reviews,
            StudyKind::New => !seen.mode.new,
        }
    }

    /// Notes the card's siblings as seen, with its preset's options.
    pub fn record(&mut self, card_id: i64, note_id: i64, mode: BuryMode) {
        let seen = self
            .seen
            .entry(self.links.sibling_group(note_id))
            .or_default();
        seen.mode = seen.mode.union(mode);
        seen.cards.insert(card_id);
    }

    /// See [`StudyLinks::introduces`].
    pub fn introduces(&self, note_id: i64) -> bool {
        self.links.introduces(note_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{Collection, NewNote, TemplateSpec};
    use crate::error::MataResult;
    use crate::format::links::LinkKind;
    use crate::platform::{DeterministicClock, DeterministicRng};

    const ALL: BuryMode = BuryMode {
        new: true,
        reviews: true,
        interday_learning: true,
    };

    #[test]
    fn same_note_siblings_follow_the_preset() {
        let mut bury = SiblingBury::new(StudyLinks::default());
        assert!(bury.allows(1, 10, StudyKind::Review));
        bury.record(
            1,
            10,
            BuryMode {
                new: true,
                ..BuryMode::default()
            },
        );
        assert!(
            bury.allows(1, 10, StudyKind::Review),
            "a card never buries itself"
        );
        assert!(bury.allows(2, 10, StudyKind::Review));
        assert!(!bury.allows(2, 10, StudyKind::New));
        assert!(bury.allows(2, 10, StudyKind::IntradayLearning));
        assert!(
            bury.allows(3, 11, StudyKind::New),
            "other notes are not siblings"
        );
        // Options merge across the cards seen, as upstream's do.
        bury.record(
            4,
            10,
            BuryMode {
                reviews: true,
                ..BuryMode::default()
            },
        );
        assert!(!bury.allows(2, 10, StudyKind::Review));
        assert!(bury.allows(2, 10, StudyKind::InterdayLearning));
        let off = SiblingBury::new(StudyLinks::default());
        assert!(off.allows(2, 10, StudyKind::New));
    }

    #[test]
    fn linked_siblings_bury_each_other() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(3);
        let mut col = Collection::open_in_memory(&clock)?;
        let notetype = col
            .create_notetype(
                "N",
                &["F".to_string()],
                &[TemplateSpec {
                    name: "C".into(),
                    qfmt: "{{F}}".into(),
                    afmt: "x".into(),
                }],
                &clock,
            )?
            .id;
        let mut notes = Vec::new();
        for front in ["a", "b", "c"] {
            let fields = vec![front.to_string()];
            let new = NewNote {
                deck_id: 1,
                notetype_id: notetype,
                fields: &fields,
                tags: &[],
                allow_duplicate: false,
            };
            notes.push(col.add_note(&new, &clock, &mut rng)?.0.id);
        }
        col.link_notes(notes[0], notes[1], LinkKind::Sibling, &clock)?;
        col.link_notes(notes[2], notes[0], LinkKind::Reference, &clock)?;
        let mut bury = SiblingBury::new(col.study_links()?);
        bury.record(100, notes[1], ALL);
        assert!(!bury.allows(101, notes[0], StudyKind::New));
        assert!(
            bury.allows(102, notes[2], StudyKind::New),
            "references are not siblings"
        );
        Ok(())
    }
}
