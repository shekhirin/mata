//! Anki's card template language, rendered exactly as upstream rslib (`template.rs`,
//! `template_filters.rs`) renders it with no add-ons installed: same lexing of stray
//! braces, same errors, same filter semantics and HTML output, byte for byte. Cards
//! rendered here are compared against upstream by `mata-fuzz`'s `diff/templates`.
//!
//! Upstream's card-level notices ("front of this card is blank", "no cloze N found") are
//! not part of template rendering: they belong to whoever decides a card exists.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::error::{MataError, MataResult};
use crate::html_text::strip_html;

/// Maximum conditional nesting depth in an Anki card template. Upstream recurses without
/// a bound; Mata bounds it so hostile templates cannot exhaust the stack.
pub const TEMPLATE_DEPTH_MAX: usize = 16;

/// Maximum rendered HTML output size for a single card face (256 KiB).
pub const TEMPLATE_OUTPUT_BYTES_MAX: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct RenderContext<'a> {
    pub fields: &'a BTreeMap<String, String>,
    /// The rendered question, on the answer side.
    pub front_side: Option<&'a str>,
    /// 1-based cloze number of the card (`card.ord + 1`); `None` renders as cloze 1.
    pub cloze_ordinal: Option<u32>,
    /// Answer side: active clozes show their text instead of their hint.
    pub reveal_cloze: bool,
}

const COMMENT_START: &str = "<!--";
const COMMENT_END: &str = "-->";
/// Legacy templates opting into `<% %>` delimiters.
const ALT_HANDLEBAR_DIRECTIVE: &str = "{{=<% %>=}}";

#[derive(Debug, Clone, Copy)]
struct Delimiters {
    start: &'static str,
    end: &'static str,
}

const STANDARD: Delimiters = Delimiters {
    start: "{{",
    end: "}}",
};
const LEGACY_ALT: Delimiters = Delimiters {
    start: "<%",
    end: "%>",
};

#[derive(Debug)]
enum Token<'a> {
    Text(&'a str),
    Comment(&'a str),
    Replacement(&'a str),
    OpenConditional(&'a str),
    OpenNegated(&'a str),
    CloseConditional(&'a str),
}

/// `start` + anything up to the first `end` + `end`: the inner text and what follows.
fn delimited<'a>(s: &'a str, start: &str, end: &str) -> Option<(&'a str, &'a str)> {
    let rest = s.strip_prefix(start)?;
    let at = rest.find(end)?;
    Some((&rest[..at], &rest[at + end.len()..]))
}

/// The next token and the input after it. An opening delimiter with no closing one is
/// plain text, as upstream treats it.
fn next_token(input: &str, delims: Delimiters) -> Option<(Token<'_>, &str)> {
    if input.is_empty() {
        return None;
    }
    for (i, _) in input.char_indices() {
        let remaining = &input[i..];
        let found = delimited(remaining, delims.start, delims.end)
            .map(|(inner, after)| (classify_handle(inner), after))
            .or_else(|| {
                delimited(remaining, COMMENT_START, COMMENT_END)
                    .map(|(inner, after)| (Token::Comment(inner), after))
            });
        if let Some((token, after)) = found {
            return Some(if i == 0 {
                (token, after)
            } else {
                (Token::Text(&input[..i]), remaining)
            });
        }
    }
    Some((Token::Text(input), ""))
}

fn classify_handle(s: &str) -> Token<'_> {
    let start = s.trim_start_matches('{').trim();
    if start.len() < 2 {
        return Token::Replacement(start);
    }
    if let Some(stripped) = start.strip_prefix('#') {
        Token::OpenConditional(stripped.trim_start())
    } else if let Some(stripped) = start.strip_prefix('/') {
        Token::CloseConditional(stripped.trim_start())
    } else if let Some(stripped) = start.strip_prefix('^') {
        Token::OpenNegated(stripped.trim_start())
    } else {
        Token::Replacement(start)
    }
}

fn tokens(template: &str) -> Vec<Token<'_>> {
    let trimmed = template.trim_start();
    // Upstream strips every leading repetition of the directive.
    let (mut input, delims) = if trimmed.starts_with(ALT_HANDLEBAR_DIRECTIVE) {
        (
            trimmed.trim_start_matches(ALT_HANDLEBAR_DIRECTIVE),
            LEGACY_ALT,
        )
    } else {
        (template, STANDARD)
    };
    let mut out = Vec::new();
    while let Some((token, rest)) = next_token(input, delims) {
        out.push(token);
        input = rest;
    }
    out
}

#[derive(Debug)]
enum Node {
    Text(String),
    Comment(String),
    Replacement {
        key: String,
        /// In application order (innermost first): `{{a:b:F}}` applies `b`, then `a`.
        filters: Vec<String>,
    },
    Conditional {
        key: String,
        negated: bool,
        children: Vec<Node>,
    },
}

fn parse(template: &str) -> MataResult<Vec<Node>> {
    let mut iter = tokens(template).into_iter();
    parse_inner(&mut iter, None, 0)
}

fn parse_inner<'a>(
    iter: &mut impl Iterator<Item = Token<'a>>,
    open_tag: Option<&'a str>,
    depth: usize,
) -> MataResult<Vec<Node>> {
    let mut nodes = Vec::new();
    while let Some(token) = iter.next() {
        nodes.push(match token {
            Token::Text(t) => Node::Text(t.to_string()),
            Token::Comment(t) => Node::Comment(t.to_string()),
            Token::Replacement(t) => {
                let mut parts = t.rsplit(':');
                Node::Replacement {
                    key: parts.next().unwrap_or_default().to_string(),
                    filters: parts.map(str::to_string).collect(),
                }
            }
            Token::OpenConditional(t) | Token::OpenNegated(t) => {
                if depth >= TEMPLATE_DEPTH_MAX {
                    return Err(MataError::BoundExceeded {
                        name: "template_depth",
                        limit: TEMPLATE_DEPTH_MAX,
                    });
                }
                Node::Conditional {
                    key: t.to_string(),
                    negated: matches!(token, Token::OpenNegated(_)),
                    children: parse_inner(iter, Some(t), depth + 1)?,
                }
            }
            Token::CloseConditional(t) => {
                return match open_tag {
                    Some(open) if open == t => Ok(nodes),
                    Some(open) => Err(MataError::Template(format!(
                        "Found '{{{{/{t}}}}}', but expected '{{{{/{open}}}}}'"
                    ))),
                    None => Err(MataError::Template(format!(
                        "Found '{{{{/{t}}}}}', but missing '{{{{#{t}}}}}' or '{{{{^{t}}}}}'"
                    ))),
                };
            }
        });
    }
    match open_tag {
        Some(open) => Err(MataError::Template(format!("Missing '{{{{/{open}}}}}'"))),
        None => Ok(nodes),
    }
}

/// What a template refers to, for upstream's notetype checks (rslib
/// `notetype/mod.rs` `ensure_template_fields_exist` and the cloze check).
#[derive(Debug, Default)]
pub(crate) struct TemplateRefs {
    /// Keys of replacements and of section tags, whatever their filters.
    pub keys: std::collections::BTreeSet<String>,
    /// Whether a replacement goes through the `cloze` filter.
    pub cloze: bool,
}

pub(crate) fn template_refs(template: &str) -> MataResult<TemplateRefs> {
    fn walk(nodes: &[Node], refs: &mut TemplateRefs) {
        for node in nodes {
            match node {
                Node::Text(_) | Node::Comment(_) => {}
                Node::Replacement { key, filters } => {
                    refs.keys.insert(key.clone());
                    refs.cloze |= filters.iter().any(|f| f == "cloze");
                }
                Node::Conditional { key, children, .. } => {
                    refs.keys.insert(key.clone());
                    walk(children, refs);
                }
            }
        }
    }
    let mut refs = TemplateRefs::default();
    walk(&parse(template)?, &mut refs);
    Ok(refs)
}

/// Whether `template` shows any field content when exactly `nonempty` fields are filled,
/// judged structurally as upstream does (a replacement counts whatever its filters do).
/// With `check_negated` false, `{{^F}}` sections count even when `F` is filled: the
/// legacy rule upstream keeps for `Notetype.Config.reqs`.
pub(crate) fn renders_with_fields(
    template: &str,
    nonempty: &std::collections::BTreeSet<&str>,
    check_negated: bool,
) -> MataResult<bool> {
    Ok(!template_is_empty(
        &parse(template)?,
        nonempty,
        check_negated,
    ))
}

fn template_is_empty(
    nodes: &[Node],
    nonempty: &std::collections::BTreeSet<&str>,
    check_negated: bool,
) -> bool {
    for node in nodes {
        match node {
            Node::Text(_) | Node::Comment(_) => {}
            Node::Replacement { key, .. } => {
                if nonempty.contains(key.as_str()) {
                    return false;
                }
            }
            Node::Conditional {
                key,
                negated,
                children,
            } => {
                let filled = nonempty.contains(key.as_str());
                let skip = if *negated {
                    check_negated && filled
                } else {
                    !filled
                };
                if !skip && !template_is_empty(children, nonempty, check_negated) {
                    return false;
                }
            }
        }
    }
    true
}

/// Card-level values templates can reference as `{{Tags}}`, `{{Deck}}`, etc.
#[derive(Debug, Clone)]
pub struct SpecialFields<'a> {
    pub tags: &'a [String],
    pub notetype_name: &'a str,
    /// Human (`::`-separated) name of the card's original deck if it sits in a filtered
    /// deck, else its deck; `None` when that deck no longer exists.
    pub deck_name: Option<&'a str>,
    pub template_name: &'a str,
    pub card_id: i64,
    /// Raw `cards.flags` column.
    pub card_flags: i64,
}

/// The field map a card renders with: note fields by name, then upstream's special
/// fields (`add_special_fields`), which a note field of the same name overrides.
pub fn card_field_map(
    field_names: &[String],
    values: &[String],
    special: &SpecialFields<'_>,
) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = field_names
        .iter()
        .enumerate()
        .map(|(idx, name)| (name.clone(), values.get(idx).cloned().unwrap_or_default()))
        .collect();
    let deck = special.deck_name.unwrap_or("(Deck)");
    let subdeck = deck.rsplit("::").next().unwrap_or(deck);
    for (key, value) in [
        ("Tags", special.tags.join(" ")),
        ("Type", special.notetype_name.to_string()),
        ("Subdeck", subdeck.to_string()),
        ("Deck", deck.to_string()),
        // Upstream formats the raw flags value, so an unflagged card is "flag0".
        ("CardFlag", format!("flag{}", special.card_flags)),
        ("Card", special.template_name.to_string()),
        ("CardID", special.card_id.to_string()),
    ] {
        map.entry(key.to_string()).or_insert(value);
    }
    map
}

/// Renders one card face.
pub fn render_template(template: &str, ctx: &RenderContext<'_>) -> MataResult<String> {
    let nodes = parse(template)?;
    let mut out = String::with_capacity(template.len());
    render_into(&mut out, &nodes, ctx)?;
    Ok(out)
}

fn render_into(out: &mut String, nodes: &[Node], ctx: &RenderContext<'_>) -> MataResult<()> {
    for node in nodes {
        match node {
            Node::Text(text) => push_bounded(out, text)?,
            Node::Comment(comment) => {
                push_bounded(out, COMMENT_START)?;
                push_bounded(out, comment)?;
                push_bounded(out, COMMENT_END)?;
            }
            Node::Replacement { key, .. } if key == "FrontSide" => {
                push_bounded(out, ctx.front_side.unwrap_or_default())?;
            }
            // A filter with no field adds its own text; built-in filters add none.
            Node::Replacement { key, filters } if key.is_empty() && !filters.is_empty() => {}
            Node::Replacement { key, filters } => {
                let Some(text) = ctx.fields.get(key) else {
                    let prefix: String = filters.iter().rev().map(|f| format!("{f}:")).collect();
                    return Err(MataError::Template(format!(
                        "Found '{{{{{prefix}{key}}}}}', but there is no field called '{key}'"
                    )));
                };
                push_bounded(out, &apply_filters(text, filters, key, ctx))?;
            }
            Node::Conditional {
                key,
                negated,
                children,
            } => {
                if evaluate_conditional(key, *negated, ctx)? {
                    render_into(out, children, ctx)?;
                } else {
                    // Still rendered, so errors inside hidden sections surface as upstream.
                    render_into(&mut String::new(), children, ctx)?;
                }
            }
        }
    }
    Ok(())
}

fn evaluate_conditional(key: &str, negated: bool, ctx: &RenderContext<'_>) -> MataResult<bool> {
    match ctx.fields.get(key) {
        Some(value) => Ok(!field_is_empty(value) ^ negated),
        None if is_cloze_conditional(key) => Ok(negated),
        None => {
            let prefix = if negated { '^' } else { '#' };
            Err(MataError::Template(format!(
                "Found '{{{{{prefix}{key}}}}}', but there is no field called '{key}'"
            )))
        }
    }
}

/// `{{#c1}}` on a notetype without such a field: upstream treats it as an empty field.
fn is_cloze_conditional(key: &str) -> bool {
    key.strip_prefix('c')
        .is_some_and(|s| s.parse::<u32>().is_ok())
}

/// Only whitespace and empty `<br>`/`<div>` tags: what an editor leaves in a cleared field.
pub(crate) fn field_is_empty(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        static_regex(
            r"(?xsi)
            ^(?:
            [[:space:]]
            |
            </?(?:br|div)\ ?/?>
            )*$
        ",
        )
    });
    RE.is_match(text)
}

fn static_regex(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("static regex must compile: {err}"))
}

fn push_bounded(output: &mut String, chunk: &str) -> MataResult<()> {
    let next_len = output.len().saturating_add(chunk.len());
    if next_len > TEMPLATE_OUTPUT_BYTES_MAX {
        return Err(MataError::BoundExceeded {
            name: "template_output_bytes",
            limit: TEMPLATE_OUTPUT_BYTES_MAX,
        });
    }
    output.push_str(chunk);
    Ok(())
}

/// Applies built-in filters in order. The first filter upstream does not know stops the
/// chain: upstream hands the rest to add-on hooks, which with none installed return the
/// text unchanged, so later filters (even built-in ones) never run.
fn apply_filters(
    text: &str,
    filters: &[String],
    field_name: &str,
    ctx: &RenderContext<'_>,
) -> String {
    let names: Vec<&str> = filters.iter().map(String::as_str).collect();
    // `type:cloze` and `type:nc` are special; any other `type:` combination is plain `type`.
    let names: &[&str] = match names.as_slice() {
        ["cloze", "type"] => &["type-cloze"],
        ["nc", "type"] => &["type-nc"],
        [.., "type"] => &["type"],
        other => other,
    };
    let mut text = text.to_string();
    for name in names {
        match apply_filter(name, &text, field_name, ctx) {
            Some(next) => text = next,
            None => break,
        }
    }
    text
}

/// `None` for a filter upstream does not implement.
fn apply_filter(
    name: &str,
    text: &str,
    field_name: &str,
    ctx: &RenderContext<'_>,
) -> Option<String> {
    let question = !ctx.reveal_cloze;
    Some(match name {
        "text" => strip_html(text),
        "furigana" => furigana(text, Ruby::Markup),
        "kanji" => furigana(text, Ruby::Base),
        "kana" => furigana(text, Ruby::Reading),
        "type" => format!("[[type:{field_name}]]"),
        "type-cloze" => format!("[[type:cloze:{field_name}]]"),
        "type-nc" => format!("[[type:nc:{field_name}]]"),
        "hint" => hint(text, field_name),
        "cloze" => crate::cloze::cloze_filter(text, cloze_ordinal(ctx), question),
        "cloze-only" => crate::cloze::cloze_only_filter(text, cloze_ordinal(ctx), question),
        // An empty filter name (two colons in a row) is ignored.
        "" => text.to_string(),
        _ => {
            let options = name.strip_prefix("tts ")?;
            format!("[anki:tts lang={options}]{text}[/anki:tts]")
        }
    })
}

fn cloze_ordinal(ctx: &RenderContext<'_>) -> u16 {
    ctx.cloze_ordinal
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(1)
}

#[derive(Debug, Clone, Copy)]
enum Ruby {
    Markup,
    Base,
    Reading,
}

/// `base[reading]` groups; the optional leading space is consumed, as upstream joins
/// space-separated groups. `[sound:..]` tags are left alone.
fn furigana(text: &str, mode: Ruby) -> String {
    static FURIGANA: LazyLock<Regex> = LazyLock::new(|| static_regex(r" ?([^ >]+?)\[(.+?)\]"));
    FURIGANA
        .replace_all(&text.replace("&nbsp;", " "), |caps: &Captures<'_>| {
            let whole = caps.get(0).map_or("", |m| m.as_str());
            let base = caps.get(1).map_or("", |m| m.as_str());
            let reading = caps.get(2).map_or("", |m| m.as_str());
            if reading.starts_with("sound:") {
                return whole.to_string();
            }
            match mode {
                Ruby::Markup => format!("<ruby><rb>{base}</rb><rt>{reading}</rt></ruby>"),
                Ruby::Base => base.to_string(),
                Ruby::Reading => reading.to_string(),
            }
        })
        .into_owned()
}

/// A click-to-reveal link. The DOM id is upstream's: the first 8 bytes of
/// BLAKE3(text ‖ field name), so cards render identically in Anki and Mata.
fn hint(text: &str, field_name: &str) -> String {
    if text.trim().is_empty() {
        return text.to_string();
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(text.as_bytes());
    hasher.update(field_name.as_bytes());
    let id: String = hasher.finalize().as_bytes()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(
        r##"
<a class=hint href="#"
onclick="this.style.display='none';
document.getElementById('hint{id}').style.display='block';
return false;" draggable=false>
{field_name}</a>
<div id="hint{id}" class=hint style="display: none">{text}</div>
"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn render(template: &str, pairs: &[(&str, &str)]) -> MataResult<String> {
        let f = fields(pairs);
        render_template(
            template,
            &RenderContext {
                fields: &f,
                front_side: None,
                cloze_ordinal: None,
                reveal_cloze: false,
            },
        )
    }

    #[test]
    fn special_fields_render_and_note_fields_win() -> MataResult<()> {
        let names = ["Front".to_string(), "Card".to_string()];
        let values = ["a".to_string(), "mine".to_string()];
        let tags = ["n5".to_string(), "verb".to_string()];
        let map = card_field_map(
            &names,
            &values,
            &SpecialFields {
                tags: &tags,
                notetype_name: "Lapis",
                deck_name: Some("日本語::Mining"),
                template_name: "Mining Card",
                card_id: 42,
                card_flags: 0,
            },
        );
        let out = render_template(
            "{{Front}}|{{Tags}}|{{Type}}|{{Deck}}|{{Subdeck}}|{{CardFlag}}|{{Card}}|{{CardID}}|{{#Tags}}t{{/Tags}}",
            &RenderContext {
                fields: &map,
                front_side: None,
                cloze_ordinal: None,
                reveal_cloze: false,
            },
        )?;
        assert_eq!(out, "a|n5 verb|Lapis|日本語::Mining|Mining|flag0|mine|42|t");

        let orphan = card_field_map(
            &[],
            &[],
            &SpecialFields {
                tags: &[],
                notetype_name: "",
                deck_name: None,
                template_name: "",
                card_id: 1,
                card_flags: 3,
            },
        );
        assert_eq!(orphan["Deck"], "(Deck)");
        assert_eq!(orphan["Subdeck"], "(Deck)");
        assert_eq!(orphan["CardFlag"], "flag3");
        assert_eq!(orphan["Tags"], "");
        Ok(())
    }

    fn cloze(text: &str, ord: u32, reveal: bool) -> String {
        let f = fields(&[("Text", text)]);
        render_template(
            "{{cloze:Text}}",
            &RenderContext {
                fields: &f,
                front_side: None,
                cloze_ordinal: Some(ord),
                reveal_cloze: reveal,
            },
        )
        .unwrap_or_else(|e| e.to_string())
    }

    #[test]
    fn furigana_matches_upstream_markup() -> MataResult<()> {
        let tpl = "{{furigana:F}}|{{kana:F}}|{{kanji:F}}";
        assert_eq!(
            render(tpl, &[("F", "読[どく]書[しょ]")])?,
            "<ruby><rb>読</rb><rt>どく</rt></ruby><ruby><rb>書</rb><rt>しょ</rt></ruby>|どくしょ|読書"
        );
        // The space before a group is consumed; `[sound:]` is not a reading.
        assert_eq!(
            render(tpl, &[("F", "日本[にほん] 語[ご] [sound:a.mp3]")])?,
            "<ruby><rb>日本</rb><rt>にほん</rt></ruby><ruby><rb>語</rb><rt>ご</rt></ruby> [sound:a.mp3]|にほんご [sound:a.mp3]|日本語 [sound:a.mp3]"
        );
        assert_eq!(render(tpl, &[("F", "漢[]")])?, "漢[]|漢[]|漢[]");
        Ok(())
    }

    #[test]
    fn cloze_markup_matches_upstream() {
        let text = "{{c1::one}} {{c2::two::hint}}";
        assert_eq!(
            cloze(text, 1, false),
            r#"<span class="cloze" data-cloze="one" data-ordinal="1">[...]</span> <span class="cloze-inactive" data-ordinal="2">two</span>"#
        );
        assert_eq!(
            cloze(text, 2, false),
            r#"<span class="cloze-inactive" data-ordinal="1">one</span> <span class="cloze" data-cloze="two" data-ordinal="2">[hint]</span>"#
        );
        assert_eq!(
            cloze(text, 2, true),
            r#"<span class="cloze-inactive" data-ordinal="1">one</span> <span class="cloze" data-ordinal="2">two</span>"#
        );
        // No deletion for this card: upstream renders the field as blank.
        assert_eq!(cloze(text, 3, false), "");
    }

    #[test]
    fn nested_and_multi_ordinal_clozes() {
        assert_eq!(
            cloze("{{c1::a {{c2::b}}}} {{c1,3::c}}", 2, false),
            r#"<span class="cloze-inactive" data-ordinal="1">a <span class="cloze" data-cloze="b" data-ordinal="2">[...]</span></span> <span class="cloze-inactive" data-ordinal="1,3">c</span>"#
        );
        assert_eq!(
            cloze("{{c1::<b>x</b> & y}}", 1, false),
            r#"<span class="cloze" data-cloze="&lt;b&gt;x&lt;&#x2F;b&gt;&#x20;&amp;&#x20;y" data-ordinal="1">[...]</span>"#
        );
    }

    #[test]
    fn stray_braces_are_text_and_unknown_fields_are_errors() -> MataResult<()> {
        assert_eq!(render("a {{ b", &[])?, "a {{ b");
        assert_eq!(render("{{#", &[])?, "{{#");
        assert_eq!(render("{{c1::{{unknown:F}}}}::", &[("F", "x")])?, "x}}::");
        assert!(matches!(
            render("{{Missing}}", &[]),
            Err(MataError::Template(_))
        ));
        assert!(matches!(
            render("{{#Missing}}x{{/Missing}}", &[]),
            Err(MataError::Template(_))
        ));
        assert_eq!(render("{{#c3}}x{{/c3}}{{^c3}}y{{/c3}}", &[])?, "y");
        // Errors inside a hidden section still count.
        assert!(render("{{#F}}{{Missing}}{{/F}}", &[("F", "")]).is_err());
        Ok(())
    }

    #[test]
    fn filters_chain_and_stop_at_unknown() -> MataResult<()> {
        assert_eq!(render("{{text:F}}", &[("F", "<b>a</b>&amp;b")])?, "a&b");
        // `unknown` stops the chain before `text` runs.
        assert_eq!(
            render("{{text:unknown:F}}", &[("F", "<b>a</b>")])?,
            "<b>a</b>"
        );
        assert_eq!(
            render("{{type:F}}{{type:cloze:F}}", &[("F", "x")])?,
            "[[type:F]][[type:cloze:F]]"
        );
        assert_eq!(
            render("{{tts en_US voices=Bob:F}}", &[("F", "hi")])?,
            "[anki:tts lang=en_US voices=Bob]hi[/anki:tts]"
        );
        Ok(())
    }

    #[test]
    fn hint_id_matches_upstream() -> MataResult<()> {
        assert!(render("{{hint:field}}", &[("field", "foo")])?.contains("hint83fe48607f0f3a66"));
        Ok(())
    }

    #[test]
    fn conditionals_use_upstream_emptiness() -> MataResult<()> {
        assert_eq!(render("{{#F}}y{{/F}}", &[("F", " <br> <div></div>")])?, "");
        assert_eq!(render("{{^F}}n{{/F}}", &[("F", "<br/>")])?, "n");
        assert_eq!(render("<!--{{F}}-->{{F}}", &[("F", "v")])?, "<!--{{F}}-->v");
        assert_eq!(render("{{=<% %>=}}<%F%>{{F}}", &[("F", "v")])?, "v{{F}}");
        Ok(())
    }
}
