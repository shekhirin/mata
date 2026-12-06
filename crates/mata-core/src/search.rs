use std::collections::{BTreeMap, BTreeSet};

use regex::{Regex, RegexBuilder};
use unicode_normalization::UnicodeNormalization;

use crate::collection::{ANKI_FIELD_SEPARATOR, Collection, parse_anki_tags};
use crate::error::{MataError, MataResult};
use crate::platform::Clock;
use crate::schema_proto::{deck_kind, decode_deck_kind};
use crate::schema11::human_deck_name;

pub const SEARCH_DEPTH_MAX: usize = 32;
pub const SEARCH_TOKENS_MAX: usize = 512;
pub const SEARCH_REGEX_SIZE_LIMIT: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Atom {
    ch: char,
    escaped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    LParen,
    RParen,
    Not,
    And,
    Or,
    Term(Vec<Atom>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StackOp {
    LParen,
    Not,
    And,
    Or,
}

impl StackOp {
    fn precedence(self) -> u8 {
        match self {
            // Upstream writes the terms into SQL verbatim, so SQL's precedence applies:
            // `a OR b c` is `a OR (b AND c)`.
            StackOp::Not => 3,
            StackOp::And => 2,
            StackOp::Or => 1,
            StackOp::LParen => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatternUnit {
    Star,
    Any,
    Lit(char),
}

#[derive(Debug, Clone)]
enum PatternMatch {
    Exact(String),
    Wildcard(Vec<PatternUnit>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdTarget {
    Mid,
    Cid,
    Nid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardIsState {
    New,
    Learn,
    Review,
    Suspended,
    Buried,
    /// Upstream `CardQueue::UserBuried` (-3).
    BuriedManually,
    /// Upstream `CardQueue::SchedBuried` (-2).
    BuriedSibling,
    Due,
}

/// A `prop:` comparison with the value typed as upstream's parser reads it, so a value
/// upstream rejects (`prop:ivl>1.5`, `prop:pos=-1`) cannot be represented.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PropKind {
    /// Days relative to today; only review and day-learning cards have a day due.
    Due(i32),
    Interval(u32),
    Reps(u32),
    Lapses(u32),
    Ease(f32),
    /// A new card's queue position.
    Position(u32),
    /// Days relative to today (0 = today, -1 = yesterday) of any revlog entry of the
    /// given kind.
    Rated(i32, RatingKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RatingKind {
    /// `prop:rated`: an answer button was pressed (`ease > 0`).
    AnyAnswerButton,
    /// `prop:resched`: a manual reschedule entry (`ease = 0`).
    ManualReschedule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone)]
enum Predicate {
    DeckCurrent,
    DeckFiltered,
    DeckHierarchy(String),
    DeckWildcard(Vec<PatternUnit>),
    TagNone,
    TagHierarchy(String),
    TagWildcard(Vec<PatternUnit>),
    NoteType(PatternMatch),
    CardTemplate(PatternMatch),
    CardOrdinal(i64),
    IdList(IdTarget, BTreeSet<i64>),
    IsState(CardIsState),
    Flag(i64),
    Prop(PropKind, PropOp),
    AddedDays(i64),
    RatedDays {
        days: i64,
        ease: Option<i64>,
    },
    EditedDays(i64),
    IntroducedDays(i64),
    Regex(Regex),
    Word(Regex),
    NoCombining(Vec<PatternUnit>),
    FieldLike {
        field_lower: String,
        pattern: Vec<PatternUnit>,
    },
    Unqualified(Vec<PatternUnit>),
}

#[derive(Debug, Clone)]
enum RpnOp {
    Pred(Predicate),
    Not,
    And,
    Or,
}

/// How a search may narrow the notes it evaluates. Either way the result is the same:
/// the raw text index only rules out notes the query cannot match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prefilter {
    RawIndex,
    #[cfg(test)]
    Off,
    /// A broken index that rules out every note, so tests prove they can see one.
    #[cfg(test)]
    Canary,
}

pub fn find_notes(col: &Collection, query: &str, clock: &dyn Clock) -> MataResult<Vec<i64>> {
    find_notes_with(col, query, clock, Prefilter::RawIndex)
}

pub fn find_cards(col: &Collection, query: &str, clock: &dyn Clock) -> MataResult<Vec<i64>> {
    find_cards_with(col, query, clock, Prefilter::RawIndex)
}

fn find_notes_with(
    col: &Collection,
    query: &str,
    clock: &dyn Clock,
    prefilter: Prefilter,
) -> MataResult<Vec<i64>> {
    let cards = evaluate_matching_cards(col, query, clock, prefilter)?;
    let notes: BTreeSet<i64> = cards.into_iter().map(|(_, nid)| nid).collect();
    Ok(notes.into_iter().collect())
}

fn find_cards_with(
    col: &Collection,
    query: &str,
    clock: &dyn Clock,
    prefilter: Prefilter,
) -> MataResult<Vec<i64>> {
    let cards = evaluate_matching_cards(col, query, clock, prefilter)?;
    let ids: BTreeSet<i64> = cards.into_iter().map(|(cid, _)| cid).collect();
    Ok(ids.into_iter().collect())
}

struct DeckSnap {
    name_lower: String,
    is_filtered: bool,
}

struct NotetypeSnap {
    name_lower: String,
    field_names_lower: Vec<String>,
    template_names_lower: Vec<String>,
}

struct NoteSnap {
    mid: i64,
    mod_secs: i64,
    tags_lower: Vec<String>,
    raw_fields: Vec<String>,
    sfld: String,
    flds: String,
    /// `sfld` and `flds` without combining marks, for `nc:`.
    nc_texts: Vec<String>,
}

struct CardSnap {
    id: i64,
    nid: i64,
    did: i64,
    ord: i64,
    card_type: i64,
    queue: i64,
    due: i64,
    ivl: i64,
    factor: i64,
    reps: i64,
    lapses: i64,
    flags: i64,
}

struct RevlogStats {
    min_id: i64,
    entries: Vec<(i64, i64)>,
}

struct SearchSnapshot {
    col_crt: i64,
    today_day: i64,
    today_start_ms: i64,
    now_secs: i64,
    current_deck_id: i64,
    current_deck_prefix: Option<String>,
    decks: BTreeMap<i64, DeckSnap>,
    notetypes: BTreeMap<i64, NotetypeSnap>,
    notes: BTreeMap<i64, NoteSnap>,
    cards: Vec<CardSnap>,
    revlog: BTreeMap<i64, RevlogStats>,
}

fn evaluate_matching_cards(
    col: &Collection,
    query: &str,
    clock: &dyn Clock,
    prefilter: Prefilter,
) -> MataResult<Vec<(i64, i64)>> {
    let tokens = lex_query(query)?;
    if tokens.is_empty() {
        return Ok(load_all_cards_only(col, None)?
            .into_iter()
            .map(|c| (c.id, c.nid))
            .collect());
    }

    let rpn = parse_rpn(&tokens)?;
    let needs_revlog = rpn.iter().any(|op| {
        matches!(
            op,
            RpnOp::Pred(
                Predicate::RatedDays { .. }
                    | Predicate::IntroducedDays(_)
                    | Predicate::Prop(PropKind::Rated(..), _)
            )
        )
    });
    let needs_nc = rpn
        .iter()
        .any(|op| matches!(op, RpnOp::Pred(Predicate::NoCombining(_))));

    let candidates = match prefilter {
        Prefilter::RawIndex => candidate_notes(col, &rpn)?,
        #[cfg(test)]
        Prefilter::Off => None,
        #[cfg(test)]
        Prefilter::Canary => candidate_notes(col, &rpn)?.map(|_| BTreeSet::new()),
    };
    let snap = load_snapshot(col, clock, needs_revlog, needs_nc, candidates.as_ref())?;
    let mut stack: Vec<bool> = Vec::with_capacity(SEARCH_DEPTH_MAX + 4);
    let mut matched = Vec::new();

    for card in &snap.cards {
        stack.clear();
        for op in &rpn {
            match op {
                RpnOp::Pred(pred) => {
                    stack.push(eval_predicate(pred, card, &snap));
                }
                RpnOp::Not => {
                    let top = stack.pop().ok_or_else(|| {
                        MataError::InvalidInput("invalid NOT expression".to_string())
                    })?;
                    stack.push(!top);
                }
                RpnOp::And => {
                    let rhs = stack.pop().ok_or_else(|| {
                        MataError::InvalidInput("invalid AND expression".to_string())
                    })?;
                    let lhs = stack.pop().ok_or_else(|| {
                        MataError::InvalidInput("invalid AND expression".to_string())
                    })?;
                    stack.push(lhs && rhs);
                }
                RpnOp::Or => {
                    let rhs = stack.pop().ok_or_else(|| {
                        MataError::InvalidInput("invalid OR expression".to_string())
                    })?;
                    let lhs = stack.pop().ok_or_else(|| {
                        MataError::InvalidInput("invalid OR expression".to_string())
                    })?;
                    stack.push(lhs || rhs);
                }
            }
        }
        if stack.len() != 1 {
            return Err(MataError::InvalidInput(
                "malformed search expression".to_string(),
            ));
        }
        if stack[0] {
            matched.push((card.id, card.nid));
        }
    }

    Ok(matched)
}

/// The index lookups that bound one subexpression of a query, planned before any runs
/// so that lookups whose result would be discarded never run.
enum Plan {
    /// Nothing: any note may match.
    Any,
    /// Only notes containing every run can match.
    Lookup(Vec<String>),
    And(Box<Plan>, Box<Plan>),
    Or(Box<Plan>, Box<Plan>),
}

impl Plan {
    /// Over-approximating keeps results identical: a predicate narrows only when every
    /// note it matches contains its literal runs, `AND` narrows by either side, `OR` by
    /// both, and `NOT` (whose complement no candidate set bounds) by neither.
    /// `None` for a malformed expression, which is left to the full evaluation so that
    /// it fails exactly as it always has.
    fn from_rpn(rpn: &[RpnOp]) -> Option<Plan> {
        let mut stack: Vec<Plan> = Vec::with_capacity(rpn.len());
        for op in rpn {
            let next = match op {
                RpnOp::Pred(pred) => {
                    let runs = indexed_runs(pred);
                    if runs.is_empty() {
                        Plan::Any
                    } else {
                        Plan::Lookup(runs)
                    }
                }
                RpnOp::Not => {
                    stack.pop()?;
                    Plan::Any
                }
                RpnOp::And | RpnOp::Or => {
                    let rhs = stack.pop()?;
                    let lhs = stack.pop()?;
                    match (op, lhs, rhs) {
                        (RpnOp::And, Plan::Any, other) | (RpnOp::And, other, Plan::Any) => other,
                        (RpnOp::And, lhs, rhs) => Plan::And(Box::new(lhs), Box::new(rhs)),
                        (_, Plan::Any, _) | (_, _, Plan::Any) => Plan::Any,
                        (_, lhs, rhs) => Plan::Or(Box::new(lhs), Box::new(rhs)),
                    }
                }
            };
            stack.push(next);
        }
        let [plan] = <[Plan; 1]>::try_from(stack).ok()?;
        Some(plan)
    }

    /// The notes this plan admits; never called on [`Plan::Any`], which `from_rpn`
    /// only produces at the root or as the root's whole answer.
    fn run(&self, conn: &rusqlite::Connection) -> MataResult<BTreeSet<i64>> {
        match self {
            Plan::Any => unreachable!("Plan::Any is folded away below the root"),
            Plan::Lookup(runs) => crate::format::search::notes_containing(conn, runs),
            Plan::And(lhs, rhs) => {
                let lhs = lhs.run(conn)?;
                if lhs.is_empty() {
                    return Ok(lhs);
                }
                let rhs = rhs.run(conn)?;
                Ok(lhs.intersection(&rhs).copied().collect())
            }
            Plan::Or(lhs, rhs) => {
                let mut lhs = lhs.run(conn)?;
                lhs.extend(rhs.run(conn)?);
                Ok(lhs)
            }
        }
    }
}

/// The notes a query can match at most, from the raw text index, or `None` when the
/// index cannot narrow it (see [`Plan::from_rpn`]) or may be stale.
fn candidate_notes(col: &Collection, rpn: &[RpnOp]) -> MataResult<Option<BTreeSet<i64>>> {
    let plan = match Plan::from_rpn(rpn) {
        None | Some(Plan::Any) => return Ok(None),
        Some(plan) => plan,
    };
    let conn = col.anki_connection();
    if !crate::format::search::raw_index_is_current(conn)? {
        return Ok(None);
    }
    Ok(Some(plan.run(conn)?))
}

/// Literal runs that every note `pred` matches contains in its
/// [`crate::format::search::raw_text`], long enough for a trigram lookup. Unqualified
/// terms match `sfld` or `flds` and field terms one field of `flds`, all
/// ASCII-lowercased as the runs are, so each run is a substring of the raw text. The
/// other text predicates see transformed text (`nc:` decomposes it, `re:` and `w:`
/// fold Unicode case) and narrow nothing.
fn indexed_runs(pred: &Predicate) -> Vec<String> {
    let units = match pred {
        Predicate::Unqualified(units) => units,
        Predicate::FieldLike { pattern, .. } => pattern,
        _ => return Vec::new(),
    };
    let mut runs = Vec::new();
    let mut run = String::new();
    // NUL ends a run too: a run's substrings are as valid a filter, and FTS5 query
    // strings are not NUL-safe.
    for unit in units.iter().chain([&PatternUnit::Star]) {
        match unit {
            PatternUnit::Lit(ch) if *ch != '\0' => run.push(*ch),
            PatternUnit::Lit(_) | PatternUnit::Star | PatternUnit::Any => {
                if run.chars().count() >= crate::format::search::TRIGRAM_CHARS {
                    runs.push(std::mem::take(&mut run));
                } else {
                    run.clear();
                }
            }
        }
    }
    runs
}

/// Ids as a JSON array, for `json_each` membership tests.
fn ids_json(ids: &BTreeSet<i64>) -> String {
    let joined: Vec<String> = ids.iter().map(i64::to_string).collect();
    format!("[{}]", joined.join(","))
}

/// Every card, or only the cards of `notes`.
fn load_all_cards_only(
    col: &Collection,
    notes: Option<&BTreeSet<i64>>,
) -> MataResult<Vec<CardSnap>> {
    let columns =
        "SELECT id, nid, did, ord, type, queue, due, ivl, factor, reps, lapses, flags FROM cards";
    let (sql, params) = match notes {
        None => (format!("{columns} ORDER BY id ASC"), Vec::new()),
        Some(ids) => (
            format!("{columns} WHERE nid IN (SELECT value FROM json_each(?1)) ORDER BY id ASC"),
            vec![ids_json(ids)],
        ),
    };
    let mut stmt = col.anki_connection().prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| {
        Ok(CardSnap {
            id: r.get(0)?,
            nid: r.get(1)?,
            did: r.get(2)?,
            ord: r.get(3)?,
            card_type: r.get(4)?,
            queue: r.get(5)?,
            due: r.get(6)?,
            ivl: r.get(7)?,
            factor: r.get(8)?,
            reps: r.get(9)?,
            lapses: r.get(10)?,
            flags: r.get(11)?,
        })
    })?;
    let mut cards = Vec::new();
    for r in rows {
        cards.push(r?);
    }
    Ok(cards)
}

fn load_snapshot(
    col: &Collection,
    clock: &dyn Clock,
    needs_revlog: bool,
    needs_nc: bool,
    candidates: Option<&BTreeSet<i64>>,
) -> MataResult<SearchSnapshot> {
    let conn = col.anki_connection();
    let col_crt: i64 = conn.query_row("SELECT crt FROM col WHERE id = 1", [], |r| r.get(0))?;
    let now_secs = clock.now_epoch_secs();
    let today_day = (now_secs - col_crt).div_euclid(86_400);
    let today_start_ms = (col_crt + today_day * 86_400) * 1_000;

    let mut decks = BTreeMap::new();
    {
        let mut stmt = conn.prepare("SELECT id, name, kind FROM decks")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        for row in rows {
            let (id, name, kind_blob) = row?;
            let is_filtered = matches!(
                decode_deck_kind(&kind_blob)?.kind,
                Some(deck_kind::Kind::Filtered(_))
            );
            decks.insert(
                id,
                DeckSnap {
                    name_lower: human_deck_name(&name).to_lowercase(),
                    is_filtered,
                },
            );
        }
    }

    let current_deck_id = col.current_deck_id();
    let current_deck_prefix = decks
        .get(&current_deck_id)
        .map(|d| format!("{}::", d.name_lower));

    let mut notetypes = BTreeMap::new();
    {
        let mut stmt = conn.prepare("SELECT id, name FROM notetypes")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, name) = row?;
            notetypes.insert(
                id,
                NotetypeSnap {
                    name_lower: name.to_lowercase(),
                    field_names_lower: Vec::new(),
                    template_names_lower: Vec::new(),
                },
            );
        }
    }
    {
        let mut stmt = conn.prepare("SELECT ntid, name FROM fields ORDER BY ntid ASC, ord ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (ntid, fname) = row?;
            if let Some(nt) = notetypes.get_mut(&ntid) {
                nt.field_names_lower.push(fname.to_lowercase());
            }
        }
    }
    {
        let mut stmt =
            conn.prepare("SELECT ntid, name FROM templates ORDER BY ntid ASC, ord ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (ntid, tname) = row?;
            if let Some(nt) = notetypes.get_mut(&ntid) {
                nt.template_names_lower.push(tname.to_lowercase());
            }
        }
    }

    let mut notes = BTreeMap::new();
    {
        let columns = "SELECT id, mid, mod, tags, flds, CAST(sfld AS TEXT) FROM notes";
        let (sql, params) = match candidates {
            None => (columns.to_string(), Vec::new()),
            Some(ids) => (
                format!("{columns} WHERE id IN (SELECT value FROM json_each(?1))"),
                vec![ids_json(ids)],
            ),
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        for row in rows {
            let (id, mid, mod_secs, tags_raw, flds_raw, sfld) = row?;
            let tags_lower: Vec<String> = parse_anki_tags(&tags_raw)
                .into_iter()
                .map(|t| t.to_lowercase())
                .collect();
            let raw_fields: Vec<String> = flds_raw
                .split(ANKI_FIELD_SEPARATOR)
                .map(str::to_string)
                .collect();
            let nc_texts = if needs_nc {
                vec![
                    strip_combining_marks(&sfld),
                    strip_combining_marks(&flds_raw),
                ]
            } else {
                Vec::new()
            };
            notes.insert(
                id,
                NoteSnap {
                    mid,
                    mod_secs,
                    tags_lower,
                    raw_fields,
                    sfld,
                    flds: flds_raw,
                    nc_texts,
                },
            );
        }
    }

    let cards = load_all_cards_only(col, candidates)?;

    let mut revlog: BTreeMap<i64, RevlogStats> = BTreeMap::new();
    if needs_revlog {
        let mut stmt = conn.prepare("SELECT id, cid, ease FROM revlog ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (rev_id, cid, ease) = row?;
            let entry = revlog.entry(cid).or_insert_with(|| RevlogStats {
                min_id: rev_id,
                entries: Vec::new(),
            });
            if rev_id < entry.min_id {
                entry.min_id = rev_id;
            }
            entry.entries.push((rev_id, ease));
        }
    }

    Ok(SearchSnapshot {
        col_crt,
        today_day,
        today_start_ms,
        now_secs,
        current_deck_id,
        current_deck_prefix,
        decks,
        notetypes,
        notes,
        cards,
        revlog,
    })
}

fn lex_query(query: &str) -> MataResult<Vec<Token>> {
    let chars: Vec<char> = query.chars().collect();
    let mut tokens = Vec::new();
    let mut current: Vec<Atom> = Vec::new();
    let mut had_quotes = false;
    let mut in_quote = false;
    let mut i = 0usize;

    let flush_term = |tokens: &mut Vec<Token>,
                      current: &mut Vec<Atom>,
                      had_quotes: &mut bool|
     -> MataResult<()> {
        if !current.is_empty() || *had_quotes {
            // Upstream takes bare `and`/`or` in any case as operators; quoting or
            // escaping makes them words.
            let word: Option<String> = (!*had_quotes && current.iter().all(|a| !a.escaped))
                .then(|| current.iter().map(|a| a.ch.to_ascii_lowercase()).collect());
            if word.as_deref() == Some("or") {
                tokens.push(Token::Or);
            } else if word.as_deref() == Some("and") {
                tokens.push(Token::And);
            } else {
                tokens.push(Token::Term(std::mem::take(current)));
            }
            current.clear();
            *had_quotes = false;
            if tokens.len() > SEARCH_TOKENS_MAX {
                return Err(MataError::BoundExceeded {
                    name: "search_tokens",
                    limit: SEARCH_TOKENS_MAX,
                });
            }
        }
        Ok(())
    };

    while i < chars.len() {
        let ch = chars[i];
        if in_quote {
            match ch {
                '"' => {
                    in_quote = false;
                    i += 1;
                }
                '\\' => {
                    i += 1;
                    if i >= chars.len() {
                        return Err(MataError::InvalidInput(
                            "trailing backslash inside quoted search term".to_string(),
                        ));
                    }
                    current.push(Atom {
                        ch: chars[i],
                        escaped: true,
                    });
                    i += 1;
                }
                other => {
                    current.push(Atom {
                        ch: other,
                        escaped: false,
                    });
                    i += 1;
                }
            }
            continue;
        }

        match ch {
            c if c.is_whitespace() => {
                flush_term(&mut tokens, &mut current, &mut had_quotes)?;
                i += 1;
            }
            '(' => {
                flush_term(&mut tokens, &mut current, &mut had_quotes)?;
                tokens.push(Token::LParen);
                if tokens.len() > SEARCH_TOKENS_MAX {
                    return Err(MataError::BoundExceeded {
                        name: "search_tokens",
                        limit: SEARCH_TOKENS_MAX,
                    });
                }
                i += 1;
            }
            ')' => {
                flush_term(&mut tokens, &mut current, &mut had_quotes)?;
                tokens.push(Token::RParen);
                if tokens.len() > SEARCH_TOKENS_MAX {
                    return Err(MataError::BoundExceeded {
                        name: "search_tokens",
                        limit: SEARCH_TOKENS_MAX,
                    });
                }
                i += 1;
            }
            '-' if current.is_empty()
                && !had_quotes
                && chars
                    .get(i + 1)
                    .is_some_and(|next| !next.is_whitespace() && *next != ')') =>
            {
                tokens.push(Token::Not);
                if tokens.len() > SEARCH_TOKENS_MAX {
                    return Err(MataError::BoundExceeded {
                        name: "search_tokens",
                        limit: SEARCH_TOKENS_MAX,
                    });
                }
                i += 1;
            }
            '"' => {
                in_quote = true;
                had_quotes = true;
                i += 1;
            }
            '\\' => {
                i += 1;
                // Whitespace ends an unquoted term, so upstream has nothing to escape.
                if i >= chars.len() || chars[i].is_whitespace() {
                    return Err(MataError::InvalidInput(
                        "undefined escape sequence in search query".to_string(),
                    ));
                }
                current.push(Atom {
                    ch: chars[i],
                    escaped: true,
                });
                i += 1;
            }
            other => {
                current.push(Atom {
                    ch: other,
                    escaped: false,
                });
                i += 1;
            }
        }
    }

    if in_quote {
        return Err(MataError::InvalidInput(
            "unclosed quote in search query".to_string(),
        ));
    }
    flush_term(&mut tokens, &mut current, &mut had_quotes)?;
    Ok(tokens)
}

fn parse_rpn(tokens: &[Token]) -> MataResult<Vec<RpnOp>> {
    let mut output: Vec<RpnOp> = Vec::with_capacity(tokens.len());
    let mut op_stack: Vec<StackOp> = Vec::with_capacity(SEARCH_DEPTH_MAX);
    let mut paren_depth = 0usize;
    let mut expect_operator = false;

    for (idx, token) in tokens.iter().enumerate() {
        let starts_operand = matches!(token, Token::Term(_) | Token::LParen | Token::Not);
        if expect_operator && starts_operand {
            push_binary_op(StackOp::And, &mut op_stack, &mut output)?;
            expect_operator = false;
        }

        match token {
            Token::Term(atoms) => {
                let pred = compile_predicate(atoms)?;
                output.push(RpnOp::Pred(pred));
                expect_operator = true;
            }
            Token::LParen => {
                paren_depth += 1;
                if paren_depth > SEARCH_DEPTH_MAX {
                    return Err(MataError::BoundExceeded {
                        name: "search_depth",
                        limit: SEARCH_DEPTH_MAX,
                    });
                }
                if matches!(tokens.get(idx + 1), Some(Token::RParen)) {
                    return Err(MataError::InvalidInput(
                        "empty parentheses '()' in search query".to_string(),
                    ));
                }
                op_stack.push(StackOp::LParen);
                expect_operator = false;
            }
            Token::RParen => {
                if !expect_operator || paren_depth == 0 {
                    return Err(MataError::InvalidInput(
                        "unexpected ')' in search query".to_string(),
                    ));
                }
                paren_depth -= 1;
                while let Some(op) = op_stack.pop() {
                    match op {
                        StackOp::LParen => break,
                        StackOp::Not => output.push(RpnOp::Not),
                        StackOp::And => output.push(RpnOp::And),
                        StackOp::Or => output.push(RpnOp::Or),
                    }
                }
                expect_operator = true;
            }
            Token::Not => {
                op_stack.push(StackOp::Not);
                expect_operator = false;
            }
            Token::And | Token::Or => {
                if !expect_operator {
                    return Err(MataError::InvalidInput(
                        "'and'/'or' must connect two search terms".to_string(),
                    ));
                }
                let op = if matches!(token, Token::And) {
                    StackOp::And
                } else {
                    StackOp::Or
                };
                push_binary_op(op, &mut op_stack, &mut output)?;
                expect_operator = false;
            }
        }
    }

    if paren_depth != 0 {
        return Err(MataError::InvalidInput(
            "unclosed '(' in search query".to_string(),
        ));
    }
    if !expect_operator {
        return Err(MataError::InvalidInput(
            "incomplete trailing operator in search query".to_string(),
        ));
    }

    while let Some(op) = op_stack.pop() {
        match op {
            StackOp::LParen => {
                return Err(MataError::InvalidInput(
                    "unclosed '(' in search query".to_string(),
                ));
            }
            StackOp::Not => output.push(RpnOp::Not),
            StackOp::And => output.push(RpnOp::And),
            StackOp::Or => output.push(RpnOp::Or),
        }
    }

    Ok(output)
}

fn push_binary_op(
    incoming: StackOp,
    op_stack: &mut Vec<StackOp>,
    output: &mut Vec<RpnOp>,
) -> MataResult<()> {
    while let Some(&top) = op_stack.last() {
        if top == StackOp::LParen || top.precedence() < incoming.precedence() {
            break;
        }
        let popped = op_stack
            .pop()
            .ok_or_else(|| MataError::InvalidInput("operator stack underflow".to_string()))?;
        match popped {
            StackOp::Not => output.push(RpnOp::Not),
            StackOp::And => output.push(RpnOp::And),
            StackOp::Or => output.push(RpnOp::Or),
            StackOp::LParen => unreachable!(),
        }
    }
    op_stack.push(incoming);
    Ok(())
}

fn atoms_to_string(atoms: &[Atom]) -> String {
    atoms.iter().map(|a| a.ch).collect()
}

fn atoms_to_regex_string(atoms: &[Atom]) -> String {
    let mut out = String::with_capacity(atoms.len());
    for atom in atoms {
        if atom.escaped && atom.ch != '"' {
            out.push('\\');
        }
        out.push(atom.ch);
    }
    out
}

fn atoms_has_unescaped_wildcard(atoms: &[Atom]) -> bool {
    atoms
        .iter()
        .any(|a| !a.escaped && (a.ch == '*' || a.ch == '_'))
}

fn compile_pattern_units_lower(atoms: &[Atom]) -> Vec<PatternUnit> {
    let mut units = Vec::with_capacity(atoms.len());
    for atom in atoms {
        if !atom.escaped && atom.ch == '*' {
            units.push(PatternUnit::Star);
        } else if !atom.escaped && atom.ch == '_' {
            units.push(PatternUnit::Any);
        } else {
            for lc in atom.ch.to_lowercase() {
                units.push(PatternUnit::Lit(lc));
            }
        }
    }
    units
}

fn compile_pattern_match(atoms: &[Atom]) -> PatternMatch {
    if atoms_has_unescaped_wildcard(atoms) {
        PatternMatch::Wildcard(compile_pattern_units_lower(atoms))
    } else {
        PatternMatch::Exact(atoms_to_string(atoms).to_lowercase())
    }
}

/// Upstream defines escapes only for characters with a meaning to its parser or its
/// wildcards; any other `\x` is a search error, not a literal.
fn check_escapes(atoms: &[Atom]) -> MataResult<()> {
    match atoms
        .iter()
        .find(|a| a.escaped && !matches!(a.ch, '\\' | '"' | ':' | '*' | '_' | '(' | ')' | '-'))
    {
        Some(a) => Err(MataError::InvalidInput(format!(
            "undefined escape sequence '\\{}' in search query",
            a.ch
        ))),
        None => Ok(()),
    }
}

/// SQLite `LIKE` units, as upstream's `to_sql` produces them: `*` any run, `_` one
/// character, everything else literal and folded for ASCII only (SQLite's default).
fn compile_like_units(atoms: &[Atom]) -> Vec<PatternUnit> {
    atoms
        .iter()
        .map(|a| match (a.escaped, a.ch) {
            (false, '*') => PatternUnit::Star,
            (false, '_') => PatternUnit::Any,
            (_, ch) => PatternUnit::Lit(ch.to_ascii_lowercase()),
        })
        .collect()
}

fn like_match(units: &[PatternUnit], text: &str) -> bool {
    wildcard_match(units, &text.to_ascii_lowercase())
}

/// Upstream wraps unqualified text in `%…%`.
fn like_contains(units: &[PatternUnit]) -> Vec<PatternUnit> {
    let mut out = Vec::with_capacity(units.len() + 2);
    out.push(PatternUnit::Star);
    out.extend_from_slice(units);
    out.push(PatternUnit::Star);
    out
}

fn compile_predicate(atoms: &[Atom]) -> MataResult<Predicate> {
    if let Some(colon_pos) = atoms.iter().position(|a| !a.escaped && a.ch == ':') {
        if colon_pos == 0 {
            return Err(MataError::InvalidInput(
                "a ':' in a search needs a keyword before it".to_string(),
            ));
        }
        let qual = atoms_to_string(&atoms[..colon_pos]).to_ascii_lowercase();
        let val_atoms = &atoms[colon_pos + 1..];
        let val_plain = atoms_to_string(val_atoms);
        // Only regexes keep their escapes for the regex engine.
        if qual != "re" {
            check_escapes(atoms)?;
        }

        return match qual.as_str() {
            "deck" => {
                let lower = val_plain.to_lowercase();
                if lower == "current" && !atoms_has_unescaped_wildcard(val_atoms) {
                    Ok(Predicate::DeckCurrent)
                } else if lower == "filtered" && !atoms_has_unescaped_wildcard(val_atoms) {
                    Ok(Predicate::DeckFiltered)
                } else if atoms_has_unescaped_wildcard(val_atoms) {
                    Ok(Predicate::DeckWildcard(compile_pattern_units_lower(
                        val_atoms,
                    )))
                } else {
                    Ok(Predicate::DeckHierarchy(lower))
                }
            }
            "tag" => {
                let lower = val_plain.to_lowercase();
                if lower == "none" && !atoms_has_unescaped_wildcard(val_atoms) {
                    Ok(Predicate::TagNone)
                } else if atoms_has_unescaped_wildcard(val_atoms) {
                    Ok(Predicate::TagWildcard(compile_pattern_units_lower(
                        val_atoms,
                    )))
                } else {
                    Ok(Predicate::TagHierarchy(lower))
                }
            }
            "note" => Ok(Predicate::NoteType(compile_pattern_match(val_atoms))),
            // Upstream reads a number as a 1-based template ordinal (0 counts as 1).
            "card" => match val_plain.parse::<u16>() {
                Ok(n) if atoms_to_regex_string(val_atoms) == val_plain => {
                    Ok(Predicate::CardOrdinal(i64::from(n.max(1) - 1)))
                }
                _ => Ok(Predicate::CardTemplate(compile_pattern_match(val_atoms))),
            },
            "mid" => Ok(Predicate::IdList(IdTarget::Mid, parse_id_list(&val_plain)?)),
            "cid" => Ok(Predicate::IdList(IdTarget::Cid, parse_id_list(&val_plain)?)),
            "nid" => Ok(Predicate::IdList(IdTarget::Nid, parse_id_list(&val_plain)?)),
            "is" => {
                let state = match val_plain.to_ascii_lowercase().as_str() {
                    "new" => CardIsState::New,
                    "learn" => CardIsState::Learn,
                    "review" => CardIsState::Review,
                    "suspended" => CardIsState::Suspended,
                    "buried" => CardIsState::Buried,
                    "buried-manually" => CardIsState::BuriedManually,
                    "buried-sibling" => CardIsState::BuriedSibling,
                    "due" => CardIsState::Due,
                    other => {
                        return Err(MataError::InvalidInput(format!(
                            "unknown is: state '{other}'"
                        )));
                    }
                };
                Ok(Predicate::IsState(state))
            }
            "flag" => {
                let flag_val: i64 = val_plain.parse().map_err(|_| {
                    MataError::InvalidInput(format!("invalid flag value '{val_plain}'"))
                })?;
                if !(0..=7).contains(&flag_val) {
                    return Err(MataError::InvalidInput(format!(
                        "flag must be 0..=7, got {flag_val}"
                    )));
                }
                Ok(Predicate::Flag(flag_val))
            }
            "prop" => parse_prop_predicate(&val_plain),
            "added" => {
                let days = parse_positive_days(&val_plain, "added")?;
                Ok(Predicate::AddedDays(days))
            }
            "edited" => {
                let days = parse_positive_days(&val_plain, "edited")?;
                Ok(Predicate::EditedDays(days))
            }
            "introduced" => {
                let days = parse_positive_days(&val_plain, "introduced")?;
                Ok(Predicate::IntroducedDays(days))
            }
            "rated" => {
                let (days_str, ease) = match val_plain.split_once(':') {
                    Some((d, e)) => {
                        let ease_val: i64 = e.parse().map_err(|_| {
                            MataError::InvalidInput(format!("invalid rated ease '{e}'"))
                        })?;
                        if !(1..=4).contains(&ease_val) {
                            return Err(MataError::InvalidInput(format!(
                                "rated ease must be 1..=4, got {ease_val}"
                            )));
                        }
                        (d, Some(ease_val))
                    }
                    None => (val_plain.as_str(), None),
                };
                let days = parse_positive_days(days_str, "rated")?;
                Ok(Predicate::RatedDays { days, ease })
            }
            "re" => {
                let pattern = atoms_to_regex_string(val_atoms);
                let regex = RegexBuilder::new(&pattern)
                    .case_insensitive(true)
                    .size_limit(SEARCH_REGEX_SIZE_LIMIT)
                    .build()
                    .map_err(|err| {
                        MataError::InvalidInput(format!("invalid regex '{pattern}': {err}"))
                    })?;
                Ok(Predicate::Regex(regex))
            }
            "w" => {
                let mut pattern = String::from(r"\b");
                for atom in val_atoms {
                    if !atom.escaped && atom.ch == '*' {
                        pattern.push_str(".*");
                    } else if !atom.escaped && atom.ch == '_' {
                        pattern.push('.');
                    } else {
                        let mut buf = [0u8; 4];
                        let s = atom.ch.encode_utf8(&mut buf);
                        pattern.push_str(&regex::escape(s));
                    }
                }
                pattern.push_str(r"\b");
                let regex = RegexBuilder::new(&pattern)
                    .case_insensitive(true)
                    .size_limit(SEARCH_REGEX_SIZE_LIMIT)
                    .build()
                    .map_err(|err| {
                        MataError::InvalidInput(format!("invalid word query '{val_plain}': {err}"))
                    })?;
                Ok(Predicate::Word(regex))
            }
            "nc" => {
                let stripped: Vec<Atom> = val_atoms
                    .iter()
                    .flat_map(|a| {
                        strip_combining_marks(&a.ch.to_string())
                            .chars()
                            .map(|ch| Atom {
                                ch,
                                escaped: a.escaped,
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect();
                Ok(Predicate::NoCombining(like_contains(&compile_like_units(
                    &stripped,
                ))))
            }
            _ => Ok(Predicate::FieldLike {
                field_lower: atoms_to_string(&atoms[..colon_pos]).to_lowercase(),
                pattern: compile_like_units(val_atoms),
            }),
        };
    }

    check_escapes(atoms)?;
    Ok(Predicate::Unqualified(like_contains(&compile_like_units(
        atoms,
    ))))
}

fn parse_id_list(raw: &str) -> MataResult<BTreeSet<i64>> {
    if raw.trim().is_empty() {
        return Err(MataError::InvalidInput(
            "id qualifier cannot be empty".to_string(),
        ));
    }
    let mut ids = BTreeSet::new();
    for part in raw.split(',') {
        let id: i64 = part.trim().parse().map_err(|_| {
            MataError::InvalidInput(format!("invalid integer id '{part}' in search query"))
        })?;
        ids.insert(id);
    }
    Ok(ids)
}

fn parse_positive_days(raw: &str, name: &str) -> MataResult<i64> {
    let days: i64 = raw
        .parse()
        .map_err(|_| MataError::InvalidInput(format!("invalid {name}: day count '{raw}'")))?;
    if days < 1 {
        return Err(MataError::InvalidInput(format!(
            "{name}: day count must be >= 1, got {days}"
        )));
    }
    Ok(days)
}

/// Upstream's `prop:` grammar: a case-sensitive property name, the longest comparison
/// operator at that point, then a value parsed as the property's type with nothing
/// trimmed.
fn parse_prop_predicate(raw: &str) -> MataResult<Predicate> {
    const OPS: [(&str, PropOp); 6] = [
        ("<=", PropOp::Le),
        (">=", PropOp::Ge),
        ("!=", PropOp::Ne),
        ("=", PropOp::Eq),
        ("<", PropOp::Lt),
        (">", PropOp::Gt),
    ];
    let name_end = raw.find(['<', '>', '=', '!']).unwrap_or(raw.len());
    let (name, rest) = raw.split_at(name_end);
    let Some((op, value)) = OPS
        .iter()
        .find_map(|(sym, op)| rest.strip_prefix(sym).map(|value| (*op, value)))
    else {
        return Err(MataError::InvalidInput(format!(
            "missing comparison operator in prop:{raw}"
        )));
    };
    let invalid = |expected: &str| {
        MataError::InvalidInput(format!("prop:{raw}: expected {expected}, got '{value}'"))
    };
    let non_positive_days = || -> MataResult<i32> {
        match value.parse::<i32>() {
            Ok(days) if days <= 0 => Ok(days),
            _ => Err(invalid("a whole number <= 0")),
        }
    };
    let whole = || {
        value
            .parse::<u32>()
            .map_err(|_| invalid("a whole number >= 0"))
    };
    let kind = match name {
        "due" => PropKind::Due(value.parse().map_err(|_| invalid("a whole number"))?),
        "ivl" => PropKind::Interval(whole()?),
        "reps" => PropKind::Reps(whole()?),
        "lapses" => PropKind::Lapses(whole()?),
        "pos" => PropKind::Position(whole()?),
        "ease" => match value.parse::<f32>() {
            Ok(ease) if ease.is_finite() => PropKind::Ease(ease),
            _ => return Err(invalid("a finite number")),
        },
        "rated" => PropKind::Rated(non_positive_days()?, RatingKind::AnyAnswerButton),
        "resched" => PropKind::Rated(non_positive_days()?, RatingKind::ManualReschedule),
        other => {
            return Err(MataError::InvalidInput(format!(
                "unknown prop field '{other}'"
            )));
        }
    };
    Ok(Predicate::Prop(kind, op))
}

fn eval_predicate(pred: &Predicate, card: &CardSnap, snap: &SearchSnapshot) -> bool {
    match pred {
        Predicate::DeckCurrent => {
            if card.did == snap.current_deck_id {
                return true;
            }
            if let Some(ref prefix) = snap.current_deck_prefix
                && let Some(deck) = snap.decks.get(&card.did)
            {
                return deck.name_lower.starts_with(prefix);
            }
            false
        }
        Predicate::DeckFiltered => snap.decks.get(&card.did).is_some_and(|d| d.is_filtered),
        Predicate::DeckHierarchy(target) => snap.decks.get(&card.did).is_some_and(|d| {
            d.name_lower == *target
                || (d.name_lower.starts_with(target)
                    && d.name_lower[target.len()..].starts_with("::"))
        }),
        Predicate::DeckWildcard(units) => snap
            .decks
            .get(&card.did)
            .is_some_and(|d| wildcard_match(units, &d.name_lower)),
        Predicate::TagNone => snap
            .notes
            .get(&card.nid)
            .is_some_and(|n| n.tags_lower.is_empty()),
        Predicate::TagHierarchy(target) => snap.notes.get(&card.nid).is_some_and(|n| {
            n.tags_lower.iter().any(|t| {
                t == target || (t.starts_with(target) && t[target.len()..].starts_with("::"))
            })
        }),
        Predicate::TagWildcard(units) => snap
            .notes
            .get(&card.nid)
            .is_some_and(|n| n.tags_lower.iter().any(|t| wildcard_match(units, t))),
        Predicate::NoteType(pat) => snap.notes.get(&card.nid).is_some_and(|n| {
            snap.notetypes
                .get(&n.mid)
                .is_some_and(|nt| pattern_matches(pat, &nt.name_lower))
        }),
        Predicate::CardOrdinal(ord) => card.ord == *ord,
        Predicate::CardTemplate(pat) => snap.notes.get(&card.nid).is_some_and(|n| {
            snap.notetypes.get(&n.mid).is_some_and(|nt| {
                nt.template_names_lower
                    .get(card.ord.max(0) as usize)
                    .is_some_and(|tname| pattern_matches(pat, tname))
            })
        }),
        Predicate::IdList(target, ids) => match target {
            IdTarget::Cid => ids.contains(&card.id),
            IdTarget::Nid => ids.contains(&card.nid),
            IdTarget::Mid => snap
                .notes
                .get(&card.nid)
                .is_some_and(|n| ids.contains(&n.mid)),
        },
        Predicate::IsState(state) => match state {
            CardIsState::New => card.card_type == 0,
            CardIsState::Learn => card.card_type == 1 || card.card_type == 3,
            CardIsState::Review => card.card_type == 2,
            CardIsState::Suspended => card.queue == -1,
            CardIsState::Buried => card.queue == -2 || card.queue == -3,
            CardIsState::BuriedManually => card.queue == -3,
            CardIsState::BuriedSibling => card.queue == -2,
            CardIsState::Due => {
                ((card.queue == 2 || card.queue == 3) && card.due <= snap.today_day)
                    || (card.queue == 1 && card.due <= snap.now_secs)
            }
        },
        Predicate::Flag(expected) => (card.flags & 7) == *expected,
        Predicate::Prop(kind, op) => eval_prop(card, snap, *kind, *op),
        Predicate::AddedDays(days) => {
            let cutoff_ms = snap
                .today_start_ms
                .saturating_sub(days.saturating_sub(1).saturating_mul(86_400_000));
            card.id >= cutoff_ms
        }
        Predicate::EditedDays(days) => {
            let cutoff_secs = snap.col_crt.saturating_add(
                snap.today_day
                    .saturating_sub(days.saturating_sub(1))
                    .saturating_mul(86_400),
            );
            snap.notes
                .get(&card.nid)
                .is_some_and(|n| n.mod_secs >= cutoff_secs)
        }
        Predicate::RatedDays { days, ease } => {
            let cutoff_ms = snap
                .today_start_ms
                .saturating_sub(days.saturating_sub(1).saturating_mul(86_400_000));
            snap.revlog.get(&card.id).is_some_and(|stats| {
                // Without a button, upstream counts answers only (`ease > 0`), not
                // manual reschedules.
                stats.entries.iter().any(|&(rev_id, r_ease)| {
                    rev_id >= cutoff_ms && ease.map_or(r_ease > 0, |e| e == r_ease)
                })
            })
        }
        Predicate::IntroducedDays(days) => {
            let cutoff_ms = snap
                .today_start_ms
                .saturating_sub(days.saturating_sub(1).saturating_mul(86_400_000));
            snap.revlog
                .get(&card.id)
                .is_some_and(|stats| stats.min_id >= cutoff_ms)
        }
        // Upstream runs regexes over the raw `flds` column: HTML included, fields joined
        // by the 0x1f separator.
        Predicate::Regex(re) | Predicate::Word(re) => snap
            .notes
            .get(&card.nid)
            .is_some_and(|n| re.is_match(&n.flds)),
        Predicate::NoCombining(units) => snap
            .notes
            .get(&card.nid)
            .is_some_and(|n| n.nc_texts.iter().any(|t| like_match(units, t))),
        Predicate::FieldLike {
            field_lower,
            pattern,
        } => snap.notes.get(&card.nid).is_some_and(|n| {
            snap.notetypes.get(&n.mid).is_some_and(|nt| {
                nt.field_names_lower
                    .iter()
                    .position(|name| name == field_lower)
                    .and_then(|idx| n.raw_fields.get(idx))
                    .is_some_and(|val| like_match(pattern, val))
            })
        }),
        // `sfld LIKE … OR flds LIKE …`, on the stored columns.
        Predicate::Unqualified(units) => snap
            .notes
            .get(&card.nid)
            .is_some_and(|n| like_match(units, &n.sfld) || like_match(units, &n.flds)),
    }
}

fn compare<T: PartialOrd>(lhs: T, op: PropOp, rhs: T) -> bool {
    match op {
        PropOp::Eq => lhs == rhs,
        PropOp::Ne => lhs != rhs,
        PropOp::Lt => lhs < rhs,
        PropOp::Le => lhs <= rhs,
        PropOp::Gt => lhs > rhs,
        PropOp::Ge => lhs >= rhs,
    }
}

const DAY_MS: i64 = 86_400_000;

fn eval_prop(card: &CardSnap, snap: &SearchSnapshot, kind: PropKind, op: PropOp) -> bool {
    match kind {
        PropKind::Due(days) => {
            (card.queue == 2 || card.queue == 3)
                && compare(card.due - snap.today_day, op, i64::from(days))
        }
        PropKind::Interval(n) => compare(card.ivl, op, i64::from(n)),
        PropKind::Reps(n) => compare(card.reps, op, i64::from(n)),
        PropKind::Lapses(n) => compare(card.lapses, op, i64::from(n)),
        PropKind::Ease(ease) => {
            let rhs_permille = (f64::from(ease) * 1000.0).round() as i64;
            compare(card.factor, op, rhs_permille)
        }
        PropKind::Position(pos) => card.card_type == 0 && compare(card.due, op, i64::from(pos)),
        PropKind::Rated(days, rating) => {
            // Day `days` spans [start, end): upstream's `next_day_at + 86400 * days`
            // cutoffs, with today starting at `today_start_ms`.
            let start = snap
                .today_start_ms
                .saturating_add(i64::from(days).saturating_mul(DAY_MS));
            let end = start.saturating_add(DAY_MS);
            let in_range = |id: i64| match op {
                PropOp::Gt => id >= end,
                PropOp::Ge => id >= start,
                PropOp::Lt => id < start,
                PropOp::Le => id < end,
                PropOp::Eq => (start..end).contains(&id),
                PropOp::Ne => !(start..end).contains(&id),
            };
            snap.revlog.get(&card.id).is_some_and(|stats| {
                stats.entries.iter().any(|&(id, ease)| {
                    let kind_matches = match rating {
                        RatingKind::AnyAnswerButton => ease > 0,
                        RatingKind::ManualReschedule => ease == 0,
                    };
                    kind_matches && in_range(id)
                })
            })
        }
    }
}

fn pattern_matches(pat: &PatternMatch, text_lower: &str) -> bool {
    match pat {
        PatternMatch::Exact(expected) => text_lower == expected,
        PatternMatch::Wildcard(units) => wildcard_match(units, text_lower),
    }
}

fn wildcard_match(units: &[PatternUnit], text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut p = 0usize;
    let mut t = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;

    while t < chars.len() {
        if p < units.len() && units[p] == PatternUnit::Star {
            star_p = Some(p);
            star_t = t;
            p += 1;
        } else if p < units.len()
            && (units[p] == PatternUnit::Any || units[p] == PatternUnit::Lit(chars[t]))
        {
            p += 1;
            t += 1;
        } else if let Some(sp) = star_p {
            star_t += 1;
            t = star_t;
            p = sp + 1;
        } else {
            return false;
        }
    }

    while p < units.len() && units[p] == PatternUnit::Star {
        p += 1;
    }

    p == units.len()
}

/// Upstream's `without_combining`: compatibility decomposition, marks dropped.
fn strip_combining_marks(input: &str) -> String {
    input
        .nfkd()
        .filter(|ch| !unicode_normalization::char::is_combining_mark(*ch))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{NewNote, ReviewCommit, TemplateSpec};
    use crate::platform::{DeterministicClock, DeterministicRng, Rng};
    use crate::revlog::{ReviewKind, RevlogInterval};

    /// Seeds of the prefilter property test; each builds its own collection.
    const PREFILTER_SEEDS: u64 = 48;
    const PREFILTER_NOTES: u64 = 40;
    const PREFILTER_QUERIES: u64 = 60;
    /// Field text and query terms share an alphabet, so terms hit and miss often. It
    /// has case pairs inside and outside ASCII (only ASCII folds in `LIKE`), HTML, a
    /// decomposable letter for `nc:`, and wildcard characters.
    const PREFILTER_ALPHABET: &[&str] = &[
        "a", "b", "c", "ab", "abc", "A", "B", "é", "É", "ß", "1", "<b>", "</b>", "_", "*", " ",
    ];
    const TERM_ALPHABET: &[&str] = &[
        "a", "b", "c", "ab", "abc", "bc", "A", "B", "é", "É", "ß", "1", "<b>", "*", "_", r"\*",
        r"\_",
    ];

    fn pick<'a>(rng: &mut DeterministicRng, items: &[&'a str]) -> &'a str {
        let len = u64::try_from(items.len()).unwrap_or(u64::MAX);
        let index = usize::try_from(rng.next_u64() % len).unwrap_or(0);
        items[index]
    }

    fn below(rng: &mut DeterministicRng, bound: u64) -> u64 {
        rng.next_u64() % bound
    }

    fn random_text(rng: &mut DeterministicRng, max_parts: u64) -> String {
        (0..below(rng, max_parts + 1))
            .map(|_| pick(rng, PREFILTER_ALPHABET))
            .collect()
    }

    fn random_term(rng: &mut DeterministicRng) -> String {
        let word: String = (0..1 + below(rng, 4))
            .map(|_| pick(rng, TERM_ALPHABET))
            .collect();
        let word = if word.contains(' ') {
            format!("\"{word}\"")
        } else {
            word
        };
        match below(rng, 10) {
            0 => format!("front:*{word}*"),
            1 => format!("back:{word}"),
            2 => format!("nc:{word}"),
            3 => format!("re:{word}"),
            4 => format!("w:{word}"),
            5 => "is:new".to_string(),
            6 => format!("third:*{word}"),
            _ => word,
        }
    }

    fn random_query(rng: &mut DeterministicRng) -> String {
        let mut query = String::new();
        for index in 0..1 + below(rng, 3) {
            if index > 0 {
                query.push_str(if below(rng, 3) == 0 { " OR " } else { " " });
            }
            if below(rng, 5) == 0 {
                query.push('-');
            }
            if below(rng, 4) == 0 {
                query.push_str(&format!("({} OR {})", random_term(rng), random_term(rng)));
            } else {
                query.push_str(&random_term(rng));
            }
        }
        query
    }

    /// Notes of two notetypes, then edits, deletes and a numeric sort field written
    /// behind the collection's back, so the index has been maintained, not just built.
    fn random_collection(
        seed: u64,
        clock: &DeterministicClock,
    ) -> MataResult<(Collection, DeterministicRng)> {
        let mut rng = DeterministicRng::from_seed(seed);
        let mut col = Collection::open_in_memory(clock)?;
        let deck = col.create_deck("Deck", clock)?;
        let template = TemplateSpec {
            name: "Card".to_string(),
            qfmt: "{{Front}}".to_string(),
            afmt: "{{Back}}".to_string(),
        };
        let basic = col.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            std::slice::from_ref(&template),
            clock,
        )?;
        let three = col.create_notetype(
            "Three",
            &["Front".to_string(), "Back".to_string(), "Third".to_string()],
            std::slice::from_ref(&template),
            clock,
        )?;
        let mut notes = Vec::new();
        for _ in 0..PREFILTER_NOTES {
            let notetype = if below(&mut rng, 2) == 0 {
                &basic
            } else {
                &three
            };
            let mut fields: Vec<String> = notetype
                .fields
                .iter()
                .map(|_| random_text(&mut rng, 6))
                .collect();
            fields[0] = format!("{}{}", pick(&mut rng, PREFILTER_ALPHABET), fields[0]);
            let (note, _) = col.add_note(
                &NewNote {
                    deck_id: deck.id,
                    notetype_id: notetype.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                clock,
                &mut rng,
            )?;
            notes.push((note.id, fields.len()));
        }
        for &(note_id, field_count) in &notes {
            match below(&mut rng, 8) {
                0 => {
                    let fields: Vec<String> =
                        (0..field_count).map(|_| random_text(&mut rng, 6)).collect();
                    col.update_note_fields(note_id, &fields, clock)?;
                }
                1 => {
                    col.delete_notes(&[note_id], clock)?;
                }
                2 => {
                    col.anki_connection().execute(
                        "UPDATE notes SET sfld = ?1 WHERE id = ?2",
                        (i64::try_from(below(&mut rng, 200)).unwrap_or(0), note_id),
                    )?;
                }
                _ => {}
            }
        }
        Ok((col, rng))
    }

    #[test]
    fn raw_index_prefilter_never_changes_results() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut narrowed = 0u64;
        let mut canary_caught = 0u64;
        for seed in 0..PREFILTER_SEEDS {
            let (col, mut rng) = random_collection(seed, &clock)?;
            for _ in 0..PREFILTER_QUERIES {
                let query = random_query(&mut rng);
                let plain = find_cards_with(&col, &query, &clock, Prefilter::Off);
                let fast = find_cards_with(&col, &query, &clock, Prefilter::RawIndex);
                assert_eq!(
                    format!("{fast:?}"),
                    format!("{plain:?}"),
                    "seed {seed} query {query:?}"
                );
                let plain_notes = find_notes_with(&col, &query, &clock, Prefilter::Off);
                let fast_notes = find_notes_with(&col, &query, &clock, Prefilter::RawIndex);
                assert_eq!(
                    format!("{fast_notes:?}"),
                    format!("{plain_notes:?}"),
                    "seed {seed} query {query:?}"
                );
                if let Ok(rpn) = lex_query(&query).and_then(|tokens| parse_rpn(&tokens))
                    && candidate_notes(&col, &rpn)?.is_some()
                {
                    narrowed += 1;
                }
                let canary = find_cards_with(&col, &query, &clock, Prefilter::Canary);
                if matches!((&plain, &canary), (Ok(p), Ok(c)) if p != c) {
                    canary_caught += 1;
                }
            }
        }
        // The comparison is only as strong as the queries the index narrows and the
        // broken index it would catch.
        assert!(
            narrowed > PREFILTER_SEEDS * PREFILTER_QUERIES / 8,
            "narrowed {narrowed}"
        );
        assert!(canary_caught > 0, "canary caught {canary_caught}");
        Ok(())
    }

    #[test]
    fn raw_index_is_bypassed_after_another_connection_writes() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(7);
        let dir =
            std::env::temp_dir().join(format!("mata-search-prefilter-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let anki_path = dir.join("collection.anki2");
        let mut col = Collection::open_files(&anki_path, &dir.join("mata_state.db"), &clock)?;
        let deck = col.create_deck("Deck", &clock)?;
        let notetype = col.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let (note, _) = col.add_note(
            &NewNote {
                deck_id: deck.id,
                notetype_id: notetype.id,
                fields: &["apple".to_string(), "pie".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        assert!(crate::format::search::raw_index_is_current(
            col.anki_connection()
        )?);
        assert_eq!(col.find_notes("apple", &clock)?, vec![note.id]);

        // Anki itself, writing the same file without the layer's triggers.
        let other = rusqlite::Connection::open(&anki_path)?;
        other.execute(
            "UPDATE notes SET flds = ?1, sfld = 'banana' WHERE id = ?2",
            ("banana\u{1f}split", note.id),
        )?;
        drop(other);

        assert!(!crate::format::search::raw_index_is_current(
            col.anki_connection()
        )?);
        assert_eq!(col.find_notes("banana", &clock)?, vec![note.id]);
        assert!(col.find_notes("apple", &clock)?.is_empty());

        crate::format::convert(col.anki_connection())?;
        assert!(crate::format::search::raw_index_is_current(
            col.anki_connection()
        )?);
        assert_eq!(col.find_notes("banana", &clock)?, vec![note.id]);
        drop(col);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn raw_index_is_bypassed_while_a_replaced_database_is_unadopted() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let (mut col, _) = random_collection(3, &clock)?;
        let before = crate::sync_support::CollectionSnapshot::take(&col)?;
        let anki_before = crate::sync_support::export_sqlite_bytes(&col)?;
        let layer_before = crate::format::export_layer_bytes(col.anki_connection())?;
        col.anki_connection()
            .execute("UPDATE notes SET flds = 'zebra' || char(31)", [])?;
        let all = find_notes_with(&col, "", &clock, Prefilter::Off)?;
        assert_eq!(col.find_notes("zebra", &clock)?, all);
        assert!(crate::format::search::raw_index_is_current(
            col.anki_connection()
        )?);

        // Each half of a snapshot restore on its own, without the adopt that follows.
        crate::format::restore_layer_bytes(col.anki_connection_mut(), &layer_before)?;
        assert!(!crate::format::search::raw_index_is_current(
            col.anki_connection()
        )?);
        assert_eq!(col.find_notes("zebra", &clock)?, all);
        crate::format::convert(col.anki_connection())?;
        assert!(crate::format::search::raw_index_is_current(
            col.anki_connection()
        )?);
        {
            let source = crate::schema::open_anki_image(&anki_before)?;
            let backup = rusqlite::backup::Backup::new(&source, col.anki_connection_mut())?;
            backup.run_to_completion(1024, std::time::Duration::ZERO, None)?;
        }
        assert!(!crate::format::search::raw_index_is_current(
            col.anki_connection()
        )?);
        assert!(col.find_notes("zebra", &clock)?.is_empty());

        before.restore(&mut col)?;
        assert!(crate::format::search::raw_index_is_current(
            col.anki_connection()
        )?);
        assert!(col.find_notes("zebra", &clock)?.is_empty());
        Ok(())
    }

    #[test]
    fn indexed_runs_are_the_long_literal_runs() -> MataResult<()> {
        let runs = |query: &str| -> MataResult<Vec<Vec<String>>> {
            let rpn = parse_rpn(&lex_query(query)?)?;
            Ok(rpn
                .iter()
                .filter_map(|op| match op {
                    RpnOp::Pred(pred) => Some(indexed_runs(pred)),
                    _ => None,
                })
                .collect())
        };
        assert_eq!(runs("ABcd")?, vec![vec!["abcd".to_string()]]);
        assert_eq!(runs("ab")?, vec![Vec::<String>::new()]);
        assert_eq!(
            runs("abc*de_fgh")?,
            vec![vec!["abc".to_string(), "fgh".to_string()]]
        );
        assert_eq!(runs(r"ab\*c")?, vec![vec!["ab*c".to_string()]]);
        assert_eq!(runs("front:ÉCOLE")?, vec![vec!["École".to_string()]]);
        assert_eq!(
            runs("nc:abcd re:abcd w:abcd")?,
            vec![Vec::<String>::new(); 3]
        );
        Ok(())
    }

    /// Expected sets come from upstream Anki 26.9.4 on the same cards and revlog
    /// (`find_cards` in the pinned oracle).
    #[test]
    fn prop_pos_rated_resched_and_buried_kinds_match_upstream() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(7);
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
        let mut cards = Vec::new();
        for i in 0..8 {
            let (_, c) = col.add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: nt.id,
                    fields: &[format!("w{i}"), "b".to_string()],
                    tags: &[],
                    allow_duplicate: false,
                },
                &clock,
                &mut rng,
            )?;
            cards.push(c[0].id);
        }
        let conn = col.anki_connection();
        for (i, &cid) in cards.iter().enumerate() {
            conn.execute(
                "UPDATE cards SET due = ?1 WHERE id = ?2",
                (i as i64 + 1, cid),
            )?;
        }
        conn.execute("UPDATE cards SET queue = -3 WHERE id = ?1", [cards[1]])?;
        conn.execute("UPDATE cards SET queue = -2 WHERE id = ?1", [cards[2]])?;

        let crt: i64 = conn.query_row("SELECT crt FROM col", [], |r| r.get(0))?;
        let today = (clock.now_epoch_secs() - crt).div_euclid(86_400);
        let next_day_ms = (crt + (today + 1) * 86_400) * 1_000;
        // card index -> (days ago, revlog type, ease)
        let entries = [
            (0, 0, 1, 3),
            (1, 1, 1, 3),
            (2, 2, 1, 1),
            (3, 0, 4, 0),
            (4, 1, 4, 0),
            (5, 0, 3, 0),
            (6, 5, 1, 4),
        ];
        for (i, ago, kind, ease) in entries {
            let id = next_day_ms - ago * 86_400_000 - 3_600_000 + i as i64;
            conn.execute(
                "INSERT INTO revlog VALUES (?1, ?2, -1, ?3, 1, 0, 2500, 1000, ?4)",
                (id, cards[i], ease, kind),
            )?;
        }

        let found = |q: &str| -> MataResult<Vec<usize>> {
            let ids = col.find_cards(q, &clock)?;
            Ok(cards
                .iter()
                .enumerate()
                .filter(|(_, c)| ids.contains(c))
                .map(|(i, _)| i)
                .collect())
        };
        let expected: &[(&str, &[usize])] = &[
            ("is:buried-manually", &[1]),
            ("is:buried-sibling", &[2]),
            ("is:buried", &[1, 2]),
            ("prop:pos<=3", &[0, 1, 2]),
            ("prop:pos=2", &[1]),
            ("prop:pos!=3", &[0, 1, 3, 4, 5, 6, 7]),
            ("prop:pos=+3", &[2]),
            ("prop:pos=0", &[]),
            ("prop:rated=0", &[0]),
            ("prop:rated=-0", &[0]),
            ("prop:rated>-1", &[0]),
            ("prop:rated>=-1", &[0, 1]),
            ("prop:rated=-1", &[1]),
            ("prop:rated<=0", &[0, 1, 2, 6]),
            ("prop:rated>-2", &[0, 1]),
            ("prop:rated<-1", &[2, 6]),
            ("prop:rated!=0", &[1, 2, 6]),
            ("prop:rated<0", &[1, 2, 6]),
            ("prop:rated>-3", &[0, 1, 2]),
            ("prop:resched=0", &[3, 5]),
            ("prop:resched=-1", &[4]),
            ("prop:resched>-2", &[3, 4, 5]),
            ("rated:1", &[0]),
            ("rated:2", &[0, 1]),
        ];
        for (query, want) in expected {
            assert_eq!(found(query)?, want.to_vec(), "{query}");
        }
        for rejected in [
            "prop:pos",
            "is:buried-x",
            "prop:rated=1",
            "prop:resched=1",
            "prop:pos<=2.5",
            "prop:pos>=-1",
            "prop:ivl>1.5",
            "prop:IVL>1",
            "prop:pos= 3",
            "prop:pos =3",
            "prop:pos==3",
            "prop:pos=4294967296",
            "prop:rated=-2147483649",
        ] {
            assert!(
                matches!(
                    col.find_cards(rejected, &clock),
                    Err(MataError::InvalidInput(_))
                ),
                "{rejected} should be rejected"
            );
        }
        Ok(())
    }

    #[test]
    fn search_qualifiers_boolean_escaping_and_bounds() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(123);
        let mut col = Collection::open_in_memory(&clock)?;

        let deck_parent = col.create_deck("Japanese", &clock)?;
        clock.advance_ms(1_000);
        let deck_child = col.create_deck("Japanese::Lapis", &clock)?;

        let nt_basic = col.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Recognition".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;

        clock.advance_ms(1_000);
        let (n1, c1) = col.add_note(
            &NewNote {
                deck_id: deck_child.id,
                notetype_id: nt_basic.id,
                fields: &["café".to_string(), "coffee shop".to_string()],
                tags: &["jlpt::n5".to_string()],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        clock.advance_ms(1_000);
        let (n2, c2) = col.add_note(
            &NewNote {
                deck_id: deck_parent.id,
                notetype_id: nt_basic.id,
                fields: &["hotdog".to_string(), "food 100* foo:bar".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        // Review card 1 so it becomes review queue=2, ivl=5, ease=2.5, flag=3
        clock.advance_ms(1_000);
        col.commit_review(
            ReviewCommit {
                card_id: c1[0].id,
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 3,
                kind: ReviewKind::Learning,
                revlog_ivl: RevlogInterval::Days(5),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                time_ms: 1000,
                next_card_type: 2,
                next_queue: 2,
                next_due: 0,
                next_ivl: 5,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )?;
        col.anki_connection()
            .execute("UPDATE cards SET flags = 3 WHERE id = ?1", [c1[0].id])?;

        // Deck hierarchy + current deck
        assert_eq!(col.find_notes("deck:Japanese", &clock)?, vec![n1.id, n2.id]);
        assert_eq!(col.find_notes("deck:Japanese::Lapis", &clock)?, vec![n1.id]);
        col.set_current_deck(deck_child.id)?;
        assert_eq!(col.find_notes("deck:current", &clock)?, vec![n1.id]);

        // Tags hierarchy + tag:none
        assert_eq!(col.find_notes("tag:jlpt", &clock)?, vec![n1.id]);
        assert_eq!(col.find_notes("tag:none", &clock)?, vec![n2.id]);

        // Note / card / IDs / flags / is / prop / time anchors
        assert_eq!(
            col.find_cards("note:Basic card:Recognition", &clock)?,
            vec![c1[0].id, c2[0].id]
        );
        assert_eq!(
            col.find_cards(&format!("cid:{}", c2[0].id), &clock)?,
            vec![c2[0].id]
        );
        assert_eq!(
            col.find_notes(&format!("nid:{}", n1.id), &clock)?,
            vec![n1.id]
        );
        assert_eq!(
            col.find_notes(&format!("mid:{}", nt_basic.id), &clock)?,
            vec![n1.id, n2.id]
        );
        assert_eq!(col.find_cards("is:review flag:3", &clock)?, vec![c1[0].id]);
        assert_eq!(col.find_cards("is:new", &clock)?, vec![c2[0].id]);
        assert_eq!(
            col.find_cards("prop:ivl>=5 prop:ease=2.5", &clock)?,
            vec![c1[0].id]
        );
        assert_eq!(
            col.find_cards("rated:1:3 introduced:1 added:1", &clock)?,
            vec![c1[0].id]
        );
        assert_eq!(col.find_notes("edited:1", &clock)?, vec![n1.id, n2.id]);

        // Field exact vs wildcard vs bare substring vs escaping vs nc vs re vs w
        assert!(col.find_notes("front:dog", &clock)?.is_empty());
        assert_eq!(col.find_notes("front:*dog*", &clock)?, vec![n2.id]);
        assert_eq!(col.find_notes("dog", &clock)?, vec![n2.id]);
        assert_eq!(col.find_notes(r"foo\:bar", &clock)?, vec![n2.id]);
        assert_eq!(col.find_notes(r"100\*", &clock)?, vec![n2.id]);
        assert_eq!(col.find_notes("nc:cafe", &clock)?, vec![n1.id]);
        // Regexes see the raw `flds` column, fields joined by 0x1f, as upstream's do.
        assert!(col.find_notes("re:^hot.*g$", &clock)?.is_empty());
        assert_eq!(col.find_notes("re:^hot.*bar$", &clock)?, vec![n2.id]);
        assert_eq!(col.find_notes("w:coffee", &clock)?, vec![n1.id]);

        // Boolean OR / negation / grouping
        assert_eq!(
            col.find_notes("(tag:jlpt OR front:hotdog) -is:suspended", &clock)?,
            vec![n1.id, n2.id]
        );
        assert_eq!(col.find_notes("-tag:jlpt", &clock)?, vec![n2.id]);

        // Depth and syntax bounds
        let too_deep = format!(
            "{}a{}",
            "(".repeat(SEARCH_DEPTH_MAX + 1),
            ")".repeat(SEARCH_DEPTH_MAX + 1)
        );
        assert!(matches!(
            col.find_cards(&too_deep, &clock),
            Err(MataError::BoundExceeded {
                name: "search_depth",
                ..
            })
        ));
        assert!(matches!(
            col.find_cards("flag:9", &clock),
            Err(MataError::InvalidInput(_))
        ));
        assert!(matches!(
            col.find_cards("\"unclosed", &clock),
            Err(MataError::InvalidInput(_))
        ));
        Ok(())
    }

    #[test]
    fn search_regex_preserves_single_backslash_escapes_and_or_precedence() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(456);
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

        // n_a_only: has alpha, no gamma
        let (n_a_only, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["alpha foo.bar".to_string(), "12345".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        clock.advance_ms(1_000);

        // n_b_and_c: has beta and gamma, and fooxbar (must NOT match foo\.bar)
        let (n_b_and_c, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["beta gamma".to_string(), "fooxbar wordsmith".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        clock.advance_ms(1_000);

        // n_a_and_c: has alpha and gamma, and exact word "word"
        let (n_a_and_c, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["alpha gamma".to_string(), "exact word here".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        // Single-backslash regex escapes
        assert_eq!(col.find_notes(r"re:\d+", &clock)?, vec![n_a_only.id]);
        assert_eq!(col.find_notes(r"re:foo\.bar", &clock)?, vec![n_a_only.id]);
        assert_eq!(col.find_notes(r"re:\bword\b", &clock)?, vec![n_a_and_c.id]);

        // Upstream emits the terms into SQL as written, so AND binds tighter:
        // `alpha OR beta gamma` is `alpha OR (beta AND gamma)` (checked against 26.9.4).
        assert_eq!(
            col.find_notes("alpha OR beta gamma", &clock)?,
            vec![n_a_only.id, n_b_and_c.id, n_a_and_c.id]
        );
        assert_eq!(
            col.find_notes("(alpha OR beta) gamma", &clock)?,
            vec![n_b_and_c.id, n_a_and_c.id]
        );
        Ok(())
    }

    #[test]
    fn search_regex_escaped_backslash_and_quotes() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(789);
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

        let (n_path, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &[r"path\to\file".to_string(), "plain".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        clock.advance_ms(1_000);

        let (n_lit_d, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &[r"foo\dbar".to_string(), r"\d+".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        clock.advance_ms(1_000);

        let (n_digits, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["num 42".to_string(), r#"say "quote" here"#.to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        // Escaped backslash in re: matches literal '\' without regex syntax error
        assert_eq!(
            col.find_notes(r"re:\\", &clock)?,
            vec![n_path.id, n_lit_d.id]
        );
        assert_eq!(
            col.find_notes(r#""re:\\""#, &clock)?,
            vec![n_path.id, n_lit_d.id]
        );
        assert_eq!(col.find_notes(r"re:\\to\\", &clock)?, vec![n_path.id]);

        // Escaped backslash followed by 'd' matches literal "\d", not digits
        assert_eq!(col.find_notes(r"re:\\d", &clock)?, vec![n_lit_d.id]);
        assert_eq!(col.find_notes(r"re:\d+", &clock)?, vec![n_digits.id]);

        // Escaped double-quote inside quoted re: matches literal '"'
        assert_eq!(
            col.find_notes(r#""re:\"quote\"""#, &clock)?,
            vec![n_digits.id]
        );
        Ok(())
    }
}
