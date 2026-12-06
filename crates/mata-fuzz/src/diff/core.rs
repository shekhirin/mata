//! Collection-level differentials: the same operation sequence applied by Mata and by
//! upstream Anki must leave identical canonical collections and accept/reject the same
//! operations.

use mata_core::{
    CardFlag, Collection, DeterministicClock, DeterministicRng, NewNote, TemplateSpec,
};
use serde_json::{Value, json};

use crate::harness::{SuiteResult, pick};
use crate::oracle::canon::{self, Divergences, Guids, Kind, Symbols};
use crate::oracle::{OracleEnv, Pylib};

const BASE_MS: i64 = 1_700_000_000_000;
const STEP_MS: i64 = 1_000;
pub const SEEDS: u64 = 8;
/// More seeds than the other suites: with one op kind in eighteen per step, eight seeds
/// leave rare ops (an empty tag name, a card type map) unexercised.
const OPS_SEEDS: u64 = 32;
const OPS_PER_SEED: usize = 80;

/// Decks, including names upstream normalizes (case, whitespace, empty segments).
const DECK_NAMES: &[&str] = &[
    "Default",
    "Japanese",
    "Japanese::Vocab",
    "japanese::vocab",
    "Japanese::Vocab::N5",
    "  Spaced  ",
    "A::::B",
    "日本語::単語",
    "Emoji 🙂",
    "x::",
];
const FIELD_TEXTS: &[&str] = &[
    "",
    "plain",
    "日本[にほん]",
    "<b>bold</b> &amp; <i>it</i>",
    "  padded  ",
    "{{c1::東京}} is {{c2::big::size}}",
    "{{c1::a}}{{c1::b}} {{c3::c}}",
    "<img src=\"a.png\"> [sound:b.mp3]",
    "line<br>break",
    "&nbsp;nbsp&nbsp;",
    "🙂 emoji",
    "123",
    "ÅNGSTRÖM café",
];
const TAGS: &[&str] = &[
    "vocab", "Vocab", "a::b", "a::B", "日本", "x_y", "leech", "marked",
];
/// Tag manager names: existing tags in other cases, parents, merges onto existing tags,
/// and names upstream normalizes or rejects.
const TAG_RENAMES: &[&str] = &[
    "vocab",
    "VOCAB",
    "a",
    "A::b",
    "a::b::c",
    "日本::語",
    "marked",
    " leech ",
    "x::::y",
    "new",
    "two words",
    "",
];

struct Side {
    notes: Vec<Option<i64>>,
}

struct Pair<'a> {
    col: Collection,
    clock: DeterministicClock,
    rng: DeterministicRng,
    up: &'a mut Pylib,
    mata: Side,
    upstream: Side,
    msyms: Symbols,
    usyms: Symbols,
    failures: Vec<String>,
    /// Cards the last `CardState` op changed on Mata's side.
    changed: Option<usize>,
    accepted: u64,
    rejected: u64,
}

#[derive(Debug, Clone)]
enum Op {
    AddDeck(String),
    AddNotetype {
        name: String,
        fields: Vec<String>,
        templates: Vec<(String, String, String)>,
    },
    AddNote {
        notetype: String,
        deck: String,
        fields: Vec<String>,
        tags: Vec<String>,
    },
    UpdateNote {
        note: usize,
        fields: Vec<String>,
    },
    DeleteNotes(Vec<usize>),
    AddTags(Vec<usize>, Vec<String>),
    RemoveTags(Vec<usize>, Vec<String>),
    /// The tag manager's collection-wide ops (upstream `rename_tags`, `remove_tags`,
    /// `clear_unused_tags`); each answers how many notes or tags changed.
    RenameTag {
        old: String,
        new: String,
    },
    DeleteTags(Vec<String>),
    ClearUnusedTags,
    /// Tools ▸ Empty Cards as aqt runs it; answers how many cards it removed.
    RemoveEmptyCards {
        keep_notes: bool,
    },
    /// Decks are named rather than indexed: both sides resolve the name when the op runs,
    /// so a deck an earlier rename or removal moved away is missing on both.
    RenameDeck {
        deck: String,
        name: String,
    },
    ReparentDecks {
        decks: Vec<String>,
        parent: Option<String>,
    },
    RemoveDecks(Vec<String>),
    /// Cards are named by note index and template ordinal, which both sides resolve when
    /// the op runs; an ordinal the note has no card for names nothing on either side.
    CardState {
        cards: Vec<(usize, i64)>,
        change: CardChange,
    },
    /// The card template & styling editor and the notetype manager. Notetypes are named
    /// like decks; new names never clash, because a clash takes a random suffix.
    RenameNotetype {
        notetype: String,
        name: String,
    },
    CloneNotetype {
        notetype: String,
        name: String,
    },
    DeleteNotetype(String),
    SetCss {
        notetype: String,
        css: String,
    },
    AddTemplate {
        notetype: String,
        template: (String, String, String),
    },
    UpdateTemplate {
        notetype: String,
        ord: u32,
        template: (String, String, String),
    },
    RemoveTemplate {
        notetype: String,
        ord: u32,
    },
    /// Browse ▸ Change Note Type. Maps left `None` take upstream's default
    /// (`change_notetype_info`); a given card type map never names an old card type
    /// twice, which Mata rejects where upstream writes two cards to one ordinal.
    ChangeNotetype {
        notes: Vec<usize>,
        old: String,
        new: String,
        fields: Option<Vec<Option<u32>>>,
        templates: Option<Vec<Option<u32>>>,
    },
}

impl Op {
    /// Ops after which a note may have gained cards, or kept cards at other ordinals.
    fn reshapes_cards(&self) -> bool {
        matches!(
            self,
            Op::AddTemplate { .. }
                | Op::UpdateTemplate { .. }
                | Op::RemoveTemplate { .. }
                | Op::ChangeNotetype { .. }
        )
    }
}

/// Template sides built from a notetype's fields: valid ones, ones only a cloze notetype
/// takes, and ones both sides must reject (no field, unknown field, bad syntax).
fn template_side(rng: &mut DeterministicRng, fields: &[String]) -> String {
    let f = |rng: &mut DeterministicRng| fields[pick(rng, fields.len())].clone();
    match pick(rng, 10) {
        0 => "no fields".to_string(),
        1 => "{{Nope}}".to_string(),
        2 => format!("{{{{#{0}}}}}x", f(rng)),
        3 => format!("{{{{cloze:{}}}}}", f(rng)),
        4 => format!("{{{{#{0}}}}}{{{{{1}}}}}{{{{/{0}}}}}", f(rng), f(rng)),
        5 => format!("{{{{FrontSide}}}}<hr id=answer>{{{{{}}}}}", f(rng)),
        6 => format!("{{{{^{0}}}}}{{{{Tags}}}}{{{{/{0}}}}}", f(rng)),
        _ => format!("{{{{{}}}}}", f(rng)),
    }
}

#[derive(Debug, Clone, Copy)]
enum CardChange {
    Suspend,
    Bury,
    Restore,
    Flag(CardFlag),
}

fn some(rng: &mut DeterministicRng, from: &[&str], max: usize) -> Vec<String> {
    (0..1 + pick(rng, max))
        .map(|_| from[pick(rng, from.len())].to_string())
        .collect()
}

impl Pair<'_> {
    fn notetypes(&self) -> Vec<(String, usize)> {
        self.col
            .list_notetypes()
            .unwrap_or_default()
            .into_iter()
            .map(|n| (n.name, n.fields.len()))
            .collect()
    }

    fn generate(&mut self, seed_rng: &mut DeterministicRng, step: usize) -> Op {
        let notes = self.mata.notes.len();
        // Distinct ids: upstream's bulk tag ops fail on a repeated id (a UNIQUE
        // constraint in its temporary search table), which no caller relies on.
        let pick_notes = |rng: &mut DeterministicRng| -> Vec<usize> {
            let set: std::collections::BTreeSet<usize> = (0..1 + pick(rng, 3))
                .map(|_| pick(rng, notes.max(1)))
                .collect();
            set.into_iter().collect()
        };
        match pick(seed_rng, 18) {
            0 => Op::AddDeck(DECK_NAMES[pick(seed_rng, DECK_NAMES.len())].to_string()),
            1 if step % 7 == 1 => {
                let n = 1 + pick(seed_rng, 3);
                let fields: Vec<String> = (0..n).map(|i| format!("F{i}")).collect();
                let t = 1 + pick(seed_rng, 2);
                Op::AddNotetype {
                    name: format!("Custom {step}"),
                    templates: (0..t)
                        .map(|i| {
                            (
                                format!("Card {}", i + 1),
                                format!("{{{{F{}}}}}", i % n),
                                "{{FrontSide}}<hr id=answer>{{F0}}".to_string(),
                            )
                        })
                        .collect(),
                    fields,
                }
            }
            1..=5 => {
                let types = self.notetypes();
                let (notetype, n) = types[pick(seed_rng, types.len())].clone();
                Op::AddNote {
                    notetype,
                    deck: DECK_NAMES[pick(seed_rng, DECK_NAMES.len())].to_string(),
                    fields: (0..n)
                        .map(|_| FIELD_TEXTS[pick(seed_rng, FIELD_TEXTS.len())].to_string())
                        .collect(),
                    tags: some(seed_rng, TAGS, 3),
                }
            }
            6 if notes > 0 => {
                let note = pick(seed_rng, notes);
                let n = 2 + pick(seed_rng, 2);
                Op::UpdateNote {
                    note,
                    fields: (0..n)
                        .map(|_| FIELD_TEXTS[pick(seed_rng, FIELD_TEXTS.len())].to_string())
                        .collect(),
                }
            }
            7 if notes > 0 => Op::DeleteNotes(pick_notes(seed_rng)),
            8 if notes > 0 => Op::AddTags(pick_notes(seed_rng), some(seed_rng, TAGS, 2)),
            9 if notes > 0 => Op::RemoveTags(pick_notes(seed_rng), some(seed_rng, TAGS, 2)),
            10 => {
                // Mostly decks that exist (as Mata names them now), so the edits land
                // instead of both sides rejecting an unknown name.
                let existing: Vec<String> = self
                    .col
                    .list_decks()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|d| d.name)
                    .collect();
                let deck = |rng: &mut DeterministicRng| -> String {
                    if existing.is_empty() || pick(rng, 4) == 0 {
                        DECK_NAMES[pick(rng, DECK_NAMES.len())].to_string()
                    } else {
                        existing[pick(rng, existing.len())].clone()
                    }
                };
                let decks = |rng: &mut DeterministicRng| -> Vec<String> {
                    (0..1 + pick(rng, 2)).map(|_| deck(rng)).collect()
                };
                match pick(seed_rng, 3) {
                    0 => Op::RenameDeck {
                        deck: deck(seed_rng),
                        name: if pick(seed_rng, 2) == 0 {
                            DECK_NAMES[pick(seed_rng, DECK_NAMES.len())].to_string()
                        } else {
                            format!("{}::Sub", deck(seed_rng))
                        },
                    },
                    1 => Op::ReparentDecks {
                        decks: decks(seed_rng),
                        parent: (pick(seed_rng, 4) != 0).then(|| deck(seed_rng)),
                    },
                    _ => Op::RemoveDecks(decks(seed_rng)),
                }
            }
            // Weighted so suspend, bury and restore meet the same card within a seed.
            11..=13 if notes > 0 => {
                // Mostly cards that exist, so the changes land and repeat on one card;
                // sometimes an ordinal its note lacks or a note since deleted.
                let live: Vec<(usize, i64)> = self
                    .mata
                    .notes
                    .iter()
                    .enumerate()
                    .filter_map(|(k, id)| Some((k, (*id)?)))
                    .flat_map(|(k, id)| {
                        let cards = self.col.list_cards_for_note(id).unwrap_or_default();
                        cards.into_iter().map(move |c| (k, c.ord))
                    })
                    .collect();
                let cards: std::collections::BTreeSet<(usize, i64)> = (0..1 + pick(seed_rng, 3))
                    .map(|_| {
                        if live.is_empty() || pick(seed_rng, 5) == 0 {
                            (pick(seed_rng, notes), pick(seed_rng, 3) as i64)
                        } else {
                            live[pick(seed_rng, live.len())]
                        }
                    })
                    .collect();
                let change = match pick(seed_rng, 4) {
                    0 => CardChange::Suspend,
                    1 => CardChange::Bury,
                    2 => CardChange::Restore,
                    _ => CardChange::Flag(CardFlag::ALL[pick(seed_rng, CardFlag::ALL.len())]),
                };
                Op::CardState {
                    cards: cards.into_iter().collect(),
                    change,
                }
            }
            14 => match pick(seed_rng, 4) {
                0 => Op::RenameTag {
                    old: TAG_RENAMES[pick(seed_rng, TAG_RENAMES.len())].to_string(),
                    new: TAG_RENAMES[pick(seed_rng, TAG_RENAMES.len())].to_string(),
                },
                1 => Op::DeleteTags(some(seed_rng, TAG_RENAMES, 2)),
                2 => Op::RemoveEmptyCards {
                    keep_notes: pick(seed_rng, 2) == 0,
                },
                _ => Op::ClearUnusedTags,
            },
            15 | 16 => {
                let types = self.col.list_notetypes().unwrap_or_default();
                let nt = &types[pick(seed_rng, types.len())];
                let notetype = if pick(seed_rng, 12) == 0 {
                    format!("Missing {step}")
                } else {
                    nt.name.clone()
                };
                let tmpl = |rng: &mut DeterministicRng, name: String| {
                    (
                        name,
                        template_side(rng, &nt.fields),
                        template_side(rng, &nt.fields),
                    )
                };
                let ord = |rng: &mut DeterministicRng| pick(rng, nt.templates.len() + 1) as u32;
                match pick(seed_rng, 9) {
                    0 => Op::RenameNotetype {
                        notetype,
                        name: format!("Renamed {step}"),
                    },
                    1 => Op::CloneNotetype {
                        notetype,
                        name: format!("Clone {step}"),
                    },
                    // Mata keeps the last notetype where upstream re-adds a stock one.
                    2 if types.len() > 1 => Op::DeleteNotetype(notetype),
                    3 => Op::SetCss {
                        notetype,
                        css: format!(".card {{ color: #{step:06x}; }}"),
                    },
                    4 | 5 => Op::AddTemplate {
                        notetype,
                        template: tmpl(seed_rng, format!("Card {step}")),
                    },
                    6 => Op::RemoveTemplate {
                        notetype,
                        ord: ord(seed_rng),
                    },
                    _ => {
                        let ord = ord(seed_rng);
                        let name = nt
                            .templates
                            .get(ord as usize)
                            .map_or_else(|| format!("Card {step}"), |t| t.name.clone());
                        Op::UpdateTemplate {
                            notetype,
                            ord,
                            template: tmpl(seed_rng, name),
                        }
                    }
                }
            }
            17 => self
                .change_notetype_op(seed_rng)
                .unwrap_or_else(|| Op::AddDeck(DECK_NAMES[0].to_string())),
            _ => Op::AddDeck(DECK_NAMES[pick(seed_rng, DECK_NAMES.len())].to_string()),
        }
    }

    /// Notes of one notetype (the notetype of a random live note) to another notetype.
    fn change_notetype_op(&self, rng: &mut DeterministicRng) -> Option<Op> {
        let live: Vec<(usize, i64)> = self
            .mata
            .notes
            .iter()
            .enumerate()
            .filter_map(|(k, id)| Some((k, (*id)?)))
            .collect();
        if live.is_empty() {
            return None;
        }
        let conn = self.col.anki_connection();
        let mid = |id: i64| -> Option<i64> {
            conn.query_row("SELECT mid FROM notes WHERE id = ?1", [id], |r| r.get(0))
                .ok()
        };
        let old_mid = mid(live[pick(rng, live.len())].1)?;
        let of_old: Vec<usize> = live
            .iter()
            .filter(|(_, id)| mid(*id) == Some(old_mid))
            .map(|(k, _)| *k)
            .collect();
        let notes: std::collections::BTreeSet<usize> = (0..1 + pick(rng, 3))
            .map(|_| of_old[pick(rng, of_old.len())])
            .collect();
        let types = self.col.list_notetypes().ok()?;
        let old = types.iter().find(|n| n.id == old_mid)?;
        let new = &types[pick(rng, types.len())];
        let slot = |rng: &mut DeterministicRng, n: usize| {
            (pick(rng, n + 1) < n).then(|| pick(rng, n) as u32)
        };
        let fields = (pick(rng, 2) == 0).then(|| {
            (0..new.fields.len())
                .map(|_| slot(rng, old.fields.len()))
                .collect()
        });
        // The default map has card types exactly when neither notetype is cloze.
        let standard = self
            .col
            .default_notetype_change(old.id, new.id)
            .ok()?
            .templates
            .is_some();
        let templates = (standard && pick(rng, 2) == 0).then(|| {
            let mut free: Vec<u32> = (0..old.templates.len() as u32).collect();
            (0..new.templates.len())
                .map(|_| {
                    if free.is_empty() || pick(rng, 4) == 0 {
                        None
                    } else {
                        Some(free.remove(pick(rng, free.len())))
                    }
                })
                .collect()
        });
        Some(Op::ChangeNotetype {
            notes: notes.into_iter().collect(),
            old: old.name.clone(),
            new: new.name.clone(),
            fields,
            templates,
        })
    }

    fn mata_notetype_id(col: &Collection, name: &str) -> Result<i64, String> {
        Ok(col
            .get_notetype_by_name(name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no notetype {name}"))?
            .id)
    }

    fn mata_card_ids(&self, cards: &[(usize, i64)]) -> Result<Vec<i64>, String> {
        let mut out = Vec::new();
        for &(note, ord) in cards {
            let Some(id) = self.mata.notes.get(note).copied().flatten() else {
                continue;
            };
            let found = self
                .col
                .list_cards_for_note(id)
                .map_err(|e| e.to_string())?;
            out.extend(found.iter().filter(|c| c.ord == ord).map(|c| c.id));
        }
        Ok(out)
    }

    fn ids(side: &Side, notes: &[usize]) -> Vec<i64> {
        notes
            .iter()
            .filter_map(|&i| side.notes.get(i).copied().flatten())
            .collect()
    }

    fn mata_deck_id(col: &Collection, name: &str) -> Result<i64, String> {
        Ok(col
            .get_deck_by_name(name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no deck {name}"))?
            .id)
    }

    /// Mata's outcome: `Ok(created note id)` or the error text.
    fn apply_mata(&mut self, op: &Op) -> Result<Option<(i64, Vec<i64>)>, String> {
        self.clock.advance_ms(STEP_MS);
        let clock = &self.clock;
        let col = &mut self.col;
        let err = |e: mata_core::MataError| e.to_string();
        match op {
            Op::AddDeck(name) => col.create_deck(name, clock).map(|_| None).map_err(err),
            Op::AddNotetype {
                name,
                fields,
                templates,
            } => {
                let specs: Vec<TemplateSpec> = templates
                    .iter()
                    .map(|(n, q, a)| TemplateSpec {
                        name: n.clone(),
                        qfmt: q.clone(),
                        afmt: a.clone(),
                    })
                    .collect();
                col.create_notetype(name, fields, &specs, clock)
                    .map(|_| None)
                    .map_err(err)
            }
            Op::AddNote {
                notetype,
                deck,
                fields,
                tags,
            } => {
                let nt = col
                    .get_notetype_by_name(notetype)
                    .map_err(err)?
                    .ok_or_else(|| format!("no notetype {notetype}"))?;
                let deck_id = col
                    .get_deck_by_name(deck)
                    .map_err(err)?
                    .ok_or_else(|| format!("no deck {deck}"))?
                    .id;
                let (note, cards) = col
                    .add_note(
                        &NewNote {
                            deck_id,
                            notetype_id: nt.id,
                            fields,
                            tags,
                            allow_duplicate: true,
                        },
                        clock,
                        &mut self.rng,
                    )
                    .map_err(err)?;
                Ok(Some((note.id, cards.iter().map(|c| c.id).collect())))
            }
            Op::UpdateNote { note, fields } => {
                let id = Self::ids(&self.mata, &[*note]);
                let id = *id.first().ok_or("note was never created")?;
                col.update_note_fields(id, fields, clock)
                    .map(|_| None)
                    .map_err(err)
            }
            Op::DeleteNotes(n) => col
                .delete_notes(&Self::ids(&self.mata, n), clock)
                .map(|_| None)
                .map_err(err),
            Op::AddTags(n, t) => col
                .add_tags(&Self::ids(&self.mata, n), t, clock)
                .map(|()| None)
                .map_err(err),
            Op::RemoveTags(n, t) => col
                .remove_tags(&Self::ids(&self.mata, n), t, clock)
                .map(|()| None)
                .map_err(err),
            Op::RenameTag { old, new } => {
                let n = col.rename_tag(old, new, clock).map_err(err)?;
                self.changed = Some(n);
                Ok(None)
            }
            Op::DeleteTags(t) => {
                let n = col.delete_tags(t, clock).map_err(err)?;
                self.changed = Some(n);
                Ok(None)
            }
            Op::ClearUnusedTags => {
                let n = col.clear_unused_tags(clock).map_err(err)?;
                self.changed = Some(n);
                Ok(None)
            }
            Op::RemoveEmptyCards { keep_notes } => {
                let removal = col.remove_empty_cards(*keep_notes, clock).map_err(err)?;
                self.changed = Some(removal.removed_cards);
                Ok(None)
            }
            Op::RenameDeck { deck, name } => {
                let id = Self::mata_deck_id(col, deck)?;
                col.rename_deck(id, name, clock).map(|_| None).map_err(err)
            }
            Op::ReparentDecks { decks, parent } => {
                let ids = decks
                    .iter()
                    .map(|d| Self::mata_deck_id(col, d))
                    .collect::<Result<Vec<_>, _>>()?;
                let parent = parent
                    .as_deref()
                    .map(|p| Self::mata_deck_id(col, p))
                    .transpose()?;
                col.reparent_decks(&ids, parent, clock)
                    .map(|_| None)
                    .map_err(err)
            }
            Op::RemoveDecks(decks) => {
                let ids = decks
                    .iter()
                    .map(|d| Self::mata_deck_id(col, d))
                    .collect::<Result<Vec<_>, _>>()?;
                col.remove_decks(&ids, clock).map(|_| None).map_err(err)
            }
            Op::CardState { cards, change } => {
                let ids = self.mata_card_ids(cards)?;
                let (col, clock) = (&mut self.col, &self.clock);
                let changed = match change {
                    CardChange::Suspend => col.suspend_cards(&ids, clock),
                    CardChange::Bury => col.bury_cards(&ids, clock),
                    CardChange::Restore => col.restore_cards(&ids, clock),
                    CardChange::Flag(flag) => col.set_card_flag(&ids, *flag, clock),
                }
                .map_err(err)?;
                self.changed = Some(changed);
                Ok(None)
            }
            Op::RenameNotetype { notetype, name } => {
                let id = Self::mata_notetype_id(col, notetype)?;
                col.rename_notetype(id, name, clock, &mut self.rng)
                    .map(|_| None)
                    .map_err(err)
            }
            Op::CloneNotetype { notetype, name } => {
                let id = Self::mata_notetype_id(col, notetype)?;
                col.clone_notetype(id, name, clock, &mut self.rng)
                    .map(|_| None)
                    .map_err(err)
            }
            Op::DeleteNotetype(notetype) => {
                let id = Self::mata_notetype_id(col, notetype)?;
                col.delete_notetype(id, clock).map(|_| None).map_err(err)
            }
            Op::SetCss { notetype, css } => {
                let id = Self::mata_notetype_id(col, notetype)?;
                col.set_notetype_css(id, css, clock)
                    .map(|_| None)
                    .map_err(err)
            }
            Op::AddTemplate { notetype, template } => {
                let id = Self::mata_notetype_id(col, notetype)?;
                col.add_card_template(id, &spec(template), clock, &mut self.rng)
                    .map(|_| None)
                    .map_err(err)
            }
            Op::UpdateTemplate {
                notetype,
                ord,
                template,
            } => {
                let id = Self::mata_notetype_id(col, notetype)?;
                col.update_card_template(id, *ord, &spec(template), clock)
                    .map(|_| None)
                    .map_err(err)
            }
            Op::RemoveTemplate { notetype, ord } => {
                let id = Self::mata_notetype_id(col, notetype)?;
                col.remove_card_template(id, *ord, clock)
                    .map(|_| None)
                    .map_err(err)
            }
            Op::ChangeNotetype {
                notes,
                old,
                new,
                fields,
                templates,
            } => {
                let old = Self::mata_notetype_id(col, old)?;
                let new = Self::mata_notetype_id(col, new)?;
                let ids = Self::ids(&self.mata, notes);
                let mut map = col.default_notetype_change(old, new).map_err(err)?;
                if let Some(fields) = fields {
                    map.fields = fields.clone();
                }
                if templates.is_some() {
                    map.templates = templates.clone();
                }
                col.change_notetype(&ids, old, new, &map, clock)
                    .map(|_| None)
                    .map_err(err)
            }
        }
    }

    fn upstream_request(&self, op: &Op) -> Result<Value, String> {
        let ids = |n: &[usize]| Self::ids(&self.upstream, n);
        Ok(match op {
            Op::AddDeck(name) => json!({"op": "add_deck", "name": name}),
            Op::AddNotetype {
                name,
                fields,
                templates,
            } => json!({
                "op": "add_notetype", "name": name, "fields": fields,
                "templates": templates.iter().map(|(n, q, a)| json!({"name": n, "qfmt": q, "afmt": a})).collect::<Vec<_>>(),
            }),
            Op::AddNote {
                notetype,
                deck,
                fields,
                tags,
            } => {
                json!({"op": "add_note", "notetype": notetype, "deck": deck, "fields": fields, "tags": tags})
            }
            Op::UpdateNote { note, fields } => {
                let id = ids(&[*note]);
                json!({"op": "update_note", "note": id.first().ok_or("note was never created")?, "fields": fields})
            }
            Op::DeleteNotes(n) => json!({"op": "delete_notes", "notes": ids(n)}),
            Op::AddTags(n, t) => json!({"op": "add_tags", "notes": ids(n), "tags": t}),
            Op::RemoveTags(n, t) => json!({"op": "remove_tags", "notes": ids(n), "tags": t}),
            Op::RenameTag { old, new } => json!({"op": "rename_tag", "old": old, "new": new}),
            Op::DeleteTags(t) => json!({"op": "delete_tags", "tags": t}),
            Op::ClearUnusedTags => json!({"op": "clear_unused_tags"}),
            Op::RemoveEmptyCards { keep_notes } => {
                json!({"op": "remove_empty_cards", "keep_notes": keep_notes})
            }
            Op::RenameDeck { deck, name } => {
                json!({"op": "rename_deck", "deck": deck, "name": name})
            }
            Op::ReparentDecks { decks, parent } => {
                json!({"op": "reparent_decks", "decks": decks, "parent": parent})
            }
            Op::RemoveDecks(decks) => json!({"op": "remove_decks", "decks": decks}),
            Op::CardState { cards, change } => {
                let cards: Vec<Value> = cards
                    .iter()
                    .filter_map(|&(note, ord)| {
                        let id = self.upstream.notes.get(note).copied().flatten()?;
                        Some(json!([id, ord]))
                    })
                    .collect();
                let (change, flag) = match change {
                    CardChange::Suspend => ("suspend", 0),
                    CardChange::Bury => ("bury", 0),
                    CardChange::Restore => ("restore", 0),
                    CardChange::Flag(flag) => ("flag", flag.bits()),
                };
                json!({"op": "card_state", "cards": cards, "change": change, "flag": flag})
            }
            Op::RenameNotetype { notetype, name } => {
                json!({"op": "rename_notetype", "notetype": notetype, "name": name})
            }
            Op::CloneNotetype { notetype, name } => {
                json!({"op": "clone_notetype", "notetype": notetype, "name": name})
            }
            Op::DeleteNotetype(notetype) => {
                json!({"op": "delete_notetype", "notetype": notetype})
            }
            Op::SetCss { notetype, css } => {
                json!({"op": "set_css", "notetype": notetype, "css": css})
            }
            Op::AddTemplate {
                notetype,
                template: (n, q, a),
            } => {
                json!({"op": "add_template", "notetype": notetype, "name": n, "qfmt": q, "afmt": a})
            }
            Op::UpdateTemplate {
                notetype,
                ord,
                template: (n, q, a),
            } => json!({
                "op": "update_template", "notetype": notetype, "ord": ord,
                "name": n, "qfmt": q, "afmt": a,
            }),
            Op::RemoveTemplate { notetype, ord } => {
                json!({"op": "remove_template", "notetype": notetype, "ord": ord})
            }
            Op::ChangeNotetype {
                notes,
                old,
                new,
                fields,
                templates,
            } => {
                let slots = |m: &Option<Vec<Option<u32>>>| {
                    m.as_ref().map(|m| {
                        m.iter()
                            .map(|s| s.map_or(-1, i64::from))
                            .collect::<Vec<_>>()
                    })
                };
                json!({
                    "op": "change_notetype", "notetype": old, "new": new, "notes": ids(notes),
                    "fields": slots(fields), "templates": slots(templates),
                })
            }
        })
    }

    fn step(&mut self, seed: u64, step: usize, op: &Op) -> Result<(), String> {
        // Decks get their symbols (by name) when a collection is dumped; name the ones a
        // removal is about to delete so their graves still resolve.
        let mut mata_decks = Vec::new();
        if let Op::RemoveDecks(_) = op {
            let conn = self.col.anki_connection();
            let mut stmt = conn
                .prepare("SELECT id, name FROM decks")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| e.to_string())?;
            for row in rows {
                mata_decks.push(row.map_err(|e| e.to_string())?);
            }
        }
        // Likewise a removed notetype, so config values that still name it resolve.
        let mata_notetype = match op {
            Op::DeleteNotetype(name) => Self::mata_notetype_id(&self.col, name).ok(),
            _ => None,
        };
        self.changed = None;
        let mata = self.apply_mata(op);
        // Only a removal that ran: upstream reports its decks only then.
        if mata.is_ok() {
            for (id, name) in mata_decks {
                if self.msyms.get(Kind::Deck, id).is_none() {
                    self.msyms.insert(Kind::Deck, id, format!("deck:{name}"));
                }
            }
        }
        // An op that references a note neither side created is not sent upstream either.
        let upstream = match self.upstream_request(op) {
            Ok(req) => {
                let reply = self.up.ok(json!({"op": "apply", "ops": [req]}))?;
                let one = &reply[0];
                if one["ok"].as_bool() == Some(true) {
                    Ok(one["result"].clone())
                } else {
                    Err(format!(
                        "{}: {}",
                        one["kind"].as_str().unwrap_or("?"),
                        one["error"].as_str().unwrap_or("?")
                    ))
                }
            }
            Err(e) => Err(e),
        };
        if let Op::AddNote { .. } = op {
            let k = self.mata.notes.len();
            let m = mata.as_ref().ok().and_then(|r| r.clone());
            let u = upstream.as_ref().ok().and_then(|r| {
                Some((
                    r["note"].as_i64()?,
                    r["cards"]
                        .as_array()?
                        .iter()
                        .filter_map(Value::as_i64)
                        .collect::<Vec<_>>(),
                ))
            });
            self.mata.notes.push(m.as_ref().map(|(n, _)| *n));
            self.upstream.notes.push(u.as_ref().map(|(n, _)| *n));
            // Pre-seed symbols so graves of later-deleted notes and cards still resolve.
            for (side, syms) in [(m, &mut self.msyms), (u, &mut self.usyms)] {
                if let Some((note, cards)) = side {
                    syms.insert(Kind::Note, note, format!("note#{k}"));
                    for (ord, card) in cards.into_iter().enumerate() {
                        syms.insert(Kind::Card, card, format!("note#{k}/c{ord}"));
                    }
                }
            }
        }
        // An edit can generate cards (a new cloze number); name them now so their graves
        // still resolve if the note is deleted later.
        if let Op::UpdateNote { note, .. } = op {
            if let Some(id) = self.mata.notes.get(*note).copied().flatten() {
                let cards = self
                    .col
                    .list_cards_for_note(id)
                    .map_err(|e| e.to_string())?;
                for card in cards {
                    if self.msyms.get(Kind::Card, card.id).is_none() {
                        let symbol = format!("note#{note}/c{}", card.ord);
                        self.msyms.insert(Kind::Card, card.id, symbol);
                    }
                }
            }
            if let Ok(reply) = &upstream {
                for card in reply["cards"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(ord)) = (card[0].as_i64(), card[1].as_i64())
                        && self.usyms.get(Kind::Card, id).is_none()
                    {
                        self.usyms
                            .insert(Kind::Card, id, format!("note#{note}/c{ord}"));
                    }
                }
            }
        }
        // Template ops generate cards for existing notes; name each new one after the
        // step that made it, as ordinals shift when a card type is removed.
        if op.reshapes_cards() {
            let mata_cards = all_cards(self.col.anki_connection())?;
            name_cards(&mut self.msyms, &self.mata, mata_cards, step);
            if let Ok(reply) = &upstream {
                let cards = reply["cards"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| Some((c[0].as_i64()?, c[1].as_i64()?, c[2].as_i64()?)))
                    .collect();
                name_cards(&mut self.usyms, &self.upstream, cards, step);
            }
        }
        if let (Op::DeleteNotetype(name), Ok(_), Ok(reply)) = (op, &mata, &upstream) {
            let symbol = format!("nt:{name}#deleted");
            if let Some(id) = mata_notetype {
                self.msyms.insert(Kind::Notetype, id, symbol.clone());
            }
            if let Some(id) = reply["deleted"].as_i64() {
                self.usyms.insert(Kind::Notetype, id, symbol);
            }
        }
        if let (Op::RemoveDecks(_), Ok(reply)) = (op, &upstream) {
            for deck in reply["decks"].as_array().into_iter().flatten() {
                if let (Some(id), Some(name)) = (deck[0].as_i64(), deck[1].as_str())
                    && self.usyms.get(Kind::Deck, id).is_none()
                {
                    self.usyms.insert(Kind::Deck, id, format!("deck:{name}"));
                }
            }
        }
        // Upstream's unsuspend/unbury reports no count; the others (card states, tag
        // manager ops) must agree on theirs.
        if let (Some(m), Ok(Value::Number(u))) = (self.changed, &upstream)
            && u.as_u64() != Some(m as u64)
        {
            self.failures.push(format!(
                "seed {seed} op {step} {op:?}: mata changed {m}, upstream {u}"
            ));
        }
        match (&mata, &upstream) {
            (Ok(_), Ok(_)) => self.accepted += 1,
            (Err(_), Err(_)) => self.rejected += 1,
            (Ok(_), Err(u)) => self.failures.push(format!(
                "seed {seed} op {step} {op:?}: mata accepted, upstream rejected: {u}"
            )),
            (Err(m), Ok(_)) => self.failures.push(format!(
                "seed {seed} op {step} {op:?}: upstream accepted, mata rejected: {m}"
            )),
        }
        Ok(())
    }
}

fn spec((name, qfmt, afmt): &(String, String, String)) -> TemplateSpec {
    TemplateSpec {
        name: name.clone(),
        qfmt: qfmt.clone(),
        afmt: afmt.clone(),
    }
}

/// Every card as `(id, note id, ordinal)`.
fn all_cards(conn: &rusqlite::Connection) -> Result<Vec<(i64, i64, i64)>, String> {
    let mut stmt = conn
        .prepare("SELECT id, nid, ord FROM cards ORDER BY id")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

fn name_cards(syms: &mut Symbols, side: &Side, cards: Vec<(i64, i64, i64)>, step: usize) {
    for (id, nid, ord) in cards {
        if syms.get(Kind::Card, id).is_some() {
            continue;
        }
        if let Some(k) = side.notes.iter().position(|n| *n == Some(nid)) {
            syms.insert(Kind::Card, id, format!("note#{k}/c{ord}@{step}"));
        }
    }
}

/// Fresh Mata collection as the apps and `mata-server` create one (stock notetypes).
pub fn fresh_mata(clock: &DeterministicClock) -> Result<Collection, String> {
    let mut col = Collection::open_in_memory(clock).map_err(|e| format!("open: {e}"))?;
    col.add_stock_notetypes(clock)
        .map_err(|e| format!("stock notetypes: {e}"))?;
    Ok(col)
}

/// Canonical dump of upstream's open collection (via a file copy).
pub fn upstream_dump(
    up: &mut Pylib,
    work: &std::path::Path,
    syms: &mut Symbols,
    guids: Guids,
) -> Result<Value, String> {
    let path = work.join("upstream-dump.anki2");
    let _ = std::fs::remove_file(&path);
    up.ok(json!({"op": "export_db", "path": path}))?;
    canon::dump(&canon::open(&path)?, syms, guids)
}

pub fn core_ops() -> SuiteResult {
    let suite = "diff/core-ops";
    let env = OracleEnv::locate()?;
    let work = env.scratch("diff-core-ops")?;
    let mut up = env.pylib(&work)?;
    let divergences = Divergences::load(suite)?;
    let mut failures = Vec::new();
    let (mut cases, mut accepted, mut rejected) = (0u64, 0u64, 0u64);
    for seed in 0..OPS_SEEDS {
        up.open()?;
        let clock = DeterministicClock::new(BASE_MS);
        let mut pair = Pair {
            col: fresh_mata(&clock)?,
            clock,
            rng: DeterministicRng::from_seed(seed ^ 0xd1ff),
            up: &mut up,
            mata: Side { notes: Vec::new() },
            upstream: Side { notes: Vec::new() },
            msyms: Symbols::default(),
            usyms: Symbols::default(),
            failures: Vec::new(),
            changed: None,
            accepted: 0,
            rejected: 0,
        };
        let mut gen_rng = DeterministicRng::from_seed(seed ^ 0x0b5e);
        for step in 0..OPS_PER_SEED {
            let op = pair.generate(&mut gen_rng, step);
            pair.step(seed, step, &op)?;
            // The apps list decks as upstream's deck tree does, which hides an empty Default.
            let mata_hidden = pair.col.default_deck_hidden().map_err(|e| e.to_string())?;
            let upstream_hidden = pair.up.ok(json!({"op": "default_deck_hidden"}))?;
            if upstream_hidden.as_bool() != Some(mata_hidden) {
                pair.failures.push(format!(
                    "seed {seed} step {step} {op:?}: Default hidden: mata {mata_hidden}, upstream {upstream_hidden}"
                ));
            }
            cases += 1;
        }
        let mut msyms = pair.msyms.clone();
        let mut usyms = pair.usyms.clone();
        let mata = canon::dump(pair.col.anki_connection(), &mut msyms, Guids::Symbolic)?;
        let upstream = upstream_dump(pair.up, &work, &mut usyms, Guids::Symbolic)?;
        failures.extend(divergences.filter(pair.failures));
        accepted += pair.accepted;
        rejected += pair.rejected;
        failures.extend(
            divergences
                .filter(canon::diff(&mata, &upstream))
                .into_iter()
                .map(|d| format!("seed {seed} {d}")),
        );
    }
    super::verdict(
        suite,
        cases,
        format!("ops: {accepted} accepted, {rejected} rejected by both; collections identical"),
        failures,
        &divergences,
    )
}

const TEMPLATE_MUTATIONS: u64 = 400;
const SEARCHES_PER_SEED: u64 = 60;

/// One template rendered both ways: Mata's question/answer or its error, and upstream's.
fn render_pair(
    up: &mut Pylib,
    notetype: &str,
    template: &str,
    fields: &std::collections::BTreeMap<String, String>,
    cloze: Option<u32>,
) -> Result<Option<String>, String> {
    fn ctx<'c>(
        fields: &'c std::collections::BTreeMap<String, String>,
        front_side: Option<&'c str>,
        cloze: Option<u32>,
        reveal: bool,
    ) -> mata_core::RenderContext<'c> {
        mata_core::RenderContext {
            fields,
            front_side,
            cloze_ordinal: cloze,
            reveal_cloze: reveal,
        }
    }
    let mata_q = crate::harness::guard("render", || {
        mata_core::render_template(template, &ctx(fields, None, cloze, false))
    })?;
    let mata = match mata_q {
        Ok(q) => crate::harness::guard("render", || {
            mata_core::render_template(template, &ctx(fields, Some(&q), cloze, true))
        })?
        .map(|a| (q, a))
        .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let ord = cloze.map_or(0, |c| c.saturating_sub(1));
    let upstream = up.call(&json!({
        "op": "render", "notetype": notetype, "fields": fields, "ord": ord,
        "qfmt": template, "afmt": template,
    }))?;
    Ok(match (mata, upstream) {
        (Ok((q, a)), Ok(u)) => {
            let (uq, ua) = (
                u["question"].as_str().unwrap_or(""),
                u["answer"].as_str().unwrap_or(""),
            );
            if q == uq && a == ua {
                None
            } else {
                Some(format!(
                    "{template:?} fields {fields:?} cloze {cloze:?}: mata q={q:?} a={a:?} upstream q={uq:?} a={ua:?}"
                ))
            }
        }
        (Err(_), Err(_)) => None,
        (Ok((q, a)), Err(r)) => Some(format!(
            "{template:?} fields {fields:?}: mata rendered q={q:?} a={a:?}, upstream rejected: {}",
            r.error
        )),
        (Err(e), Ok(u)) => Some(format!(
            "{template:?} fields {fields:?}: upstream rendered {u}, mata rejected: {e}"
        )),
    })
}

/// A notetype upstream can attach notes to with exactly these fields (rendering only needs
/// the field names; templates are supplied per render).
fn ensure_render_notetype(
    up: &mut Pylib,
    made: &mut std::collections::BTreeSet<String>,
    fields: &[String],
    cloze: bool,
) -> Result<String, String> {
    let name = format!(
        "{}{}",
        if cloze { "Cloze:" } else { "Std:" },
        fields.join(",")
    );
    if made.insert(name.clone()) {
        let first = fields
            .first()
            .cloned()
            .unwrap_or_else(|| "Field".to_string());
        let qfmt = if cloze {
            format!("{{{{cloze:{first}}}}}")
        } else {
            format!("{{{{{first}}}}}")
        };
        let fields: Vec<String> = if fields.is_empty() {
            vec![first]
        } else {
            fields.to_vec()
        };
        let reply = up.ok(json!({"op": "apply", "ops": [{
            "op": "add_notetype", "name": name, "cloze": cloze, "fields": fields,
            "templates": [{"name": "Card 1", "qfmt": qfmt, "afmt": qfmt}],
        }]}))?;
        if reply[0]["ok"].as_bool() != Some(true) {
            return Err(format!("render notetype {name}: {}", reply[0]));
        }
    }
    Ok(name)
}

pub fn templates() -> SuiteResult {
    let suite = "diff/templates";
    let env = OracleEnv::locate()?;
    let work = env.scratch("diff-templates")?;
    let mut up = env.pylib(&work)?;
    up.open()?;
    let divergences = Divergences::load(suite)?;
    let mut made = std::collections::BTreeSet::new();
    let mut failures = Vec::new();
    let mut cases = 0u64;

    let doc: Value = serde_json::from_str(crate::core::TEMPLATE_VECTORS)
        .map_err(|e| format!("templates.json: {e}"))?;
    for case in doc["cases"].as_array().ok_or("templates.json: no cases")? {
        let template = case["template"].as_str().unwrap_or_default();
        let fields: std::collections::BTreeMap<String, String> = case["fields"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let cloze = case["cloze"].as_u64().and_then(|n| u32::try_from(n).ok());
        let names: Vec<String> = fields.keys().cloned().collect();
        let nt = ensure_render_notetype(&mut up, &mut made, &names, cloze.is_some())?;
        if let Some(d) = render_pair(&mut up, &nt, template, &fields, cloze)? {
            failures.push(format!(
                "vector {}: {d}",
                case["name"].as_str().unwrap_or("?")
            ));
        }
        cases += 1;
    }

    let fields: std::collections::BTreeMap<String, String> = [
        ("Front", "日本[にほん] 語[ご]"),
        ("Back", "<i>back</i>"),
        ("Text", "{{c1::a::hint}} {{c2::b}} {{c1::c}}"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let names: Vec<String> = fields.keys().cloned().collect();
    let nt = ensure_render_notetype(&mut up, &mut made, &names, true)?;
    let mut rng = DeterministicRng::from_seed(0x7e3a);
    for case in 0..TEMPLATE_MUTATIONS {
        let len = 1 + pick(&mut rng, 24);
        let template: String = (0..len)
            .map(|_| {
                crate::core::TEMPLATE_TOKENS[pick(&mut rng, crate::core::TEMPLATE_TOKENS.len())]
            })
            .collect();
        // Ordinals the field has: for a missing one upstream replaces the whole card with
        // its card-level "no cloze" notice (see divergences.json), hiding the render.
        let cloze = Some(1 + (case % 2) as u32);
        if let Some(d) = render_pair(&mut up, &nt, &template, &fields, cloze)? {
            failures.push(format!("mutation {case}: {d}"));
        }
        cases += 1;
    }
    let failures = divergences.filter(failures);
    super::verdict(
        suite,
        cases,
        "renders identical".to_string(),
        failures,
        &divergences,
    )
}

/// Builds the same collection on both sides from seeded ops; returns the pair for queries.
fn build_pair<'a>(seed: u64, up: &'a mut Pylib) -> Result<Pair<'a>, String> {
    up.open()?;
    let clock = DeterministicClock::new(BASE_MS);
    let mut pair = Pair {
        col: fresh_mata(&clock)?,
        clock,
        rng: DeterministicRng::from_seed(seed ^ 0xd1ff),
        up,
        mata: Side { notes: Vec::new() },
        upstream: Side { notes: Vec::new() },
        msyms: Symbols::default(),
        usyms: Symbols::default(),
        failures: Vec::new(),
        changed: None,
        accepted: 0,
        rejected: 0,
    };
    let mut gen_rng = DeterministicRng::from_seed(seed ^ 0x0b5e);
    for step in 0..OPS_PER_SEED {
        let op = pair.generate(&mut gen_rng, step);
        pair.step(seed, step, &op)?;
    }
    Ok(pair)
}

pub fn search() -> SuiteResult {
    let suite = "diff/search";
    let env = OracleEnv::locate()?;
    let work = env.scratch("diff-search")?;
    let mut up = env.pylib(&work)?;
    let divergences = Divergences::load(suite)?;
    let mut failures = Vec::new();
    let (mut cases, mut matched, mut rejected) = (0u64, 0u64, 0u64);
    for seed in 0..SEEDS {
        let pair = build_pair(seed, &mut up)?;
        // Results compare as note symbols; only notes both sides created are comparable.
        let both: Vec<usize> = (0..pair.mata.notes.len())
            .filter(|&i| pair.mata.notes[i].is_some() && pair.upstream.notes[i].is_some())
            .collect();
        let symbol = |side: &Side, id: i64| {
            both.iter()
                .rev()
                .find(|&&i| side.notes[i] == Some(id))
                .map(|i| format!("note#{i}"))
        };
        let mut rng = DeterministicRng::from_seed(seed ^ 0x5ea7);
        for _ in 0..SEARCHES_PER_SEED {
            let len = 1 + pick(&mut rng, 4);
            let query = (0..len)
                .map(|_| {
                    crate::core::SEARCH_TOKENS[pick(&mut rng, crate::core::SEARCH_TOKENS.len())]
                })
                .collect::<Vec<_>>()
                .join(" ");
            let mata =
                crate::harness::guard("search", || pair.col.find_notes(&query, &pair.clock))?;
            let upstream = pair.up.call(&json!({"op": "find_notes", "query": query}))?;
            cases += 1;
            match (mata, upstream) {
                (Ok(m), Ok(u)) => {
                    let mut m: Vec<String> =
                        m.iter().filter_map(|id| symbol(&pair.mata, *id)).collect();
                    let mut u: Vec<String> = u
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|id| symbol(&pair.upstream, id.as_i64()?))
                        .collect();
                    m.sort();
                    u.sort();
                    if m == u {
                        matched += 1;
                    } else {
                        failures.push(format!("seed {seed} {query:?}: mata {m:?} upstream {u:?}"));
                    }
                }
                (Err(_), Err(_)) => rejected += 1,
                (Ok(m), Err(r)) => failures.push(format!(
                    "seed {seed} {query:?}: mata matched {} notes, upstream rejected: {}",
                    m.len(),
                    r.error
                )),
                (Err(e), Ok(_)) => failures.push(format!(
                    "seed {seed} {query:?}: upstream accepted, mata rejected: {e}"
                )),
            }
        }
    }
    let failures = divergences.filter(failures);
    super::verdict(
        suite,
        cases,
        format!("{matched} identical result sets, {rejected} rejected by both"),
        failures,
        &divergences,
    )
}

fn mata_media(store: &dyn mata_core::MediaStore) -> Result<Value, String> {
    use base64::Engine as _;
    let mut m = serde_json::Map::new();
    for name in store.list_media().map_err(|e| format!("list media: {e}"))? {
        let data = store
            .get_media(&name)
            .map_err(|e| format!("media {name}: {e}"))?
            .unwrap_or_default();
        m.insert(
            name,
            Value::String(base64::engine::general_purpose::STANDARD.encode(data)),
        );
    }
    Ok(Value::Object(m))
}

/// Packages both ways: Mata's exports imported by upstream, and upstream's re-exports
/// (modern and legacy) imported by Mata, must carry identical notes, cards, review
/// history and media.
pub fn apkg_cross() -> SuiteResult {
    use mata_core::{InMemoryMediaStore, PackageFormat, export_apkg_bytes, import_apkg_bytes};
    let suite = "diff/apkg-cross";
    let env = OracleEnv::locate()?;
    let work = env.scratch("diff-apkg-cross")?;
    let mut up = env.pylib(&work)?;
    let divergences = Divergences::load(suite)?;
    let mut failures = Vec::new();
    let mut cases = 0u64;
    // Upstream imports at wall-clock time; Mata's side of the round trip does too, so
    // both measure "today" alike.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    let wall = DeterministicClock::new(i64::try_from(now_ms).map_err(|e| e.to_string())?);
    let now_secs = mata_core::Clock::now_epoch_secs(&wall);
    for seed in 0..SEEDS {
        let (src, src_media, _) = crate::core::seeded_collection(seed)?;
        let want = canon::content(src.anki_connection(), now_secs)?;
        let want_media = mata_media(&src_media)?;
        for format in [PackageFormat::LegacyAnki21, PackageFormat::Anki21b] {
            let case = format!("seed {seed} mata {format:?} → upstream");
            let bytes =
                export_apkg_bytes(&src, &src_media, format).map_err(|e| format!("{case}: {e}"))?;
            let path = work.join(format!("mata-{seed}-{format:?}.apkg"));
            std::fs::write(&path, &bytes).map_err(|e| format!("{case}: {e}"))?;
            up.open()?;
            match up.call(&json!({"op": "import_apkg", "path": path}))? {
                Err(r) => failures.push(format!(
                    "{case}: upstream rejected the package: {}: {}",
                    r.kind, r.error
                )),
                Ok(_) => {
                    let dump = work.join("imported.anki2");
                    let _ = std::fs::remove_file(&dump);
                    up.ok(json!({"op": "export_db", "path": dump}))?;
                    let got = canon::content(&canon::open(&dump)?, now_secs)?;
                    for d in canon::diff(&want, &got) {
                        failures.push(format!("{case}: {d}"));
                    }
                    let got_media = up.ok(json!({"op": "media"}))?;
                    for d in canon::diff(&want_media, &got_media) {
                        failures.push(format!("{case}: media {d}"));
                    }
                    // Back again: upstream's own exports into Mata.
                    for legacy in [false, true] {
                        let case =
                            format!("seed {seed} via {format:?}, upstream legacy={legacy} → mata");
                        let path = work.join(format!("upstream-{seed}-{format:?}-{legacy}.apkg"));
                        if let Err(r) =
                            up.call(&json!({"op": "export_apkg", "path": path, "legacy": legacy}))?
                        {
                            failures.push(format!("{case}: upstream export failed: {}", r.error));
                            continue;
                        }
                        let bytes = std::fs::read(&path).map_err(|e| format!("{case}: {e}"))?;
                        let mut dst = fresh_mata(&wall)?;
                        let mut dst_media = InMemoryMediaStore::new();
                        let imported = crate::harness::guard(&case, || {
                            import_apkg_bytes(&bytes, &mut dst, &mut dst_media, &wall)
                        })?;
                        match imported {
                            Err(e) => failures
                                .push(format!("{case}: mata rejected upstream's package: {e}")),
                            Ok(_) => {
                                let got = canon::content(dst.anki_connection(), now_secs)?;
                                // Upstream is the reference here: Mata must import what
                                // upstream exported (`got` vs upstream's own view).
                                let upstream_view = canon::content(&canon::open(&dump)?, now_secs)?;
                                for d in canon::diff(&got, &upstream_view) {
                                    failures.push(format!("{case}: {d}"));
                                }
                                for d in canon::diff(&mata_media(&dst_media)?, &got_media) {
                                    failures.push(format!("{case}: media {d}"));
                                }
                            }
                        }
                        cases += 1;
                    }
                }
            }
            cases += 1;
        }
    }
    let failures = divergences.filter(failures);
    super::verdict(
        suite,
        cases,
        "packages carry identical notes, cards, revlog and media both ways".to_string(),
        failures,
        &divergences,
    )
}

/// The core differential must notice a Mata-side corruption it did not cause: the same
/// seeded pair, one Mata note's text changed behind its back.
pub fn canary_collection(up: &mut Pylib, work: &std::path::Path) -> Result<(), String> {
    let pair = build_pair(0, up)?;
    let mut msyms = pair.msyms.clone();
    let mut usyms = pair.usyms.clone();
    let clean = canon::diff(
        &canon::dump(
            pair.col.anki_connection(),
            &mut msyms.clone(),
            Guids::Symbolic,
        )?,
        &upstream_dump(pair.up, work, &mut usyms.clone(), Guids::Symbolic)?,
    );
    pair.col
        .anki_connection()
        .execute(
            "UPDATE notes SET flds = flds || 'canary' WHERE id = (SELECT min(id) FROM notes)",
            [],
        )
        .map_err(|e| format!("canary update: {e}"))?;
    let mata = canon::dump(pair.col.anki_connection(), &mut msyms, Guids::Symbolic)?;
    let upstream = upstream_dump(pair.up, work, &mut usyms, Guids::Symbolic)?;
    let found = canon::diff(&mata, &upstream);
    if found.len() <= clean.len() || !found.iter().any(|d| d.contains("canary")) {
        return Err("corrupted Mata note text went unnoticed".to_string());
    }
    // Card state lives in `cards` columns the dump compares: a flag set behind upstream's
    // back must show.
    pair.col
        .anki_connection()
        .execute(
            "UPDATE cards SET flags = flags + 8 WHERE id = (SELECT min(id) FROM cards)",
            [],
        )
        .map_err(|e| format!("canary flag: {e}"))?;
    let mata = canon::dump(pair.col.anki_connection(), &mut msyms, Guids::Symbolic)?;
    let upstream = upstream_dump(pair.up, work, &mut usyms, Guids::Symbolic)?;
    if !canon::diff(&mata, &upstream)
        .iter()
        .any(|d| d.contains(".flags"))
    {
        return Err("corrupted Mata card flag went unnoticed".to_string());
    }
    Ok(())
}
