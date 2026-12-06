//! Which cards a note must have, decided exactly as upstream Anki decides it, so a note
//! added or edited in Mata ends up with the same cards an official client would create
//! (sync and `sanityCheck2` compare card counts).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::{Connection, OptionalExtension};

use crate::error::{MataError, MataResult};
use crate::platform::{Clock, DeterministicRng, IdGenerator, Rng};
use crate::schema_proto::{
    NOTETYPE_KIND_CLOZE, deck_kind, decode_deck_config, decode_deck_kind, decode_notetype_config,
    decode_template_config,
};

/// Upstream maps cloze number N to card ordinal N-1 and caps the ordinal here.
const CLOZE_CARD_ORD_MAX: u16 = 499;

/// Upstream ignores cloze openings nested deeper than this.
const CLOZE_NESTING_MAX: usize = 10;

/// Template keys that render without a note field of that name.
const SPECIAL_FIELDS: [&str; 8] = [
    "FrontSide",
    "Card",
    "CardFlag",
    "Deck",
    "Subdeck",
    "Tags",
    "Type",
    "CardID",
];

/// `DeckConfig.Config.NewCardInsertOrder.RANDOM`.
const NEW_CARD_INSERT_ORDER_RANDOM: i32 = 1;

/// The default deck every collection has; upstream falls back to it when the
/// requested deck is missing or filtered.
const DEFAULT_DECK_ID: i64 = 1;

/// Upstream treats a field holding only whitespace and empty `<br>`/`<div>` tags as empty.
pub(crate) fn field_is_empty(text: &str) -> bool {
    static EMPTY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?si)^(?:[[:space:]]|</?(?:br|div) ?/?>)*$")
            .unwrap_or_else(|err| panic!("static regex must compile: {err}"))
    });
    EMPTY.is_match(text)
}

// ---------------------------------------------------------------------------
// Cloze numbers
// ---------------------------------------------------------------------------

enum ClozeToken {
    Open(Vec<u16>),
    Close,
    Text,
}

/// `{{c1::`, `{{c1,2::`: a non-empty, deduplicated ordinal list followed by `::`.
fn parse_cloze_open(text: &str) -> Option<(usize, Vec<u16>)> {
    let rest = text.strip_prefix("{{c")?;
    let digits_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b',')
        .count();
    let ordinals: BTreeSet<u16> = rest[..digits_len]
        .split(',')
        .filter_map(|s| s.parse().ok())
        .collect();
    if ordinals.is_empty() || !rest[digits_len..].starts_with("::") {
        return None;
    }
    Some((3 + digits_len + 2, ordinals.into_iter().collect()))
}

fn next_cloze_token(text: &str) -> (ClozeToken, &str) {
    if let Some((len, ordinals)) = parse_cloze_open(text) {
        return (ClozeToken::Open(ordinals), &text[len..]);
    }
    if let Some(rest) = text.strip_prefix("}}") {
        return (ClozeToken::Close, rest);
    }
    let end = text
        .char_indices()
        .skip(1)
        .map(|(idx, _)| idx)
        .find(|&idx| parse_cloze_open(&text[idx..]).is_some() || text[idx..].starts_with("}}"))
        .unwrap_or(text.len());
    (ClozeToken::Text, &text[end..])
}

/// Cloze numbers of every *closed* cloze, including nested ones. Clozes still open at
/// the end of the text are dropped, as upstream's parser drops them.
fn add_cloze_numbers(text: &str, out: &mut BTreeSet<u16>) {
    // Each open cloze collects the ordinals of the closed clozes nested inside it, so
    // that they only count once the enclosing cloze is itself closed.
    let mut open: Vec<(Vec<u16>, BTreeSet<u16>)> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (token, tail) = next_cloze_token(rest);
        rest = tail;
        match token {
            ClozeToken::Open(ordinals) => {
                if open.len() < CLOZE_NESTING_MAX {
                    open.push((ordinals, BTreeSet::new()));
                }
            }
            ClozeToken::Close => {
                if let Some((ordinals, nested)) = open.pop() {
                    let target = match open.last_mut() {
                        Some((_, outer)) => outer,
                        None => &mut *out,
                    };
                    target.extend(nested);
                    target.extend(ordinals.into_iter().filter(|&o| o != 0));
                }
            }
            ClozeToken::Text => {}
        }
    }
}

/// Distinct cloze numbers across all of a note's fields (upstream scans every field,
/// not only those the template references).
pub fn cloze_numbers_in_fields<S: AsRef<str>>(fields: &[S]) -> BTreeSet<u16> {
    let mut out = BTreeSet::new();
    for field in fields {
        add_cloze_numbers(field.as_ref(), &mut out);
    }
    out
}

// ---------------------------------------------------------------------------
// Template emptiness
// ---------------------------------------------------------------------------

enum TemplateToken<'a> {
    Text,
    Replacement(&'a str),
    Open(&'a str),
    OpenNegated(&'a str),
    Close(&'a str),
}

enum TemplateNode {
    Replacement(String),
    Conditional {
        key: String,
        negated: bool,
        children: Vec<TemplateNode>,
    },
}

const ALT_SYNTAX_DIRECTIVE: &str = "{{=<% %>=}}";

fn classify_handlebar(inner: &str) -> TemplateToken<'_> {
    let tag = inner.trim_start_matches('{').trim();
    if tag.len() < 2 {
        return TemplateToken::Replacement(tag);
    }
    if let Some(key) = tag.strip_prefix('#') {
        TemplateToken::Open(key.trim_start())
    } else if let Some(key) = tag.strip_prefix('/') {
        TemplateToken::Close(key.trim_start())
    } else if let Some(key) = tag.strip_prefix('^') {
        TemplateToken::OpenNegated(key.trim_start())
    } else {
        TemplateToken::Replacement(tag)
    }
}

/// Splits a template into handlebars and text. An opening delimiter with no closing
/// one is plain text, and `<!-- ... -->` comments hide any handlebars inside them.
fn template_tokens(template: &str) -> Vec<TemplateToken<'_>> {
    let (mut rest, open, close) = match template.trim_start().strip_prefix(ALT_SYNTAX_DIRECTIVE) {
        Some(after) => (after, "<%", "%>"),
        None => (template, "{{", "}}"),
    };
    let mut tokens = Vec::new();
    'outer: while !rest.is_empty() {
        for (idx, _) in rest.char_indices() {
            let here = &rest[idx..];
            if let Some(body) = here.strip_prefix(open)
                && let Some(end) = body.find(close)
            {
                if idx > 0 {
                    tokens.push(TemplateToken::Text);
                }
                tokens.push(classify_handlebar(&body[..end]));
                rest = &body[end + close.len()..];
                continue 'outer;
            }
            if let Some(body) = here.strip_prefix("<!--")
                && let Some(end) = body.find("-->")
            {
                tokens.push(TemplateToken::Text);
                rest = &body[end + 3..];
                continue 'outer;
            }
        }
        tokens.push(TemplateToken::Text);
        break;
    }
    tokens
}

/// `None` when conditionals are unbalanced: upstream cannot parse such a template and
/// never generates its card.
fn parse_template(template: &str) -> Option<Vec<TemplateNode>> {
    // (key, negated, children) for each open conditional; the root has no key.
    let mut stack: Vec<(Option<&str>, bool, Vec<TemplateNode>)> = vec![(None, false, Vec::new())];
    for token in template_tokens(template) {
        match token {
            TemplateToken::Text => {}
            TemplateToken::Replacement(tag) => {
                // `filter:filter:Field` names the field last.
                let key = tag.rsplit(':').next().unwrap_or(tag);
                stack
                    .last_mut()?
                    .2
                    .push(TemplateNode::Replacement(key.to_string()));
            }
            TemplateToken::Open(key) => stack.push((Some(key), false, Vec::new())),
            TemplateToken::OpenNegated(key) => stack.push((Some(key), true, Vec::new())),
            TemplateToken::Close(key) => {
                let (open_key, negated, children) = stack.pop()?;
                if open_key != Some(key) {
                    return None;
                }
                stack.last_mut()?.2.push(TemplateNode::Conditional {
                    key: key.to_string(),
                    negated,
                    children,
                });
            }
        }
    }
    let (root_key, _, nodes) = stack.pop()?;
    (root_key.is_none() && stack.is_empty()).then_some(nodes)
}

fn nodes_render(nodes: &[TemplateNode], nonempty: &BTreeSet<&str>) -> bool {
    nodes.iter().any(|node| match node {
        TemplateNode::Replacement(key) => nonempty.contains(key.as_str()),
        TemplateNode::Conditional {
            key,
            negated,
            children,
        } => {
            let section_shown = nonempty.contains(key.as_str()) != *negated;
            section_shown && nodes_render(children, nonempty)
        }
    })
}

/// Whether a question template produces a non-empty front given the non-empty fields.
fn question_renders(template: &str, nonempty: &BTreeSet<&str>) -> bool {
    parse_template(template).is_some_and(|nodes| nodes_render(&nodes, nonempty))
}

// ---------------------------------------------------------------------------
// Card generation
// ---------------------------------------------------------------------------

struct TemplateGen {
    question: String,
    target_deck_id: Option<i64>,
}

struct NotetypeGen {
    is_cloze: bool,
    field_names: Vec<String>,
    templates: Vec<TemplateGen>,
}

fn load_notetype_gen(conn: &Connection, notetype_id: i64) -> MataResult<NotetypeGen> {
    let config: Vec<u8> = conn
        .query_row(
            "SELECT config FROM notetypes WHERE id = ?1",
            [notetype_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))?;
    let is_cloze = decode_notetype_config(&config)?.kind == NOTETYPE_KIND_CLOZE;

    let mut stmt = conn.prepare("SELECT name FROM fields WHERE ntid = ?1 ORDER BY ord")?;
    let field_names = stmt
        .query_map([notetype_id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;

    let mut stmt =
        conn.prepare("SELECT name, config FROM templates WHERE ntid = ?1 ORDER BY ord")?;
    let rows = stmt
        .query_map([notetype_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut templates = Vec::with_capacity(rows.len());
    for (name, blob) in rows {
        let (cfg, _) = decode_template_config(&name, &blob)?;
        templates.push(TemplateGen {
            question: cfg.q_format,
            target_deck_id: (cfg.target_deck_id > 0).then_some(cfg.target_deck_id),
        });
    }
    Ok(NotetypeGen {
        is_cloze,
        field_names,
        templates,
    })
}

/// What the note's current cards imply for the cards about to be added.
#[derive(Default)]
struct ExistingCards {
    ords: BTreeSet<i64>,
    /// The deck all existing cards live in (their home deck if in a filtered deck).
    single_deck: Option<i64>,
    /// New-queue position shared with an existing new sibling.
    position: Option<i64>,
}

fn existing_cards(conn: &Connection, note_id: i64) -> MataResult<ExistingCards> {
    let mut stmt = conn.prepare(
        "SELECT ord,
                CASE odid WHEN 0 THEN did ELSE odid END,
                CASE type WHEN 0 THEN (CASE odue WHEN 0 THEN max(0, due) ELSE max(odue, 0) END)
                          ELSE NULL END
         FROM cards WHERE nid = ?1 ORDER BY id",
    )?;
    let rows = stmt
        .query_map([note_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut existing = ExistingCards::default();
    let mut decks = BTreeSet::new();
    for (ord, deck, position) in rows {
        existing.ords.insert(ord);
        decks.insert(deck);
        if existing.position.is_none() {
            existing.position = position;
        }
    }
    if decks.len() == 1 {
        existing.single_deck = decks.into_iter().next();
    }
    Ok(existing)
}

struct CardToAdd {
    ord: i64,
    deck_id: Option<i64>,
}

fn cards_required(
    nt: &NotetypeGen,
    fields: &[String],
    has_tags: bool,
    existing: &ExistingCards,
) -> Vec<CardToAdd> {
    let mut cards = cards_filled(nt, fields, has_tags, existing);
    // A note always keeps at least one card: with none existing and none required,
    // upstream adds card 0 (e.g. a cloze note without any cloze yet).
    if cards.is_empty() && existing.ords.is_empty() {
        cards.push(CardToAdd {
            ord: 0,
            deck_id: existing.single_deck,
        });
    }
    cards
}

/// The cards the fields fill that the note lacks: upstream `new_cards_required` with
/// `ensure_not_empty` false.
fn cards_filled(
    nt: &NotetypeGen,
    fields: &[String],
    has_tags: bool,
    existing: &ExistingCards,
) -> Vec<CardToAdd> {
    if nt.is_cloze {
        cloze_numbers_in_fields(fields)
            .into_iter()
            .map(|n| i64::from(n.saturating_sub(1).min(CLOZE_CARD_ORD_MAX)))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|ord| !existing.ords.contains(ord))
            .map(|ord| CardToAdd {
                ord,
                deck_id: existing.single_deck,
            })
            .collect()
    } else {
        let mut nonempty: BTreeSet<&str> = nt
            .field_names
            .iter()
            .zip(fields)
            .filter(|(_, value)| !field_is_empty(value))
            .map(|(name, _)| name.as_str())
            .collect();
        for special in SPECIAL_FIELDS {
            if special != "FrontSide"
                && (special != "Tags" || has_tags)
                && !nt.field_names.iter().any(|name| name == special)
            {
                nonempty.insert(special);
            }
        }
        nt.templates
            .iter()
            .zip(0_i64..)
            .filter(|(tpl, ord)| {
                !existing.ords.contains(ord) && question_renders(&tpl.question, &nonempty)
            })
            .map(|(tpl, ord)| CardToAdd {
                ord,
                deck_id: tpl.target_deck_id.or(existing.single_deck),
            })
            .collect()
    }
}

/// A note's cards that its fields no longer fill (upstream `EmptyCardsForNote`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyCardsNote {
    pub note_id: i64,
    pub notetype_id: i64,
    /// Ascending by ordinal.
    pub empty_cards: Vec<EmptyCard>,
    /// All of the note's cards, empty or not.
    pub card_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyCard {
    pub card_id: i64,
    pub ord: i64,
}

impl EmptyCardsNote {
    /// Removing every empty card would leave the note without cards, which removes it.
    pub fn will_delete_note(&self) -> bool {
        self.empty_cards.len() == self.card_count
    }
}

/// Upstream `Collection::empty_cards`: per notetype (by name), per note (by id), the
/// cards whose ordinal the note's fields do not fill.
pub(crate) fn empty_cards(conn: &Connection) -> MataResult<Vec<EmptyCardsNote>> {
    let notetype_ids = conn
        .prepare("SELECT id FROM notetypes ORDER BY name, id")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for notetype_id in notetype_ids {
        let nt = load_notetype_gen(conn, notetype_id)?;
        let mut stmt = conn.prepare(
            "SELECT n.id, n.flds, n.tags, c.id, c.ord FROM notes AS n
             JOIN cards AS c ON c.nid = n.id
             WHERE n.mid = ?1 ORDER BY n.id, c.ord, c.id",
        )?;
        let rows = stmt
            .query_map([notetype_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut rest = rows.as_slice();
        while let Some(first) = rest.first() {
            let note_id = first.0;
            let split = rest
                .iter()
                .position(|row| row.0 != note_id)
                .unwrap_or(rest.len());
            let (cards, tail) = rest.split_at(split);
            rest = tail;
            let fields: Vec<String> = first
                .1
                .split(crate::collection::ANKI_FIELD_SEPARATOR)
                .map(str::to_string)
                .collect();
            let has_tags = !first.2.trim().is_empty();
            let filled: BTreeSet<i64> =
                cards_filled(&nt, &fields, has_tags, &ExistingCards::default())
                    .into_iter()
                    .map(|card| card.ord)
                    .collect();
            let empty_cards: Vec<EmptyCard> = cards
                .iter()
                .filter(|row| !filled.contains(&row.4))
                .map(|row| EmptyCard {
                    card_id: row.3,
                    ord: row.4,
                })
                .collect();
            if !empty_cards.is_empty() {
                out.push(EmptyCardsNote {
                    note_id,
                    notetype_id,
                    empty_cards,
                    card_count: cards.len(),
                });
            }
        }
    }
    Ok(out)
}

/// The deck's options id if it exists and is a normal (not filtered) deck.
fn normal_deck_config_id(conn: &Connection, deck_id: i64) -> MataResult<Option<i64>> {
    let kind: Option<Vec<u8>> = conn
        .query_row("SELECT kind FROM decks WHERE id = ?1", [deck_id], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(kind) = kind else { return Ok(None) };
    Ok(match decode_deck_kind(&kind)?.kind {
        Some(deck_kind::Kind::Normal(normal)) => Some(normal.config_id),
        _ => None,
    })
}

fn deck_for_adding(conn: &Connection, deck_id: Option<i64>) -> MataResult<(i64, i64)> {
    if let Some(deck_id) = deck_id
        && let Some(config_id) = normal_deck_config_id(conn, deck_id)?
    {
        return Ok((deck_id, config_id));
    }
    let config_id = normal_deck_config_id(conn, DEFAULT_DECK_ID)?.ok_or_else(|| {
        MataError::InvalidInput("default deck is missing or filtered".to_string())
    })?;
    Ok((DEFAULT_DECK_ID, config_id))
}

fn read_config_i64(conn: &Connection, key: &str) -> MataResult<Option<i64>> {
    let raw: Option<Vec<u8>> = conn
        .query_row("SELECT val FROM config WHERE KEY = ?1", [key], |r| r.get(0))
        .optional()?;
    Ok(raw.and_then(|bytes| serde_json::from_slice::<i64>(&bytes).ok()))
}

fn write_config_i64(conn: &Connection, key: &str, value: i64, clock: &dyn Clock) -> MataResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO config (KEY, usn, mtime_secs, val) VALUES (?1, -1, ?2, ?3)",
        (key, clock.now_epoch_secs(), value.to_string().as_bytes()),
    )?;
    Ok(())
}

/// Upstream's `nextPos` counter: returns the current position and advances it.
fn take_next_position(conn: &Connection, clock: &dyn Clock) -> MataResult<i64> {
    let pos = read_config_i64(conn, "nextPos")?
        .filter(|p| (0..=i64::from(u32::MAX)).contains(p))
        .unwrap_or(0);
    write_config_i64(
        conn,
        "nextPos",
        (pos + 1) % (i64::from(u32::MAX) + 1),
        clock,
    )?;
    Ok(pos)
}

fn inserts_randomly(conn: &Connection, config_id: i64) -> MataResult<bool> {
    let blob: Option<Vec<u8>> = conn
        .query_row(
            "SELECT config FROM deck_config WHERE id = ?1",
            [config_id],
            |r| r.get(0),
        )
        .optional()?;
    // Upstream falls back to default options (due order) for a missing preset.
    Ok(match blob {
        Some(blob) => {
            decode_deck_config(&blob)?.new_card_insert_order == NEW_CARD_INSERT_ORDER_RANDOM
        }
        None => false,
    })
}

/// A random position in `[1, max(highest, 1000))` seeded by `highest`, like upstream.
/// Upstream draws from a different PRNG, so the exact value differs; the range and the
/// determinism (same position for the same counter) match.
fn random_position(highest: i64) -> i64 {
    let upper = highest.max(1000);
    let mut rng = DeterministicRng::from_seed(highest.cast_unsigned());
    let span = (upper - 1).cast_unsigned();
    1 + rng.next_range_u64(span).cast_signed()
}

/// One generated card row; callers turn it into their own records.
pub(crate) struct GeneratedCard {
    pub id: i64,
    pub deck_id: i64,
    pub ord: i64,
    pub due: i64,
}

pub(crate) struct CardGenRequest<'a> {
    pub note_id: i64,
    pub notetype_id: i64,
    pub fields: &'a [String],
    pub has_tags: bool,
    /// Deck chosen by the caller for a new note; `None` when editing an existing note.
    pub target_deck_id: Option<i64>,
    pub mod_secs: i64,
}

/// Inserts every card the note now requires and does not have yet. Never removes cards.
pub(crate) fn generate_cards(
    conn: &Connection,
    id_gen: &mut dyn IdGenerator,
    clock: &dyn Clock,
    req: &CardGenRequest<'_>,
) -> MataResult<Vec<GeneratedCard>> {
    let nt = load_notetype_gen(conn, req.notetype_id)?;
    let existing = existing_cards(conn, req.note_id)?;
    let required = cards_required(&nt, req.fields, req.has_tags, &existing);
    let target = match req.target_deck_id {
        Some(deck_id) => Some(deck_id),
        None => read_config_i64(conn, &format!("_nt_{}_lastDeck", req.notetype_id))?,
    };

    let mut next_position = None;
    let mut generated = Vec::with_capacity(required.len());
    for card in required {
        let (deck_id, config_id) = deck_for_adding(conn, card.deck_id.or(target))?;
        let due = match existing.position {
            Some(position) => position,
            None => {
                let position = match next_position {
                    Some(p) => p,
                    None => *next_position.insert(take_next_position(conn, clock)?),
                };
                if inserts_randomly(conn, config_id)? {
                    random_position(position)
                } else {
                    position
                }
            }
        };
        let id = id_gen.next_id(clock);
        conn.execute(
            "INSERT INTO cards
             (id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data)
             VALUES (?1, ?2, ?3, ?4, ?5, -1, 0, 0, ?6, 0, 0, 0, 0, 0, 0, 0, 0, '{}')",
            (id, req.note_id, deck_id, card.ord, req.mod_secs, due),
        )?;
        generated.push(GeneratedCard {
            id,
            deck_id,
            ord: card.ord,
            due,
        });
    }
    Ok(generated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[u16]) -> BTreeSet<u16> {
        items.iter().copied().collect()
    }

    #[test]
    fn cloze_numbers_follow_upstream_parser() {
        assert_eq!(
            cloze_numbers_in_fields(&["{{c1::a}} {{c2::b}}"]),
            set(&[1, 2])
        );
        assert_eq!(
            cloze_numbers_in_fields(&["{{c1,3::a}} {{c3,1::b}}"]),
            set(&[1, 3])
        );
        assert_eq!(
            cloze_numbers_in_fields(&["{{c1::a::hint}}", "{{c4::x}}"]),
            set(&[1, 4])
        );
        // Nested clozes count; ordinal 0 never does.
        assert_eq!(
            cloze_numbers_in_fields(&["{{c1::a {{c2::b}} c}}"]),
            set(&[1, 2])
        );
        assert_eq!(cloze_numbers_in_fields(&["{{c0::a}}"]), set(&[]));
        // An unclosed cloze is dropped, along with clozes nested inside it.
        assert_eq!(cloze_numbers_in_fields(&["{{c1::a {{c2::b}}"]), set(&[]));
        assert_eq!(
            cloze_numbers_in_fields(&["{{c::a}} {{c1:a}} c1::a}}"]),
            set(&[])
        );
        assert_eq!(cloze_numbers_in_fields(&["{{c1,,2::a}}"]), set(&[1, 2]));
    }

    #[test]
    fn empty_fields_match_upstream() {
        assert!(field_is_empty(""));
        assert!(field_is_empty(" \n<br>"));
        assert!(field_is_empty("<div></div><BR />"));
        assert!(!field_is_empty("&nbsp;"));
        assert!(!field_is_empty("<b></b>"));
    }

    fn renders(template: &str, nonempty: &[&str]) -> bool {
        question_renders(template, &nonempty.iter().copied().collect())
    }

    #[test]
    fn template_emptiness_matches_upstream() {
        assert!(renders("{{Front}}", &["Front"]));
        assert!(!renders("{{Front}}", &["Back"]));
        assert!(!renders("Static text only", &["Front"]));
        assert!(renders("{{text:furigana:Front}}", &["Front"]));
        assert!(renders(
            "{{#Add Reverse}}{{Back}}{{/Add Reverse}}",
            &["Add Reverse", "Back"]
        ));
        assert!(!renders(
            "{{#Add Reverse}}{{Back}}{{/Add Reverse}}",
            &["Back"]
        ));
        assert!(!renders("{{^Back}}{{Front}}{{/Back}}", &["Front", "Back"]));
        assert!(renders("{{^Back}}{{Front}}{{/Back}}", &["Front"]));
        // Unbalanced conditionals never generate a card.
        assert!(!renders("{{#Front}}{{Front}}", &["Front"]));
        assert!(!renders("{{#A}}{{Front}}{{/B}}", &["A", "Front"]));
        // Handlebars inside comments do not count; an unterminated one is text.
        assert!(!renders("<!-- {{Front}} -->", &["Front"]));
        assert!(!renders("{{Front", &["Front"]));
        assert!(renders("{{=<% %>=}}<%Front%>", &["Front"]));
    }
}
