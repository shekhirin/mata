//! Note tags exactly as upstream Anki stores them (rslib `tags/register.rs`,
//! `tags/bulkadd.rs`, `tags/matcher.rs`): normalized names, the case of an already
//! registered tag (or of its nearest registered parent), deduplicated and sorted
//! case-insensitively, and registered in the `tags` table as they first appear.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension};
use unicase::UniCase;
use unicode_normalization::UnicodeNormalization;

use crate::error::MataResult;

const TAG_PARENT_SEPARATOR: &str = "::";

/// Upstream splits tag strings on ASCII space and the ideographic space.
fn is_tag_separator(c: char) -> bool {
    c == ' ' || c == '\u{3000}'
}

pub(crate) fn split_tags(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(is_tag_separator).filter(|t| !t.is_empty())
}

fn normalized_component(component: &str) -> String {
    let cleaned: String = component
        .nfc()
        .filter(|&c| !c.is_ascii_control() && !is_tag_separator(c))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "blank".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Upstream `normalize_tag_name`: NFC, control characters dropped, each `::` component
/// trimmed, empty components named `blank`.
pub(crate) fn normalize_tag_name(name: &str) -> String {
    name.split(TAG_PARENT_SEPARATOR)
        .map(normalized_component)
        .collect::<Vec<_>>()
        .join(TAG_PARENT_SEPARATOR)
}

/// The registered spelling of `name` (the `tags` column collates `unicase`).
fn registered_case(conn: &Connection, name: &str) -> MataResult<Option<String>> {
    Ok(conn
        .query_row("SELECT tag FROM tags WHERE tag = ?1", [name], |r| r.get(0))
        .optional()?)
}

/// The name a new tag takes: the registered spelling if it exists, else its own name
/// with the prefix rewritten to the case of its nearest registered parent. Registers
/// it when new (`collapsed` = 1: upstream stores `!expanded`, and new tags are not
/// expanded).
fn register(conn: &Connection, raw: &str, usn: i64) -> MataResult<String> {
    let name = normalize_tag_name(raw);
    if let Some(existing) = registered_case(conn, &name)? {
        return Ok(existing);
    }
    let mut adjusted = name.clone();
    let mut parent = name.as_str();
    while let Some((prefix, _)) = parent.rsplit_once(TAG_PARENT_SEPARATOR) {
        if let Some(parent_case) = registered_case(conn, prefix)? {
            let depth = parent_case.matches(TAG_PARENT_SEPARATOR).count() + 1;
            let rest: Vec<&str> = name.split(TAG_PARENT_SEPARATOR).skip(depth).collect();
            adjusted = format!(
                "{parent_case}{TAG_PARENT_SEPARATOR}{}",
                rest.join(TAG_PARENT_SEPARATOR)
            );
            break;
        }
        parent = prefix;
    }
    conn.execute(
        "INSERT OR REPLACE INTO tags (tag, usn, collapsed) VALUES (?1, ?2, 1)",
        (&adjusted, usn),
    )?;
    Ok(adjusted)
}

fn sorted_unique(tags: impl IntoIterator<Item = String>) -> Vec<String> {
    let set: BTreeSet<UniCase<String>> = tags.into_iter().map(UniCase::new).collect();
    set.into_iter().map(UniCase::into_inner).collect()
}

/// Upstream `canonify_tags`: what a new or updated note stores.
pub(crate) fn canonify_tags(
    conn: &Connection,
    tags: &[String],
    usn: i64,
) -> MataResult<Vec<String>> {
    let mut out = Vec::new();
    for raw in tags.iter().flat_map(|t| split_tags(t)) {
        out.push(register(conn, raw, usn)?);
    }
    Ok(sorted_unique(out))
}

/// Upstream `canonified_tags_as_vec`: registers every tag up front, whether or not any
/// note ends up changing.
pub(crate) fn register_all(
    conn: &Connection,
    tags: &[String],
    usn: i64,
) -> MataResult<Vec<String>> {
    tags.iter()
        .flat_map(|t| split_tags(t))
        .map(|raw| register(conn, raw, usn))
        .collect()
}

/// Upstream `add_missing_tags`: `None` when the note already has every tag (it is then
/// left untouched, mtime and usn included).
pub(crate) fn add_missing(note_tags: &str, registered: &[String]) -> Option<Vec<String>> {
    let mut have: BTreeSet<UniCase<String>> = split_tags(note_tags)
        .map(|t| UniCase::new(t.to_string()))
        .collect();
    let mut changed = false;
    for tag in registered {
        changed |= have.insert(UniCase::new(tag.clone()));
    }
    changed.then(|| have.into_iter().map(UniCase::into_inner).collect())
}

/// Upstream `TagMatcher::remove`: drops tags equal to (case-insensitively) or nested
/// under any of `remove`, keeping the rest in order; `None` when nothing matched.
pub(crate) fn remove_matching(note_tags: &str, remove: &[String]) -> Option<Vec<String>> {
    let targets: Vec<UniCase<&str>> = remove
        .iter()
        .flat_map(|t| split_tags(t))
        .map(UniCase::new)
        .collect();
    let matches = |tag: &str| {
        targets.iter().any(|t| {
            UniCase::new(tag) == *t
                || tag.get(..t.len()).is_some_and(|p| {
                    UniCase::new(p) == *t && tag[t.len()..].starts_with(TAG_PARENT_SEPARATOR)
                })
        })
    };
    let tags: Vec<&str> = split_tags(note_tags).collect();
    if !tags.iter().any(|t| matches(t)) {
        return None;
    }
    Some(
        tags.into_iter()
            .filter(|t| !matches(t))
            .map(str::to_string)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::open_anki_in_memory;

    fn conn() -> MataResult<Connection> {
        let c = open_anki_in_memory()?;
        crate::schema::init_schema_v18(&c, 0, 0)?;
        Ok(c)
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn canonify_sorts_unicase_dedupes_and_adopts_registered_case() -> MataResult<()> {
        let c = conn()?;
        assert_eq!(
            canonify_tags(&c, &s(&["Vocab", "a::b", "marked"]), -1)?,
            s(&["a::b", "marked", "Vocab"])
        );
        assert_eq!(
            canonify_tags(&c, &s(&["vocab", "A::B", "marked marked"]), -1)?,
            s(&["a::b", "marked", "Vocab"])
        );
        let collapsed: i64 =
            c.query_row("SELECT collapsed FROM tags WHERE tag = 'Vocab'", [], |r| {
                r.get(0)
            })?;
        assert_eq!(collapsed, 1);
        Ok(())
    }

    #[test]
    fn new_child_takes_parent_case_and_names_are_normalized() -> MataResult<()> {
        let c = conn()?;
        canonify_tags(&c, &s(&["Parent"]), -1)?;
        assert_eq!(
            canonify_tags(&c, &s(&["parent::child"]), -1)?,
            s(&["Parent::child"])
        );
        assert_eq!(
            canonify_tags(&c, &s(&["x::::y", "日本\u{3000}語"]), -1)?,
            s(&["x::blank::y", "日本", "語"])
        );
        Ok(())
    }

    #[test]
    fn add_and_remove_match_upstream() -> MataResult<()> {
        let c = conn()?;
        let added = register_all(&c, &s(&["C a"]), -1)?;
        assert_eq!(add_missing(" b A ", &s(&["a"])), None);
        assert_eq!(add_missing(" b ", &added), Some(s(&["a", "b", "C"])));
        let registered: i64 = c.query_row("SELECT count(*) FROM tags", [], |r| r.get(0))?;
        assert_eq!(registered, 2, "registered even before any note changes");
        assert_eq!(
            remove_matching(" b a::x A c ", &s(&["a"])),
            Some(s(&["b", "c"]))
        );
        assert_eq!(remove_matching(" b ", &s(&["a"])), None);
        assert_eq!(remove_matching(" ab ", &s(&["a"])), None);
        Ok(())
    }
}
