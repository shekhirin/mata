//! Yomitan glossary HTML (`{glossary}` / `{single-glossary-…}` markers) into dictionary
//! entries.
//!
//! Structured-content dictionaries mark meaning with `data-sc-content` roles; those are
//! what this reads. Two generations of Yomitan output exist in real collections: inline
//! styles with POS groups as `<ul lang="ja"><li>` and senses as `[data-sc-sense-number]`,
//! and class-based markup with explicit `sense-group` / `sense` roles. Both carry the same
//! roles for glossaries, examples, notes and references.

use std::collections::BTreeSet;

use super::dom::{self, Element};
use super::model::{
    DictionaryEntry, Example, Form, Link, Reference, ReferenceKind, Sense, SenseGroup, SenseInfo,
    Tag, Unparsed,
};
use super::ruby;

/// Roles this parser reads; any other role in a glossary counts as unparsed.
const KNOWN_ROLES: &[&str] = &[
    "glossary",
    "extra-info",
    "example-sentence",
    "example-sentence-a",
    "example-sentence-b",
    "example-keyword",
    "attribution",
    "attribution-footnote",
    "forms",
    "forms-label",
    "forms-header-row",
    "xref",
    "xref-content",
    "xref-glossary",
    "antonym",
    "antonym-content",
    "antonym-glossary",
    "reference-label",
    "sense",
    "sense-group",
    "sense-groups",
    "sense-note",
    "info-gloss",
    "lang-source",
    "lang-source-wasei",
    "part-of-speech-info",
    "misc-info",
    "field-info",
    "dialect-info",
    "redirect-glossary",
    "registered-trademark",
];

/// Labelled notes inside a sense's extra info: `<div>Label</div><div>Text</div>`.
const INFO_ROLES: &[&str] = &[
    "sense-note",
    "info-gloss",
    "lang-source",
    "lang-source-wasei",
    "redirect-glossary",
    "registered-trademark",
];

/// Parses every dictionary entry in a glossary field.
pub fn parse(html: &str, field: &str, unparsed: &mut Vec<Unparsed>) -> Vec<DictionaryEntry> {
    let root = dom::fragment(html);
    let mut items = Vec::new();
    root.find_all(&|e| e.attr("data-dictionary").is_some(), &mut items);
    let entries: Vec<DictionaryEntry> = items
        .into_iter()
        .map(|item| entry(item, field, unparsed))
        .collect();
    if entries.is_empty() && !root.text().is_empty() {
        unparsed.push(Unparsed {
            field: field.into(),
            what: "glossary without dictionary entries".into(),
        });
    }
    entries
}

fn entry(item: &Element, field: &str, unparsed: &mut Vec<Unparsed>) -> DictionaryEntry {
    let dictionary = item.attr("data-dictionary").unwrap_or_default().to_string();
    // "(priority form, ★, Jitendex.org [2025-03-31])": term tags, then the dictionary.
    let tags = item
        .elements()
        .find(|e| e.tag == "i")
        .map(|i| {
            let text = i.text();
            let inner = text.trim().trim_start_matches('(').trim_end_matches(')');
            inner
                .split(", ")
                .map(str::trim)
                .filter(|t| !t.is_empty() && *t != dictionary)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let mut roles = BTreeSet::new();
    collect_roles(item, &mut roles);
    for role in roles.iter().filter(|r| !KNOWN_ROLES.contains(&r.as_str())) {
        unparsed.push(Unparsed {
            field: field.into(),
            what: format!("role {role}"),
        });
    }

    let groups: Vec<SenseGroup> = group_elements(item).into_iter().map(group).collect();
    if groups
        .iter()
        .all(|g| g.senses.iter().all(|s| s.glosses.is_empty()))
    {
        unparsed.push(Unparsed {
            field: field.into(),
            what: format!("{dictionary} entry without glosses"),
        });
    }
    DictionaryEntry {
        dictionary,
        tags,
        groups,
        forms: item.first_role("forms").map(forms).unwrap_or_default(),
        attribution: item
            .first_role("attribution")
            .map(links)
            .unwrap_or_default(),
    }
}

fn collect_roles(element: &Element, out: &mut BTreeSet<String>) {
    for child in element.elements() {
        if let Some(role) = child.role() {
            out.insert(role.to_string());
        }
        collect_roles(child, out);
    }
}

/// Elements each holding one part-of-speech group.
fn group_elements(item: &Element) -> Vec<&Element> {
    let explicit = item.find_role("sense-group");
    if !explicit.is_empty() {
        return explicit;
    }
    let mut lists = Vec::new();
    item.find_all(
        &|e| e.tag == "ul" && e.attr("lang") == Some("ja") && e.role().is_none(),
        &mut lists,
    );
    let groups: Vec<&Element> = lists
        .iter()
        .flat_map(|ul| ul.elements())
        .filter(|li| li.tag == "li" && li.role() != Some("forms"))
        .collect();
    if groups.is_empty() {
        vec![item]
    } else {
        groups
    }
}

fn is_sense(e: &Element) -> bool {
    e.role() == Some("sense") || e.attr("data-sc-sense-number").is_some()
}

/// Regions whose tags and text belong to something other than the sense they sit in.
fn is_nested_content(e: &Element) -> bool {
    matches!(
        e.role(),
        Some("glossary" | "extra-info" | "forms" | "attribution")
    ) || e.tag == "i"
}

fn group(element: &Element) -> SenseGroup {
    let mut senses = Vec::new();
    element.find_all(&is_sense, &mut senses);
    let mut pos = Vec::new();
    tags_outside(element, &|e| is_sense(e) || is_nested_content(e), &mut pos);
    let restrictions = restrictions(element, &|e| is_sense(e) || is_nested_content(e));
    if senses.is_empty() {
        // One sense with no wrapper: its tags are the group's parts of speech.
        return SenseGroup {
            parts_of_speech: pos,
            restrictions,
            senses: vec![sense(element, false)],
        };
    }
    SenseGroup {
        parts_of_speech: pos,
        restrictions,
        senses: senses.into_iter().map(|s| sense(s, true)).collect(),
    }
}

/// Jitendex marks a group or sense valid for some forms only with this title (no role in
/// the inline generation): `<span title=…>〔載せる only〕</span>`.
const RESTRICTION_TITLE: &str = "valid only for these forms and/or readings";

fn restrictions(element: &Element, skip: &dyn Fn(&Element) -> bool) -> Vec<String> {
    let mut found = Vec::new();
    collect_titled(element, RESTRICTION_TITLE, skip, &mut found);
    found
        .into_iter()
        .map(|e| {
            let text = e.text();
            let inner = text
                .trim()
                .trim_start_matches('〔')
                .trim_end_matches('〕')
                .trim();
            inner
                .strip_suffix(" only")
                .unwrap_or(inner)
                .trim()
                .to_string()
        })
        .filter(|r| !r.is_empty())
        .collect()
}

fn collect_titled<'a>(
    element: &'a Element,
    title: &str,
    skip: &dyn Fn(&Element) -> bool,
    out: &mut Vec<&'a Element>,
) {
    for child in element.elements() {
        if child.attr("title") == Some(title) {
            out.push(child);
        } else if !skip(child) {
            collect_titled(child, title, skip, out);
        }
    }
}

/// Tag spans (`data-sc-code`) under `element`, not descending into `skip` regions.
fn tags_outside(element: &Element, skip: &dyn Fn(&Element) -> bool, out: &mut Vec<Tag>) {
    for child in element.elements() {
        if child.attr("data-sc-code").is_some() {
            out.push(Tag {
                code: child.attr("data-sc-code").map(String::from),
                label: child.text(),
                description: child.attr("title").map(String::from),
            });
        } else if !skip(child) {
            tags_outside(child, skip, out);
        }
    }
}

fn sense(element: &Element, own_tags: bool) -> Sense {
    let mut tags = Vec::new();
    if own_tags {
        tags_outside(element, &is_nested_content, &mut tags);
    }
    let restrictions = if own_tags {
        restrictions(element, &is_nested_content)
    } else {
        Vec::new()
    };
    let glosses = element
        .find_role("glossary")
        .into_iter()
        .flat_map(|g| {
            let items: Vec<String> = g
                .elements()
                .filter(|li| li.tag == "li")
                .map(Element::text)
                .collect();
            if items.is_empty() {
                vec![g.text()]
            } else {
                items
            }
        })
        .filter(|g| !g.is_empty())
        .collect();
    let mut info = Vec::new();
    let mut examples = Vec::new();
    let mut references = Vec::new();
    for extra in element.find_role("extra-info") {
        for role in INFO_ROLES {
            info.extend(extra.find_role(role).into_iter().filter_map(labelled));
        }
        examples.extend(extra.find_role("example-sentence").into_iter().map(example));
        references.extend(
            extra
                .find_role("xref")
                .into_iter()
                .map(|e| reference(e, ReferenceKind::SeeAlso)),
        );
        references.extend(
            extra
                .find_role("antonym")
                .into_iter()
                .map(|e| reference(e, ReferenceKind::Antonym)),
        );
    }
    Sense {
        tags,
        restrictions,
        glosses,
        info,
        examples,
        references,
    }
}

/// `<div>Label</div><div>Text</div>`; a role with only text keeps it unlabelled.
fn labelled(e: &Element) -> Option<SenseInfo> {
    let parts: Vec<String> = e
        .elements()
        .map(Element::text)
        .filter(|t| !t.is_empty())
        .collect();
    match parts.as_slice() {
        [label, rest @ ..] if !rest.is_empty() => Some(SenseInfo {
            label: label.clone(),
            text: rest.join(" "),
        }),
        _ => {
            let text = e.text();
            (!text.is_empty()).then(|| SenseInfo {
                label: String::new(),
                text,
            })
        }
    }
}

fn example(e: &Element) -> Example {
    let japanese = e
        .first_role("example-sentence-a")
        .map(ruby::parse_element)
        .unwrap_or_default();
    let translation = e
        .first_role("example-sentence-b")
        .map(|b| text_without(b, "attribution-footnote"))
        .unwrap_or_default();
    Example {
        japanese,
        translation,
    }
}

fn text_without(e: &Element, role: &str) -> String {
    let mut copy = e.clone();
    strip_role(&mut copy, role);
    copy.text()
}

fn strip_role(e: &mut Element, role: &str) {
    e.children
        .retain(|c| !matches!(c, dom::Node::Element(c) if c.role() == Some(role)));
    for child in &mut e.children {
        if let dom::Node::Element(c) = child {
            strip_role(c, role);
        }
    }
}

fn reference(e: &Element, kind: ReferenceKind) -> Reference {
    let gloss_role = match kind {
        ReferenceKind::SeeAlso => "xref-glossary",
        ReferenceKind::Antonym => "antonym-glossary",
    };
    let content_role = match kind {
        ReferenceKind::SeeAlso => "xref-content",
        ReferenceKind::Antonym => "antonym-content",
    };
    let word = e
        .first_role(content_role)
        .or_else(|| {
            let mut links = Vec::new();
            e.find_all(&|c| c.tag == "a", &mut links);
            links.into_iter().next()
        })
        .map(|w| ruby::plain(&ruby::parse_element(w)))
        .unwrap_or_default();
    let gloss = e
        .first_role(gloss_role)
        .map(Element::text)
        .filter(|g| !g.is_empty());
    Reference { kind, word, gloss }
}

/// The forms table: written forms across the header, readings down the side, each cell's
/// status in its marker's title.
fn forms(e: &Element) -> Vec<Form> {
    let mut rows = Vec::new();
    e.find_all(&|c| c.tag == "tr", &mut rows);
    let cells = |row: &Element| {
        row.elements()
            .filter(|c| c.tag == "th" || c.tag == "td")
            .cloned()
            .collect::<Vec<_>>()
    };
    let Some((header, body)) = rows.split_first() else {
        return Vec::new();
    };
    let written: Vec<String> = cells(header).iter().map(Element::text).collect();
    let mut out = Vec::new();
    for row in body {
        let row_cells = cells(row);
        let Some((reading_cell, statuses)) = row_cells.split_first() else {
            continue;
        };
        let reading = reading_cell.text();
        for (column, cell) in statuses.iter().enumerate() {
            let Some(text) = written.get(column + 1) else {
                continue;
            };
            let status = status_of(cell);
            if !status.is_empty() {
                out.push(Form {
                    text: text.clone(),
                    reading: reading.clone(),
                    status,
                });
            }
        }
    }
    out
}

fn status_of(cell: &Element) -> String {
    let mut titled = Vec::new();
    cell.find_all(&|c| c.attr("title").is_some(), &mut titled);
    titled
        .first()
        .and_then(|c| c.attr("title"))
        .or_else(|| cell.attr("title"))
        .map(String::from)
        .unwrap_or_else(|| cell.text())
}

/// Attribution reads "JMdict | Tatoeba [1][2]": sources separated by `|`, each a label and
/// links, where footnote links (`[1]`) point at the cited examples. One link per source
/// is kept: the first.
fn links(e: &Element) -> Vec<Link> {
    let mut segments: Vec<(String, Option<String>)> = vec![(String::new(), None)];
    collect_segments(&e.children, &mut segments);
    segments
        .into_iter()
        .map(|(label, url)| Link {
            label: dom::collapse_whitespace(&label),
            url,
        })
        .filter(|l| !l.label.is_empty())
        .collect()
}

fn is_footnote(label: &str) -> bool {
    let label = label.trim();
    label.starts_with('[')
        && label.ends_with(']')
        && label[1..label.len() - 1]
            .chars()
            .all(|c| c.is_ascii_digit())
}

fn collect_segments(nodes: &[dom::Node], segments: &mut Vec<(String, Option<String>)>) {
    for node in nodes {
        match node {
            dom::Node::Text(text) => {
                for (i, part) in text.split('|').enumerate() {
                    if i > 0 {
                        segments.push((String::new(), None));
                    }
                    if let Some((label, _)) = segments.last_mut() {
                        label.push_str(part);
                    }
                }
            }
            dom::Node::Element(a) if a.tag == "a" => {
                let label = text_without(a, "attribution-footnote");
                if let Some((current, url)) = segments.last_mut() {
                    if !is_footnote(&label) {
                        current.push(' ');
                        current.push_str(&label);
                    }
                    if url.is_none() {
                        *url = a.attr("href").map(String::from);
                    }
                }
            }
            dom::Node::Element(other)
                if other.role() == Some("attribution-footnote") || dom::is_invisible(other) => {}
            dom::Node::Element(other) => collect_segments(&other.children, segments),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 2025 Yomitan shape: POS groups as `ul[lang=ja] > li`, numbered senses.
    const INLINE: &str = r#"<div class="yomitan-glossary"><ol><li data-dictionary="Jitendex.org [2025-03-31]"><i>(priority form, ★, Jitendex.org [2025-03-31])</i> <span><ul lang="ja"><li><span title="noun (common) (futsuumeishi)" data-sc-code="n">noun</span><span title="valid only for these forms and/or readings"><span>〔</span>人数 only<span>〕</span></span><ol><li data-sc-sense-number="1"><ul data-sc-content="glossary"><li>the number of people</li></ul><div data-sc-content="extra-info"><div><div data-sc-content="example-sentence"><div data-sc-content="example-sentence-a">敵側の<span data-sc-content="example-keyword">人数</span>は多い。</div><div data-sc-content="example-sentence-b">The enemy had numbers.<span data-sc-content="attribution-footnote">[1]</span></div></div><div data-sc-content="sense-note"><div>Note</div><div>occ. written as X</div></div></div></div></li><li data-sc-sense-number="2"><span data-sc-code="uk" title="word usually written using kana alone">kana</span><ul data-sc-content="glossary"><li>many people</li></ul></li></ol></li><li data-sc-content="forms"><span title="spelling and reading variants">forms</span><table><tr><th></th><th>人数</th></tr><tr><th>にんずう</th><td><div title="high priority form">△</div></td></tr></table></li></ul><div data-sc-content="attribution"><a href="https://www.edrdg.org/x">JMdict</a> | <a href="https://tatoeba.org/y">Tatoeba</a></div></span></li></ol></div>"#;

    #[test]
    fn reads_the_inline_generation() {
        let mut unparsed = Vec::new();
        let entries = parse(INLINE, "MainDefinition", &mut unparsed);
        assert!(unparsed.is_empty(), "{unparsed:?}");
        let [entry] = entries.as_slice() else {
            panic!("one entry, got {entries:?}")
        };
        assert_eq!(entry.dictionary, "Jitendex.org [2025-03-31]");
        assert_eq!(entry.tags, vec!["priority form", "★"]);
        let [group] = entry.groups.as_slice() else {
            panic!("one group")
        };
        assert_eq!(
            group
                .parts_of_speech
                .iter()
                .map(|t| t.label.as_str())
                .collect::<Vec<_>>(),
            vec!["noun"]
        );
        assert_eq!(group.senses.len(), 2);
        assert_eq!(group.senses[0].glosses, vec!["the number of people"]);
        assert_eq!(
            group.senses[0].examples[0].translation,
            "The enemy had numbers."
        );
        assert!(
            group.senses[0].examples[0]
                .japanese
                .iter()
                .any(|r| r.target && r.base == "人数")
        );
        assert_eq!(
            group.senses[0].info,
            vec![SenseInfo {
                label: "Note".into(),
                text: "occ. written as X".into()
            }]
        );
        assert_eq!(group.senses[1].tags[0].code.as_deref(), Some("uk"));
        assert_eq!(group.restrictions, vec!["人数"]);
        assert_eq!(
            entry.forms,
            vec![Form {
                text: "人数".into(),
                reading: "にんずう".into(),
                status: "high priority form".into()
            }]
        );
        assert_eq!(
            entry
                .attribution
                .iter()
                .map(|l| l.label.as_str())
                .collect::<Vec<_>>(),
            vec!["JMdict", "Tatoeba"]
        );
    }

    /// The class-based generation: explicit sense-group and sense roles.
    #[test]
    fn reads_the_class_generation() {
        let html = r##"<ol><li data-dictionary="Jitendex.org [2026-08-11]"><i>(★, Jitendex.org [2026-08-11])</i><span class="structured-content"><ul lang="ja" data-sc-content="sense-groups"><li data-sc-content="sense-group"><span data-sc-code="n" data-sc-content="part-of-speech-info" title="noun">noun</span><ol><li data-sc-content="sense"><span data-sc-code="math" data-sc-content="field-info" title="mathematics">math</span><ul data-sc-content="glossary"><li>expansion</li></ul><div data-sc-content="extra-info"><div data-sc-content="xref"><div><span lang="en">See also</span><a href="#"><ruby>楽<rt>たの</rt></ruby>しみ</a></div><div data-sc-content="xref-glossary">pleasure</div></div></div></li></ol></li></ul></span></li></ol>"##;
        let mut unparsed = Vec::new();
        let entries = parse(html, "MainDefinition", &mut unparsed);
        assert!(unparsed.is_empty(), "{unparsed:?}");
        let group = &entries[0].groups[0];
        assert_eq!(group.parts_of_speech[0].code.as_deref(), Some("n"));
        let sense = &group.senses[0];
        assert_eq!(sense.tags[0].label, "math");
        assert_eq!(sense.glosses, vec!["expansion"]);
        assert_eq!(
            sense.references,
            vec![Reference {
                kind: ReferenceKind::SeeAlso,
                word: "楽しみ".into(),
                gloss: Some("pleasure".into())
            }]
        );
    }

    #[test]
    fn attribution_sources_absorb_footnote_links() {
        let html = r#"<li data-dictionary="D"><ul data-sc-content="glossary"><li>x</li></ul><div data-sc-content="attribution"><a href="https://jm/1">JMdict</a> | Tatoeba <a href="https://t/1">[1]</a><a href="https://t/2">[2]</a></div></li>"#;
        let entries = parse(html, "F", &mut Vec::new());
        assert_eq!(
            entries[0].attribution,
            vec![
                Link {
                    label: "JMdict".into(),
                    url: Some("https://jm/1".into())
                },
                Link {
                    label: "Tatoeba".into(),
                    url: Some("https://t/1".into())
                },
            ]
        );
    }

    #[test]
    fn unknown_roles_are_reported() {
        let html = r#"<li data-dictionary="D"><ul data-sc-content="glossary"><li>x</li></ul><div data-sc-content="mystery">?</div></li>"#;
        let mut unparsed = Vec::new();
        parse(html, "F", &mut unparsed);
        assert_eq!(
            unparsed,
            vec![Unparsed {
                field: "F".into(),
                what: "role mystery".into()
            }]
        );
    }
}
