//! A forgiving HTML tree for note fields.
//!
//! Field HTML is machine-written (Yomitan structured content, Anki's editor) and small, so
//! a full HTML5 parser buys nothing here. Recovery follows browsers where it matters for
//! these inputs: void elements never take children, an end tag closes every element
//! opened after its match, and a stray end tag is dropped.

use crate::html_text::decode_entities;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Text(String),
    Element(Element),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// Lowercased.
    pub tag: String,
    /// In source order; names lowercased, values entity-decoded.
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
}

const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

impl Element {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Structured-content role (`data-sc-content`), Yomitan's semantic marker.
    pub fn role(&self) -> Option<&str> {
        self.attr("data-sc-content")
    }

    pub fn elements(&self) -> impl Iterator<Item = &Element> {
        self.children.iter().filter_map(|node| match node {
            Node::Element(element) => Some(element),
            Node::Text(_) => None,
        })
    }

    /// Depth-first descendants (excluding self) for which `stop` is false are searched
    /// below; the first match of `pred` on each branch is returned without descending.
    pub fn find_all<'a>(&'a self, pred: &dyn Fn(&Element) -> bool, out: &mut Vec<&'a Element>) {
        for child in self.elements() {
            if pred(child) {
                out.push(child);
            } else {
                child.find_all(pred, out);
            }
        }
    }

    pub fn find_role(&self, role: &str) -> Vec<&Element> {
        let mut out = Vec::new();
        self.find_all(&|e| e.role() == Some(role), &mut out);
        out
    }

    pub fn first_role(&self, role: &str) -> Option<&Element> {
        self.find_role(role).into_iter().next()
    }

    /// Visible text: `<rt>`/`<rp>` readings dropped, `<br>` as a newline, whitespace runs
    /// collapsed to one space and trimmed.
    pub fn text(&self) -> String {
        let mut raw = String::new();
        collect_text(&self.children, &mut raw);
        collapse_whitespace(&raw)
    }
}

fn collect_text(nodes: &[Node], out: &mut String) {
    for node in nodes {
        match node {
            Node::Text(text) => out.push_str(text),
            Node::Element(e) if is_invisible(e) => {}
            Node::Element(e) if e.tag == "br" => out.push('\n'),
            Node::Element(e) => collect_text(&e.children, out),
        }
    }
}

/// Elements whose content is never shown as text: ruby readings (callers that want them
/// read `<rt>` directly), and the stylesheets and scripts newer Yomitan output embeds.
pub fn is_invisible(e: &Element) -> bool {
    matches!(e.tag.as_str(), "rt" | "rp" | "style" | "script")
}

/// Collapses runs of whitespace (keeping newlines from `<br>` as single newlines) and trims.
pub fn collapse_whitespace(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending: Option<char> = None;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            let kind = if ch == '\n' { '\n' } else { ' ' };
            pending = Some(match pending {
                Some('\n') => '\n',
                _ => kind,
            });
        } else {
            if let Some(space) = pending.take()
                && !out.is_empty()
            {
                out.push(space);
            }
            out.push(ch);
        }
    }
    out
}

/// Parses `html` into top-level nodes.
pub fn parse(html: &str) -> Vec<Node> {
    let mut stack: Vec<Element> = vec![Element {
        tag: String::new(),
        attrs: Vec::new(),
        children: Vec::new(),
    }];
    let mut rest = html;
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            push_text(&mut stack, rest);
            break;
        };
        push_text(&mut stack, &rest[..lt]);
        rest = &rest[lt..];
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").map_or("", |end| &after[end + 3..]);
            continue;
        }
        let Some(gt) = tag_end(rest) else {
            // An unterminated `<` is text, as browsers treat it.
            push_text(&mut stack, rest);
            break;
        };
        let inner = &rest[1..gt];
        rest = &rest[gt + 1..];
        if let Some(name) = inner.strip_prefix('/') {
            close(&mut stack, &name.trim().to_ascii_lowercase());
        } else if inner.starts_with('!') || inner.starts_with('?') {
            // Doctype or processing instruction: nothing to render.
        } else {
            open(&mut stack, inner);
        }
    }
    while stack.len() > 1 {
        pop_into_parent(&mut stack);
    }
    stack.pop().map(|root| root.children).unwrap_or_default()
}

/// Index of the `>` ending the tag at the start of `s`, skipping quoted attribute values.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, ch) in s.char_indices().skip(1) {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(ch),
            (None, '>') => return Some(i),
            (None, '<') if i == 1 => return None,
            _ => {}
        }
    }
    None
}

fn push_text(stack: &mut [Element], text: &str) {
    if text.is_empty() {
        return;
    }
    let decoded = decode_entities(text);
    if let Some(top) = stack.last_mut() {
        if let Some(Node::Text(prev)) = top.children.last_mut() {
            prev.push_str(&decoded);
        } else {
            top.children.push(Node::Text(decoded));
        }
    }
}

fn open(stack: &mut Vec<Element>, inner: &str) {
    let self_closing = inner.trim_end().ends_with('/');
    let inner = inner.trim_end().trim_end_matches('/');
    let name_end = inner
        .find(|c: char| c.is_whitespace())
        .unwrap_or(inner.len());
    let tag = inner[..name_end].to_ascii_lowercase();
    if tag.is_empty() {
        return;
    }
    let element = Element {
        attrs: parse_attrs(&inner[name_end..]),
        tag,
        children: Vec::new(),
    };
    if self_closing || VOID_TAGS.contains(&element.tag.as_str()) {
        if let Some(top) = stack.last_mut() {
            top.children.push(Node::Element(element));
        }
    } else {
        stack.push(element);
    }
}

fn close(stack: &mut Vec<Element>, tag: &str) {
    // Index 0 is the synthetic root, which no end tag may close.
    let Some(depth) = stack.iter().rposition(|e| e.tag == tag).filter(|&d| d > 0) else {
        return;
    };
    while stack.len() > depth {
        pop_into_parent(stack);
    }
}

fn pop_into_parent(stack: &mut Vec<Element>) {
    if let Some(done) = stack.pop()
        && let Some(parent) = stack.last_mut()
    {
        parent.children.push(Node::Element(done));
    }
}

fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let mut rest = s.trim_start();
    while !rest.is_empty() {
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(rest.len());
        let name = rest[..name_end].to_ascii_lowercase();
        rest = rest[name_end..].trim_start();
        let value = if let Some(after) = rest.strip_prefix('=') {
            let after = after.trim_start();
            match after.chars().next() {
                Some(q @ ('"' | '\'')) => {
                    let body = &after[1..];
                    let end = body.find(q).unwrap_or(body.len());
                    rest = body.get(end + 1..).unwrap_or("");
                    body[..end].to_string()
                }
                _ => {
                    let end = after
                        .find(|c: char| c.is_whitespace())
                        .unwrap_or(after.len());
                    rest = &after[end..];
                    after[..end].to_string()
                }
            }
        } else {
            String::new()
        };
        if !name.is_empty() {
            attrs.push((name, decode_entities(&value)));
        }
        rest = rest.trim_start();
    }
    attrs
}

/// Wraps top-level nodes so callers can query them like one element.
pub fn fragment(html: &str) -> Element {
    Element {
        tag: String::new(),
        attrs: Vec::new(),
        children: parse(html),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nests_recovers_and_decodes() {
        let root = fragment(
            r#"<div class="a" data-sc-content="glossary"><ul><li>x &amp; y<li>z</ul><br>t</span>end"#,
        );
        let Some(div) = root.elements().next() else {
            panic!("expected an element")
        };
        assert_eq!(div.role(), Some("glossary"));
        assert_eq!(div.attr("class"), Some("a"));
        // `<li>z` nests inside the unclosed `<li>`; the end tag of `ul` closes both.
        assert_eq!(div.text(), "x & yz\ntend");
    }

    #[test]
    fn ruby_readings_are_not_text() {
        let root = fragment("<ruby>読<rt>よ</rt></ruby>む<!-- c -->");
        assert_eq!(root.text(), "読む");
    }

    #[test]
    fn quoted_gt_and_unterminated_lt() {
        let root = fragment(r#"<img alt="a > b" src="x.png">1 < 2"#);
        let Some(img) = root.elements().next() else {
            panic!("expected an element")
        };
        assert_eq!(img.attr("src"), Some("x.png"));
        assert_eq!(img.attr("alt"), Some("a > b"));
        assert_eq!(root.text(), "1 < 2");
    }
}
