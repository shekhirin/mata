//! Japanese text with readings: Anki bracket furigana (`読[どく]書[しょ]`), HTML `<ruby>`,
//! and the target word marked by `<b>` (Yomitan, Hoshi Reader) or Jitendex's keyword span.

use std::sync::LazyLock;

use regex::Regex;

use super::dom::{self, Element, Node};
use super::model::Ruby;

/// Anki's furigana syntax (rslib `template_filters.rs`): a base of non-space characters
/// directly before `[reading]`, with one optional leading space that only separates.
static BRACKET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r" ?([^ >\[\]]+?)\[([^\]]*)\]")
        .unwrap_or_else(|e| panic!("bracket furigana regex: {e}"))
});

/// Parses a field that may mix HTML, bracket furigana and target markers.
pub fn parse_field(html: &str) -> Vec<Ruby> {
    let mut out = Vec::new();
    walk(&dom::parse(html), false, &mut out);
    finish(out)
}

/// Parses an element's children (e.g. a Jitendex example sentence).
pub fn parse_element(element: &Element) -> Vec<Ruby> {
    let mut out = Vec::new();
    walk(&element.children, false, &mut out);
    finish(out)
}

fn is_target(element: &Element) -> bool {
    matches!(element.tag.as_str(), "b" | "strong")
        || element.role() == Some("example-keyword")
        || element
            .attr("class")
            .is_some_and(|c| c.split_whitespace().any(|c| c == "term"))
}

fn walk(nodes: &[Node], target: bool, out: &mut Vec<Ruby>) {
    for node in nodes {
        match node {
            Node::Text(text) => brackets(text, target, out),
            Node::Element(e) if e.tag == "ruby" => {
                let reading = e
                    .elements()
                    .filter(|c| c.tag == "rt")
                    .map(Element::text)
                    .collect::<String>();
                let mut base = String::new();
                for child in &e.children {
                    match child {
                        Node::Text(t) => base.push_str(t),
                        Node::Element(c) if c.tag == "rt" || c.tag == "rp" => {}
                        Node::Element(c) => base.push_str(&c.text()),
                    }
                }
                push(
                    out,
                    base.trim(),
                    (!reading.is_empty()).then_some(reading),
                    target,
                );
            }
            Node::Element(e) if e.tag == "br" => push(out, "\n", None, target),
            Node::Element(e) if dom::is_invisible(e) => {}
            Node::Element(e) => walk(&e.children, target || is_target(e), out),
        }
    }
}

fn brackets(text: &str, target: bool, out: &mut Vec<Ruby>) {
    let mut last = 0;
    for caps in BRACKET.captures_iter(text) {
        let (Some(whole), Some(base), Some(reading)) = (caps.get(0), caps.get(1), caps.get(2))
        else {
            continue;
        };
        push(out, &text[last..whole.start()], None, target);
        let reading = reading.as_str().trim();
        push(
            out,
            base.as_str(),
            (!reading.is_empty()).then(|| reading.to_string()),
            target,
        );
        last = whole.end();
    }
    push(out, &text[last..], None, target);
}

fn push(out: &mut Vec<Ruby>, base: &str, reading: Option<String>, target: bool) {
    if base.is_empty() {
        return;
    }
    if reading.is_none()
        && let Some(prev) = out.last_mut()
        && prev.reading.is_none()
        && prev.target == target
    {
        prev.base.push_str(base);
        return;
    }
    out.push(Ruby {
        base: base.to_string(),
        reading,
        target,
    });
}

/// Collapses whitespace inside plain runs and drops runs left empty, as rendered HTML would.
fn finish(runs: Vec<Ruby>) -> Vec<Ruby> {
    let mut out: Vec<Ruby> = Vec::with_capacity(runs.len());
    for run in runs {
        let base = if run.reading.is_some() {
            run.base
        } else {
            squash(&run.base)
        };
        if base.is_empty() {
            continue;
        }
        push(&mut out, &base, run.reading, run.target);
    }
    if let Some(first) = out.first_mut() {
        first.base = first.base.trim_start().to_string();
    }
    if let Some(last) = out.last_mut() {
        last.base = last.base.trim_end().to_string();
    }
    out.retain(|r| !r.base.is_empty());
    out
}

/// Whitespace runs become one space; Japanese text has none, so this only tidies
/// HTML source indentation and the separators Anki's furigana syntax needs.
fn squash(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for ch in s.chars() {
        if ch == '\n' {
            out.push('\n');
            space = false;
        } else if ch.is_whitespace() {
            space = true;
        } else {
            if space && !out.is_empty() && !out.ends_with('\n') {
                out.push(' ');
            }
            space = false;
            out.push(ch);
        }
    }
    if space {
        out.push(' ');
    }
    out
}

/// The kana reading: each run's reading, or its text when it has none.
pub fn reading(runs: &[Ruby]) -> String {
    runs.iter()
        .map(|r| r.reading.as_deref().unwrap_or(&r.base))
        .collect()
}

/// The text without readings.
pub fn plain(runs: &[Ruby]) -> String {
    runs.iter().map(|r| r.base.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(base: &str, reading: Option<&str>, target: bool) -> Ruby {
        Ruby {
            base: base.into(),
            reading: reading.map(Into::into),
            target,
        }
    }

    #[test]
    fn bracket_furigana_with_target() {
        assert_eq!(
            parse_field("こちらが 監獄[かんごく]の<b> 正面[しょうめん]</b>"),
            vec![
                r("こちらが", None, false),
                r("監獄", Some("かんごく"), false),
                r("の", None, false),
                r("正面", Some("しょうめん"), true),
            ]
        );
        assert_eq!(
            parse_field("読[どく]書[しょ]"),
            vec![r("読", Some("どく"), false), r("書", Some("しょ"), false)]
        );
    }

    #[test]
    fn html_ruby_and_keyword_span() {
        let field = r#"<span lang="ja">その<ruby>事<rt>じ</rt></ruby>の<span data-sc-content="example-keyword"><ruby>展<rt>てん</rt></ruby></span>。</span>"#;
        assert_eq!(
            parse_field(field),
            vec![
                r("その", None, false),
                r("事", Some("じ"), false),
                r("の", None, false),
                r("展", Some("てん"), true),
                r("。", None, false),
            ]
        );
    }
}
