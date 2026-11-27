//! The `{{cloze:}}` and `{{cloze-only:}}` filters, as upstream rslib's `cloze.rs` renders
//! them: nested deletions, multi-ordinal `{{c1,2::..}}`, hints, inactive spans carrying
//! their ordinals, image-occlusion shapes and HTML stripped inside MathJax.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::LazyLock;

use htmlescape::encode_attribute;
use regex::{Captures, Regex};

use crate::html_text::strip_html_preserving_entities;

/// Upstream ignores openings past this nesting depth (their text stays in the enclosing
/// deletion), which also bounds recursion here.
const OPEN_CLOZES_MAX: usize = 10;

enum Token<'a> {
    /// Ordinals as written, deduplicated and sorted.
    OpenCloze(Vec<u16>),
    Text(&'a str),
    CloseCloze,
}

/// `{{c<digits/commas>::`; the ordinals and the rest of the input.
fn open_cloze(text: &str) -> Option<(Vec<u16>, &str)> {
    let rest = text.strip_prefix("{{c")?;
    let digits_end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == ','))
        .unwrap_or(rest.len());
    let ordinals: BTreeSet<u16> = rest[..digits_end]
        .split(',')
        .filter_map(|s| s.parse().ok())
        .collect();
    if ordinals.is_empty() {
        return None;
    }
    let rest = rest[digits_end..].strip_prefix("::")?;
    Some((ordinals.into_iter().collect(), rest))
}

fn tokenize(mut text: &str) -> Vec<Token<'_>> {
    let mut out = Vec::new();
    while !text.is_empty() {
        if let Some((ordinals, rest)) = open_cloze(text) {
            out.push(Token::OpenCloze(ordinals));
            text = rest;
        } else if let Some(rest) = text.strip_prefix("}}") {
            out.push(Token::CloseCloze);
            text = rest;
        } else {
            let end = text
                .char_indices()
                .skip(1)
                .find(|(i, _)| open_cloze(&text[*i..]).is_some() || text[*i..].starts_with("}}"))
                .map_or(text.len(), |(i, _)| i);
            out.push(Token::Text(&text[..end]));
            text = &text[end..];
        }
    }
    out
}

enum TextOrCloze<'a> {
    Text(&'a str),
    Cloze(Cloze<'a>),
}

struct Cloze<'a> {
    ordinals: Vec<u16>,
    nodes: Vec<TextOrCloze<'a>>,
    hint: Option<&'a str>,
}

impl Cloze<'_> {
    fn hint(&self) -> &str {
        self.hint.unwrap_or("...")
    }

    fn clozed_text(&self) -> String {
        let mut buf = String::new();
        for node in &self.nodes {
            match node {
                TextOrCloze::Text(text) => buf.push_str(text),
                TextOrCloze::Cloze(cloze) => buf.push_str(&cloze.clozed_text()),
            }
        }
        buf
    }

    fn image_occlusion(&self) -> Option<&str> {
        match self.nodes.first()? {
            TextOrCloze::Text(text) => text.strip_prefix("image-occlusion:"),
            TextOrCloze::Cloze(_) => None,
        }
    }
}

fn ordinals_str(ordinals: &[u16]) -> String {
    ordinals
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn parse(text: &str) -> Vec<TextOrCloze<'_>> {
    let mut open: Vec<Cloze<'_>> = Vec::new();
    let mut output = Vec::new();
    for token in tokenize(text) {
        match token {
            Token::OpenCloze(ordinals) => {
                if open.len() < OPEN_CLOZES_MAX {
                    open.push(Cloze {
                        ordinals,
                        nodes: Vec::new(),
                        hint: None,
                    });
                }
            }
            Token::Text(mut text) => match open.last_mut() {
                Some(cloze) => {
                    if !text.starts_with("image-occlusion:")
                        && let Some((head, tail)) = text.split_once("::")
                    {
                        text = head;
                        cloze.hint = Some(tail);
                    }
                    cloze.nodes.push(TextOrCloze::Text(text));
                }
                None => output.push(TextOrCloze::Text(text)),
            },
            Token::CloseCloze => match open.pop() {
                Some(cloze) => match open.last_mut() {
                    Some(outer) => outer.nodes.push(TextOrCloze::Cloze(cloze)),
                    None => output.push(TextOrCloze::Cloze(cloze)),
                },
                None => output.push(TextOrCloze::Text("}}")),
            },
        }
    }
    // Deletions never closed are dropped with their text, as upstream drops them.
    output
}

fn reveal(cloze: &Cloze<'_>, ord: u16, question: bool, found: &mut bool, buf: &mut String) {
    let active = cloze.ordinals.contains(&ord);
    *found |= active;
    if let Some(shape) = cloze.image_occlusion() {
        buf.push_str(&image_occlusion(shape, question, active, &cloze.ordinals));
        return;
    }
    let children = |buf: &mut String, found: &mut bool| {
        for node in &cloze.nodes {
            match node {
                TextOrCloze::Text(text) => buf.push_str(text),
                TextOrCloze::Cloze(inner) => reveal(inner, ord, question, found, buf),
            }
        }
    };
    let ordinals = ordinals_str(&cloze.ordinals);
    match (question, active) {
        (true, true) => {
            let mut content = String::new();
            children(&mut content, found);
            let _ = write!(
                buf,
                r#"<span class="cloze" data-cloze="{}" data-ordinal="{ordinals}">[{}]</span>"#,
                encode_attribute(&content),
                cloze.hint()
            );
        }
        (false, true) => {
            let _ = write!(buf, r#"<span class="cloze" data-ordinal="{ordinals}">"#);
            children(buf, found);
            buf.push_str("</span>");
        }
        (_, false) => {
            let _ = write!(
                buf,
                r#"<span class="cloze-inactive" data-ordinal="{ordinals}">"#
            );
            children(buf, found);
            buf.push_str("</span>");
        }
    }
}

/// Text for card `ord`; blank when the field has no deletion for it, which cloze-overlapper
/// style templates rely on.
fn reveal_cloze_text(text: &str, ord: u16, question: bool) -> String {
    let mut buf = String::new();
    let mut found = false;
    for node in &parse(text) {
        match node {
            TextOrCloze::Text(text) => buf.push_str(text),
            TextOrCloze::Cloze(cloze) => reveal(cloze, ord, question, &mut found, &mut buf),
        }
    }
    if found { buf } else { String::new() }
}

fn reveal_only(node: &TextOrCloze<'_>, ord: u16, question: bool, out: &mut Vec<String>) {
    if let TextOrCloze::Cloze(cloze) = node {
        if cloze.ordinals.contains(&ord) {
            out.push(if question {
                cloze.hint().to_string()
            } else {
                cloze.clozed_text()
            });
        }
        for node in &cloze.nodes {
            reveal_only(node, ord, question, out);
        }
    }
}

static MATHJAX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?xsi)
            (\\[(\[])       # opening tag
            (.*?)           # inner content
            (\\[])])        # closing tag
           ",
    )
    .unwrap_or_else(|err| panic!("static regex must compile: {err}"))
});

pub(crate) fn cloze_filter(text: &str, ord: u16, question: bool) -> String {
    let revealed = reveal_cloze_text(text, ord, question);
    // Clozes inside MathJax leave span markup MathJax cannot parse.
    MATHJAX
        .replace_all(&revealed, |caps: &Captures<'_>| {
            let part = |i| caps.get(i).map_or("", |m| m.as_str());
            format!(
                "{}{}{}",
                part(1),
                strip_html_preserving_entities(part(2)),
                part(3)
            )
        })
        .into_owned()
}

pub(crate) fn cloze_only_filter(text: &str, ord: u16, question: bool) -> String {
    let mut out = Vec::new();
    for node in &parse(text) {
        reveal_only(node, ord, question, &mut out);
    }
    out.join(", ")
}

fn image_occlusion(text: &str, question: bool, active: bool, ordinals: &[u16]) -> String {
    let ords = ordinals_str(ordinals);
    let data = image_cloze_data(text);
    if (question && active) || ordinals.contains(&0) {
        format!(r#"<div class="cloze" data-ordinal="{ords}" {data}></div>"#)
    } else if !active {
        format!(r#"<div class="cloze-inactive" data-ordinal="{ords}" {data}></div>"#)
    } else {
        format!(r#"<div class="cloze-highlight" data-ordinal="{ords}" {data}></div>"#)
    }
}

/// `shape:name=value:...` with `\\` and `\:` escapes in values.
fn parse_image_cloze(text: &str) -> Option<(&str, Vec<(String, String)>)> {
    let (shape, _) = text.split_once(':')?;
    let mut remaining = &text[shape.len()..];
    let mut properties = Vec::new();
    while let Some(rest) = remaining.strip_prefix(':') {
        let Some(eq) = rest.find('=') else { break };
        if eq == 0 {
            break;
        }
        let name = &rest[..eq];
        let mut value = String::new();
        let mut chars = rest[eq + 1..].char_indices();
        let mut end = rest.len() - eq - 1;
        let mut ok = true;
        while let Some((i, c)) = chars.next() {
            match c {
                ':' => {
                    end = i;
                    break;
                }
                '\\' => match chars.next() {
                    Some((_, e @ ('\\' | ':'))) => value.push(e),
                    _ => {
                        ok = false;
                        break;
                    }
                },
                c => value.push(c),
            }
        }
        // Upstream's escaped_transform rejects an empty value and a bad escape.
        if !ok || (value.is_empty() && end == 0) {
            break;
        }
        properties.push((name.to_string(), value));
        remaining = &rest[eq + 1 + end..];
    }
    Some((shape, properties))
}

fn image_cloze_data(text: &str) -> String {
    let mut result = String::new();
    let Some((shape, properties)) = parse_image_cloze(text) else {
        return result;
    };
    if matches!(shape, "rect" | "ellipse" | "polygon" | "text") {
        let _ = write!(result, "data-shape=\"{shape}\" ");
    }
    let empty_or_zero = |v: &str| v.is_empty() || v == "0";
    for (name, value) in properties {
        match name.as_str() {
            "left" | "top" | "angle" | "fill" if !value.is_empty() => {
                let _ = write!(result, "data-{name}=\"{value}\" ");
            }
            "width" | "height" | "rx" | "ry" | "scale" if !empty_or_zero(&value) => {
                let _ = write!(result, "data-{name}=\"{value}\" ");
            }
            "points" if !value.is_empty() => {
                let points: Vec<String> = value
                    .split(' ')
                    .filter_map(|pair| pair.split_once(','))
                    .map(|(x, y)| format!("{x},{y}"))
                    .collect();
                if !points.is_empty() {
                    let _ = write!(result, "data-points=\"{}\" ", points.join(" "));
                }
            }
            "oi" if !value.is_empty() => {
                let _ = write!(result, "data-occludeInactive=\"{value}\" ");
            }
            "text" if !value.is_empty() => {
                let _ = write!(result, "data-text=\"{}\" ", encode_attribute(&value));
            }
            "fs" if !value.is_empty() => {
                let _ = write!(result, "data-font-size=\"{value}\" ");
            }
            _ => {}
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_cloze_data_matches_upstream() {
        assert_eq!(
            image_cloze_data("rect:left=10:top=20:width=30:height=10"),
            r#"data-shape="rect" data-left="10" data-top="20" data-width="30" data-height="10" "#
        );
        assert_eq!(
            image_cloze_data("ellipse:left=15:top=20:width=10:height=20:rx=10:ry=5"),
            r#"data-shape="ellipse" data-left="15" data-top="20" data-width="10" data-height="20" data-rx="10" data-ry="5" "#
        );
        assert_eq!(
            image_cloze_data("polygon:points=0,0 10,10 20,0"),
            r#"data-shape="polygon" data-points="0,0 10,10 20,0" "#
        );
        assert_eq!(
            image_cloze_data(r"text:text=\\foo\:bar\::left=10"),
            r#"data-shape="text" data-text="&#x5C;foo&#x3A;bar&#x3A;" data-left="10" "#
        );
    }

    #[test]
    fn cloze_only_and_mathjax() {
        assert_eq!(
            cloze_only_filter("{{c1::a::h}} {{c1::b}}", 1, true),
            "h, ..."
        );
        assert_eq!(
            cloze_only_filter("{{c1::a::h}} {{c1::b}}", 1, false),
            "a, b"
        );
        assert_eq!(cloze_filter(r"\({{c1::x}}\)", 1, true), r"\([...]\)");
    }

    #[test]
    fn unbalanced_markers() {
        assert!(reveal_cloze_text("a}} {{c1::b}}", 1, false).contains("a}} "));
        assert_eq!(reveal_cloze_text("{{c1::open", 1, false), "");
    }
}
