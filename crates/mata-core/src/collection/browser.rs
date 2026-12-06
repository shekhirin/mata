//! Single-query card/note browser projection, hybrid search routing, and card info
//! inspection (`revlog` history + due classification).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::OptionalExtension;
use unicase::UniCase;

use super::card_states::CardFlag;
use super::{CardRecord, Collection, ReviewLogRecord, parse_anki_tags, read_sort_field};
use crate::error::{MataError, MataResult};
use crate::platform::Clock;
use crate::schema11::human_deck_name;

/// Upstream's `is_unix_epoch_timestamp`: learning cards due above this are due at a
/// Unix epoch second, below it on a day offset from `col.crt`.
const DUE_EPOCH_SECS_MIN: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;
/// Cap for FTS5 `search_text` candidate retrieval when `SearchMode::Smart` handles a
/// plain-text query, matching the upper bound of a single browser query.
const SMART_SEARCH_LIMIT_MAX: usize = 100_000;

/// How a browser query string is interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchMode {
    /// Plain-text queries (no Anki operators, quotes, parens, negation, or `AND`/`OR`)
    /// use the folded FTS5 trigram index (`search_text`: HTML-stripped, NFKC +
    /// katakana-to-hiragana folded, BM25-ranked); structured queries use Anki syntax.
    #[default]
    Smart,
    /// Always evaluate using strict Anki search syntax (`crate::search`).
    Anki,
}

/// Column by which browser rows are ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowserSortField {
    /// Preserves FTS5 BM25 relevance order for plain-text `SearchMode::Smart` queries;
    /// falls back to `SortField` otherwise.
    Relevance,
    #[default]
    SortField,
    Deck,
    Notetype,
    Due,
    Interval,
    Lapses,
    Reps,
    Modified,
    Created,
    Flag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    #[default]
    Asc,
    Desc,
}

/// Typed interpretation of Anki's overloaded `cards.due` integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueKind {
    /// New card queue position (`cards.type == 0`).
    NewPosition(i64),
    /// Intraday learning/relearning timestamp (`cards.type IN (1, 3)` and `due > 1e9`).
    LearningEpochSecs(i64),
    /// Review or interday learning day offset from `col.crt`, with the resolved epoch second.
    ReviewDay {
        days_since_crt: i64,
        epoch_secs: i64,
    },
}

pub(crate) fn classify_due(card_type: i64, due: i64, col_crt_secs: i64) -> DueKind {
    match card_type {
        0 => DueKind::NewPosition(due),
        1 | 3 if due > DUE_EPOCH_SECS_MIN => DueKind::LearningEpochSecs(due),
        _ => DueKind::ReviewDay {
            days_since_crt: due,
            epoch_secs: col_crt_secs.saturating_add(due.saturating_mul(SECS_PER_DAY)),
        },
    }
}

/// One card row projected for the card browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardBrowserRow {
    pub card_id: i64,
    pub note_id: i64,
    pub deck_id: i64,
    pub deck_name: String,
    pub notetype_id: i64,
    pub notetype_name: String,
    pub template_name: String,
    pub sort_field: String,
    pub tags: Vec<String>,
    pub card_type: i64,
    pub queue: i64,
    pub flag: CardFlag,
    pub due: i64,
    pub due_kind: DueKind,
    pub ivl: i64,
    pub reps: i64,
    pub lapses: i64,
    pub mod_secs: i64,
    pub created_secs: i64,
}

/// One note row projected for the note browser (Notes mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteBrowserRow {
    pub note_id: i64,
    pub notetype_id: i64,
    pub notetype_name: String,
    pub sort_field: String,
    pub tags: Vec<String>,
    pub card_count: u32,
    pub deck_names: Vec<String>,
    pub mod_secs: i64,
    pub created_secs: i64,
}

/// A paginated browser result slice with the total match count before pagination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowsePage<T> {
    pub rows: Vec<T>,
    pub total_count: usize,
}

/// Detailed card inspector data: card state, names, typed due, and review history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardInfoRecord {
    pub card: CardRecord,
    pub deck_name: String,
    pub notetype_name: String,
    pub template_name: String,
    pub due_kind: DueKind,
    pub revlog: Vec<ReviewLogRecord>,
}

/// Returns `true` when `query` is a non-empty plain-text search with no Anki syntax
/// operators, quotes, parentheses, wildcards, negation, or boolean keywords.
pub(crate) fn is_plain_text_query(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .chars()
        .any(|c| matches!(c, ':' | '"' | '(' | ')' | '*' | '_'))
    {
        return false;
    }
    for token in trimmed.split_whitespace() {
        if token.starts_with('-')
            || token.eq_ignore_ascii_case("and")
            || token.eq_ignore_ascii_case("or")
        {
            return false;
        }
    }
    true
}

fn collection_crt_secs(conn: &rusqlite::Connection) -> MataResult<i64> {
    Ok(conn.query_row("SELECT crt FROM col WHERE id = 1", [], |r| r.get(0))?)
}

fn load_deck_names(conn: &rusqlite::Connection) -> MataResult<BTreeMap<i64, String>> {
    let mut stmt = conn.prepare("SELECT id, name FROM decks")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (id, native) = row?;
        map.insert(id, human_deck_name(&native));
    }
    Ok(map)
}

fn load_notetype_names(conn: &rusqlite::Connection) -> MataResult<BTreeMap<i64, String>> {
    let mut stmt = conn.prepare("SELECT id, name FROM notetypes")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (id, name) = row?;
        map.insert(id, name);
    }
    Ok(map)
}

fn load_template_names(conn: &rusqlite::Connection) -> MataResult<BTreeMap<(i64, i64), String>> {
    let mut stmt = conn.prepare("SELECT ntid, ord, name FROM templates")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (ntid, ord, name) = row?;
        map.insert((ntid, ord), name);
    }
    Ok(map)
}

fn cmp_unicase(a: &str, b: &str) -> Ordering {
    UniCase::new(a).cmp(&UniCase::new(b))
}

fn apply_order(ord: Ordering, order: SortOrder) -> Ordering {
    match order {
        SortOrder::Asc => ord,
        SortOrder::Desc => ord.reverse(),
    }
}

fn due_sort_key(row: &CardBrowserRow) -> (u8, i64) {
    match row.due_kind {
        DueKind::LearningEpochSecs(ts) => (0, ts),
        DueKind::ReviewDay { epoch_secs, .. } => (1, epoch_secs),
        DueKind::NewPosition(pos) => (2, pos),
    }
}

fn paginate<T>(mut rows: Vec<T>, offset: usize, limit: Option<usize>) -> BrowsePage<T> {
    let total_count = rows.len();
    if offset >= total_count {
        return BrowsePage {
            rows: Vec::new(),
            total_count,
        };
    }
    let slice = match limit {
        Some(lim) => {
            let end = offset.saturating_add(lim).min(total_count);
            rows.drain(offset..end).collect()
        }
        None => rows.drain(offset..).collect(),
    };
    BrowsePage {
        rows: slice,
        total_count,
    }
}

impl Collection {
    /// Searches and projects cards in a single pass with deterministic sorting and
    /// pagination.
    #[allow(clippy::too_many_arguments)]
    pub fn browse_cards(
        &self,
        query: &str,
        mode: SearchMode,
        sort: BrowserSortField,
        order: SortOrder,
        offset: usize,
        limit: Option<usize>,
        clock: &dyn Clock,
    ) -> MataResult<BrowsePage<CardBrowserRow>> {
        let use_smart_fts = mode == SearchMode::Smart && is_plain_text_query(query);
        let (matched_card_ids, note_rank): (Vec<i64>, Option<BTreeMap<i64, usize>>) =
            if use_smart_fts {
                let note_ids = self.search_text(query, SMART_SEARCH_LIMIT_MAX)?;
                if note_ids.is_empty() {
                    return Ok(BrowsePage {
                        rows: Vec::new(),
                        total_count: 0,
                    });
                }
                let rank: BTreeMap<i64, usize> = note_ids
                    .iter()
                    .enumerate()
                    .map(|(idx, &nid)| (nid, idx))
                    .collect();
                let mut stmt = self
                    .anki_conn
                    .prepare("SELECT id FROM cards WHERE nid = ?1 ORDER BY ord ASC, id ASC")?;
                let mut cids = Vec::new();
                for &nid in &note_ids {
                    let rows = stmt.query_map([nid], |r| r.get::<_, i64>(0))?;
                    for r in rows {
                        cids.push(r?);
                    }
                }
                (cids, Some(rank))
            } else {
                (self.find_cards(query, clock)?, None)
            };

        if matched_card_ids.is_empty() {
            return Ok(BrowsePage {
                rows: Vec::new(),
                total_count: 0,
            });
        }

        let crt = collection_crt_secs(&self.anki_conn)?;
        let deck_names = load_deck_names(&self.anki_conn)?;
        let notetype_names = load_notetype_names(&self.anki_conn)?;
        let template_names = load_template_names(&self.anki_conn)?;

        let mut stmt = self.anki_conn.prepare(
            "SELECT c.id, c.nid, c.did, c.ord, c.type, c.queue, c.due, c.ivl,
                    c.reps, c.lapses, c.flags, c.mod, n.mid, n.sfld, n.tags
             FROM cards c
             JOIN notes n ON n.id = c.nid
             WHERE c.id = ?1",
        )?;

        let mut rows = Vec::with_capacity(matched_card_ids.len());
        for cid in matched_card_ids {
            let row = stmt
                .query_row([cid], |r| {
                    let card_id: i64 = r.get(0)?;
                    let note_id: i64 = r.get(1)?;
                    let deck_id: i64 = r.get(2)?;
                    let ord: i64 = r.get(3)?;
                    let card_type: i64 = r.get(4)?;
                    let queue: i64 = r.get(5)?;
                    let due: i64 = r.get(6)?;
                    let ivl: i64 = r.get(7)?;
                    let reps: i64 = r.get(8)?;
                    let lapses: i64 = r.get(9)?;
                    let flags: i64 = r.get(10)?;
                    let mod_secs: i64 = r.get(11)?;
                    let notetype_id: i64 = r.get(12)?;
                    let sort_field = read_sort_field(r, 13)?;
                    let raw_tags: String = r.get(14)?;
                    Ok((
                        card_id,
                        note_id,
                        deck_id,
                        ord,
                        card_type,
                        queue,
                        due,
                        ivl,
                        reps,
                        lapses,
                        flags,
                        mod_secs,
                        notetype_id,
                        sort_field,
                        raw_tags,
                    ))
                })
                .optional()?;
            let Some((
                card_id,
                note_id,
                deck_id,
                ord,
                card_type,
                queue,
                due,
                ivl,
                reps,
                lapses,
                flags,
                mod_secs,
                notetype_id,
                sort_field,
                raw_tags,
            )) = row
            else {
                continue;
            };
            let deck_name = deck_names.get(&deck_id).cloned().unwrap_or_default();
            let notetype_name = notetype_names
                .get(&notetype_id)
                .cloned()
                .unwrap_or_default();
            let template_name = template_names
                .get(&(notetype_id, ord))
                .cloned()
                .unwrap_or_else(|| format!("Card {}", ord + 1));
            rows.push(CardBrowserRow {
                card_id,
                note_id,
                deck_id,
                deck_name,
                notetype_id,
                notetype_name,
                template_name,
                sort_field,
                tags: parse_anki_tags(&raw_tags),
                card_type,
                queue,
                flag: CardFlag::of(flags),
                due,
                due_kind: classify_due(card_type, due, crt),
                ivl,
                reps,
                lapses,
                mod_secs,
                created_secs: card_id / 1000,
            });
        }

        rows.sort_by(|a, b| {
            let primary = match sort {
                BrowserSortField::Relevance => {
                    if let Some(ref rank) = note_rank {
                        let ra = rank.get(&a.note_id).copied().unwrap_or(usize::MAX);
                        let rb = rank.get(&b.note_id).copied().unwrap_or(usize::MAX);
                        ra.cmp(&rb)
                    } else {
                        cmp_unicase(&a.sort_field, &b.sort_field)
                    }
                }
                BrowserSortField::SortField => cmp_unicase(&a.sort_field, &b.sort_field),
                BrowserSortField::Deck => cmp_unicase(&a.deck_name, &b.deck_name),
                BrowserSortField::Notetype => cmp_unicase(&a.notetype_name, &b.notetype_name),
                BrowserSortField::Due => due_sort_key(a).cmp(&due_sort_key(b)),
                BrowserSortField::Interval => a.ivl.cmp(&b.ivl),
                BrowserSortField::Lapses => a.lapses.cmp(&b.lapses),
                BrowserSortField::Reps => a.reps.cmp(&b.reps),
                BrowserSortField::Modified => a.mod_secs.cmp(&b.mod_secs),
                BrowserSortField::Created => a.created_secs.cmp(&b.created_secs),
                BrowserSortField::Flag => a.flag.bits().cmp(&b.flag.bits()),
            };
            apply_order(primary, order).then_with(|| a.card_id.cmp(&b.card_id))
        });

        Ok(paginate(rows, offset, limit))
    }

    /// Searches and projects notes (Notes mode) in a single pass with deterministic
    /// sorting and pagination.
    #[allow(clippy::too_many_arguments)]
    pub fn browse_notes(
        &self,
        query: &str,
        mode: SearchMode,
        sort: BrowserSortField,
        order: SortOrder,
        offset: usize,
        limit: Option<usize>,
        clock: &dyn Clock,
    ) -> MataResult<BrowsePage<NoteBrowserRow>> {
        let use_smart_fts = mode == SearchMode::Smart && is_plain_text_query(query);
        let (matched_note_ids, note_rank): (Vec<i64>, Option<BTreeMap<i64, usize>>) =
            if use_smart_fts {
                let ids = self.search_text(query, SMART_SEARCH_LIMIT_MAX)?;
                let rank = ids
                    .iter()
                    .enumerate()
                    .map(|(idx, &nid)| (nid, idx))
                    .collect();
                (ids, Some(rank))
            } else {
                (self.find_notes(query, clock)?, None)
            };

        if matched_note_ids.is_empty() {
            return Ok(BrowsePage {
                rows: Vec::new(),
                total_count: 0,
            });
        }

        let deck_names = load_deck_names(&self.anki_conn)?;
        let notetype_names = load_notetype_names(&self.anki_conn)?;

        let mut note_stmt = self
            .anki_conn
            .prepare("SELECT id, mid, sfld, tags, mod FROM notes WHERE id = ?1")?;
        let mut cards_stmt = self
            .anki_conn
            .prepare("SELECT did FROM cards WHERE nid = ?1 ORDER BY id ASC")?;

        let mut rows = Vec::with_capacity(matched_note_ids.len());
        for nid in matched_note_ids {
            let note_row = note_stmt
                .query_row([nid], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        read_sort_field(r, 2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .optional()?;
            let Some((note_id, notetype_id, sort_field, raw_tags, mod_secs)) = note_row else {
                continue;
            };
            let mut card_count = 0u32;
            let mut decks_for_note = BTreeSet::new();
            let card_rows = cards_stmt.query_map([note_id], |r| r.get::<_, i64>(0))?;
            for r in card_rows {
                let did = r?;
                card_count = card_count.saturating_add(1);
                if let Some(name) = deck_names.get(&did) {
                    decks_for_note.insert(name.clone());
                }
            }
            let notetype_name = notetype_names
                .get(&notetype_id)
                .cloned()
                .unwrap_or_default();
            rows.push(NoteBrowserRow {
                note_id,
                notetype_id,
                notetype_name,
                sort_field,
                tags: parse_anki_tags(&raw_tags),
                card_count,
                deck_names: decks_for_note.into_iter().collect(),
                mod_secs,
                created_secs: note_id / 1000,
            });
        }

        rows.sort_by(|a, b| {
            let primary = match sort {
                BrowserSortField::Relevance => {
                    if let Some(ref rank) = note_rank {
                        let ra = rank.get(&a.note_id).copied().unwrap_or(usize::MAX);
                        let rb = rank.get(&b.note_id).copied().unwrap_or(usize::MAX);
                        ra.cmp(&rb)
                    } else {
                        cmp_unicase(&a.sort_field, &b.sort_field)
                    }
                }
                BrowserSortField::SortField => cmp_unicase(&a.sort_field, &b.sort_field),
                BrowserSortField::Deck => cmp_unicase(
                    a.deck_names.first().map(String::as_str).unwrap_or(""),
                    b.deck_names.first().map(String::as_str).unwrap_or(""),
                ),
                BrowserSortField::Notetype => cmp_unicase(&a.notetype_name, &b.notetype_name),
                BrowserSortField::Modified => a.mod_secs.cmp(&b.mod_secs),
                BrowserSortField::Created => a.created_secs.cmp(&b.created_secs),
                // Card-only sort fields fall back to sort_field in Notes mode.
                BrowserSortField::Due
                | BrowserSortField::Interval
                | BrowserSortField::Lapses
                | BrowserSortField::Reps
                | BrowserSortField::Flag => cmp_unicase(&a.sort_field, &b.sort_field),
            };
            apply_order(primary, order).then_with(|| a.note_id.cmp(&b.note_id))
        });

        Ok(paginate(rows, offset, limit))
    }

    /// Detailed card inspector record: card state, human deck/notetype/template names,
    /// typed due, and full review history ordered chronologically (`revlog.id ASC`).
    pub fn card_info(&self, card_id: i64) -> MataResult<CardInfoRecord> {
        let card = self
            .get_card(card_id)?
            .ok_or_else(|| MataError::NotFound(format!("card {card_id}")))?;
        let crt = collection_crt_secs(&self.anki_conn)?;
        let deck_name: String = self
            .anki_conn
            .query_row(
                "SELECT name FROM decks WHERE id = ?1",
                [card.deck_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|n| human_deck_name(&n))
            .unwrap_or_default();
        let notetype_id: i64 = self.anki_conn.query_row(
            "SELECT mid FROM notes WHERE id = ?1",
            [card.note_id],
            |r| r.get(0),
        )?;
        let notetype_name: String = self
            .anki_conn
            .query_row(
                "SELECT name FROM notetypes WHERE id = ?1",
                [notetype_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_default();
        let template_name: String = self
            .anki_conn
            .query_row(
                "SELECT name FROM templates WHERE ntid = ?1 AND ord = ?2",
                (notetype_id, card.ord),
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| format!("Card {}", card.ord + 1));

        let revlog = {
            let mut stmt = self.anki_conn.prepare(
                "SELECT id, cid, usn, ease, ivl, lastIvl, factor, time, type
                 FROM revlog
                 WHERE cid = ?1
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([card_id], |r| {
                Ok(ReviewLogRecord {
                    id: r.get(0)?,
                    card_id: r.get(1)?,
                    usn: r.get(2)?,
                    ease: r.get(3)?,
                    ivl: r.get(4)?,
                    last_ivl: r.get(5)?,
                    factor: r.get(6)?,
                    time_ms: r.get(7)?,
                    rev_type: r.get(8)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let due_kind = classify_due(card.card_type, card.due, crt);
        Ok(CardInfoRecord {
            card,
            deck_name,
            notetype_name,
            template_name,
            due_kind,
            revlog,
        })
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
    fn plain_text_query_detection() {
        assert!(is_plain_text_query("hello"));
        assert!(is_plain_text_query("日本語 食べる"));
        assert!(!is_plain_text_query(""));
        assert!(!is_plain_text_query("   "));
        assert!(!is_plain_text_query("deck:Default"));
        assert!(!is_plain_text_query("tag:vocab"));
        assert!(!is_plain_text_query("-suspended"));
        assert!(!is_plain_text_query("foo OR bar"));
        assert!(!is_plain_text_query("foo AND bar"));
        assert!(!is_plain_text_query("\"exact phrase\""));
        assert!(!is_plain_text_query("cat*"));
    }

    #[test]
    fn browse_cards_and_notes_smart_search_sort_and_paginate() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(1);
        let mut col = Collection::open_in_memory(&clock)?;
        let jp_deck = col.create_deck("Japanese::Core", &clock)?.id;

        add_basic(
            &mut col,
            jp_deck,
            "<b>カタカナ</b>",
            "katakana",
            &["vocab"],
            &clock,
            &mut rng,
        )?;
        add_basic(
            &mut col,
            1,
            "Alpha",
            "first",
            &["english"],
            &clock,
            &mut rng,
        )?;

        // Smart mode matches hiragana against HTML-wrapped katakana via FTS5 folded index.
        let folded = col.browse_cards(
            "かたかな",
            SearchMode::Smart,
            BrowserSortField::Relevance,
            SortOrder::Asc,
            0,
            None,
            &clock,
        )?;
        assert_eq!(folded.total_count, 1);
        assert_eq!(folded.rows[0].sort_field, "カタカナ");
        assert_eq!(folded.rows[0].deck_name, "Japanese::Core");

        // Anki operator query routes through Anki syntax.
        let by_deck = col.browse_notes(
            "deck:Japanese::Core",
            SearchMode::Smart,
            BrowserSortField::SortField,
            SortOrder::Asc,
            0,
            None,
            &clock,
        )?;
        assert_eq!(by_deck.total_count, 1);
        assert_eq!(by_deck.rows[0].deck_names, vec!["Japanese::Core"]);
        assert_eq!(by_deck.rows[0].card_count, 1);

        // Empty query returns all sorted + paginated.
        let page = col.browse_cards(
            "",
            SearchMode::Smart,
            BrowserSortField::SortField,
            SortOrder::Asc,
            0,
            Some(1),
            &clock,
        )?;
        assert_eq!(page.total_count, 2);
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].sort_field, "Alpha");
        Ok(())
    }

    #[test]
    fn card_info_returns_names_due_kind_and_revlog() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(2);
        let mut col = Collection::open_in_memory(&clock)?;
        let (_, cid) = add_basic(&mut col, 1, "Q", "A", &[], &clock, &mut rng)?;

        col.commit_review(
            ReviewCommit {
                card_id: cid,
                now_epoch_ms: clock.now_epoch_ms() + 1000,
                ease: 3,
                kind: ReviewKind::Learning,
                time_ms: 1500,
                revlog_ivl: RevlogInterval::Days(1),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                next_card_type: 2,
                next_queue: 2,
                next_due: 5,
                next_ivl: 1,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )?;

        let info = col.card_info(cid)?;
        assert_eq!(info.deck_name, "Default");
        assert_eq!(info.revlog.len(), 1);
        assert_eq!(info.revlog[0].ease, 3);
        assert!(matches!(
            info.due_kind,
            DueKind::ReviewDay {
                days_since_crt: 5,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn browse_reads_numeric_sfld_stored_with_integer_or_real_affinity() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(9);
        let mut col = Collection::open_in_memory(&clock)?;

        // Anki Schema v18 declares `notes.sfld integer NOT NULL`, so SQLite stores
        // numeric sort fields as INTEGER / REAL rather than TEXT.
        add_basic(&mut col, 1, "42", "integer sfld", &[], &clock, &mut rng)?;
        add_basic(&mut col, 1, "3.14", "real sfld", &[], &clock, &mut rng)?;
        add_basic(&mut col, 1, "text", "text sfld", &[], &clock, &mut rng)?;

        let cards = col.browse_cards(
            "",
            SearchMode::Smart,
            BrowserSortField::SortField,
            SortOrder::Asc,
            0,
            None,
            &clock,
        )?;
        assert_eq!(cards.total_count, 3);
        let card_sflds: Vec<&str> = cards.rows.iter().map(|r| r.sort_field.as_str()).collect();
        assert!(card_sflds.contains(&"42"));
        assert!(card_sflds.contains(&"3.14"));
        assert!(card_sflds.contains(&"text"));

        let notes = col.browse_notes(
            "",
            SearchMode::Anki,
            BrowserSortField::SortField,
            SortOrder::Asc,
            0,
            None,
            &clock,
        )?;
        assert_eq!(notes.total_count, 3);
        let note_sflds: Vec<&str> = notes.rows.iter().map(|r| r.sort_field.as_str()).collect();
        assert!(note_sflds.contains(&"42"));
        assert!(note_sflds.contains(&"3.14"));
        assert!(note_sflds.contains(&"text"));
        Ok(())
    }
}
