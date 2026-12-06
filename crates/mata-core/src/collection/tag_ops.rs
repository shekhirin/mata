//! Collection-wide tag maintenance, as upstream's tag manager (rslib `tags/rename.rs`,
//! `tags/remove.rs`): renaming (and so merging and reparenting), deleting, and clearing
//! unused tags. Tags have no graves: the `tags` table only ever syncs additions.

use std::collections::BTreeSet;

use rusqlite::Connection;
use unicase::UniCase;

use super::{Collection, format_anki_tags};
use crate::error::MataResult;
use crate::platform::Clock;
use crate::tags;

/// A tag with the notes it, or a tag nested under it, is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagUsage {
    pub name: String,
    pub note_count: u64,
}

fn notes_matching(
    conn: &Connection,
    select: impl Fn(&str) -> bool,
) -> MataResult<Vec<(i64, String)>> {
    let mut stmt = conn.prepare("SELECT id, tags FROM notes ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, raw) = row?;
        if tags::split_tags(&raw).any(&select) {
            out.push((id, raw));
        }
    }
    Ok(out)
}

impl Collection {
    /// Renames `old` and every tag nested under it to `new`, on every note; returns how
    /// many notes changed. Renaming onto an existing tag merges them. As upstream, notes
    /// keep their tag order (a merge can leave a tag twice) and the old names leave the
    /// `tags` table only when some note used them.
    pub fn rename_tag(&mut self, old: &str, new: &str, clock: &dyn Clock) -> MataResult<usize> {
        let new = tags::replacement_name(new)?;
        let old = tags::match_name(old)?;
        let tx = self.anki_conn.unchecked_transaction()?;
        let new = tags::adjusted_case_for_parents(&tx, &new)?;
        let matched = notes_matching(&tx, |t| tags::is_under(t, &old))?;
        if matched.is_empty() {
            return Ok(0);
        }
        for tag in tags::registered_matching(&tx, |t| tags::is_under(t, &old))? {
            tags::unregister(&tx, &tag)?;
        }
        let mod_secs = clock.now_epoch_secs();
        let mut seen = BTreeSet::new();
        for (id, raw) in &matched {
            let Some(renamed) = tags::replace_prefix(raw, &old, &new) else {
                continue;
            };
            tx.execute(
                "UPDATE notes SET tags = ?1, mod = ?2, usn = -1 WHERE id = ?3",
                (&format_anki_tags(&renamed), mod_secs, id),
            )?;
            seen.extend(
                tags::split_tags(raw)
                    .filter(|t| tags::is_under(t, &old))
                    .map(|t| UniCase::new(format!("{new}{}", &t[old.len()..]))),
            );
        }
        for tag in seen {
            tags::register_renamed(&tx, &tag, -1)?;
        }
        tx.execute(
            "UPDATE col SET mod = ?1 WHERE id = 1",
            [clock.now_epoch_ms()],
        )?;
        tx.commit()?;
        Ok(matched.len())
    }

    /// Deletes the tags and every tag nested under them from all notes and from the
    /// `tags` table; returns how many notes changed (upstream `remove_tags`).
    pub fn delete_tags(&mut self, names: &[String], clock: &dyn Clock) -> MataResult<usize> {
        let targets = names
            .iter()
            .flat_map(|n| tags::split_tags(n))
            .map(tags::match_name)
            .collect::<MataResult<Vec<_>>>()?;
        if targets.is_empty() {
            return Err(crate::error::MataError::InvalidInput(
                "tag name must not be empty".to_string(),
            ));
        }
        let under = |t: &str| targets.iter().any(|target| tags::is_under(t, target));
        let tx = self.anki_conn.unchecked_transaction()?;
        let registered = tags::registered_matching(&tx, under)?;
        for tag in &registered {
            tags::unregister(&tx, tag)?;
        }
        let matched = notes_matching(&tx, under)?;
        let mod_secs = clock.now_epoch_secs();
        for (id, raw) in &matched {
            let Some(remaining) = tags::remove_matching(raw, &targets) else {
                continue;
            };
            tx.execute(
                "UPDATE notes SET tags = ?1, mod = ?2, usn = -1 WHERE id = ?3",
                (&format_anki_tags(&remaining), mod_secs, id),
            )?;
        }
        if !registered.is_empty() || !matched.is_empty() {
            tx.execute(
                "UPDATE col SET mod = ?1 WHERE id = 1",
                [clock.now_epoch_ms()],
            )?;
        }
        tx.commit()?;
        Ok(matched.len())
    }

    /// Unregisters every tag no note uses, directly or through a tag nested under it;
    /// returns how many (upstream `clear_unused_tags`).
    pub fn clear_unused_tags(&mut self, clock: &dyn Clock) -> MataResult<usize> {
        let tx = self.anki_conn.unchecked_transaction()?;
        let note_tags = all_note_tags(&tx)?;
        let used = tags::used_with_parents(note_tags.iter().map(String::as_str));
        let unused =
            tags::registered_matching(&tx, |t| !used.contains(&UniCase::new(t.to_string())))?;
        for tag in &unused {
            tags::unregister(&tx, tag)?;
        }
        if !unused.is_empty() {
            tx.execute(
                "UPDATE col SET mod = ?1 WHERE id = 1",
                [clock.now_epoch_ms()],
            )?;
        }
        tx.commit()?;
        Ok(unused.len())
    }

    /// Every tag in `list_tags` and every parent they imply, sorted ignoring case as
    /// Anki's sidebar shows them, with how many notes `tag:NAME` finds (the tag or one
    /// nested under it).
    pub fn tag_usage(&self) -> MataResult<Vec<TagUsage>> {
        let note_tags = all_note_tags(&self.anki_conn)?;
        let parsed: Vec<Vec<&str>> = note_tags
            .iter()
            .map(|raw| tags::split_tags(raw).collect())
            .collect();
        let listed = self.list_tags()?;
        let names = tags::used_with_parents(listed.iter().map(String::as_str));
        Ok(names
            .into_iter()
            .map(UniCase::into_inner)
            .map(|name| {
                let note_count = parsed
                    .iter()
                    .filter(|note| note.iter().any(|t| tags::is_under(t, &name)))
                    .count() as u64;
                TagUsage { name, note_count }
            })
            .collect())
    }
}

fn all_note_tags(conn: &Connection) -> MataResult<Vec<String>> {
    let mut stmt = conn.prepare("SELECT tags FROM notes")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{DeterministicClock, DeterministicRng};
    use crate::{MataError, NewNote, TemplateSpec};

    struct Fixture {
        col: Collection,
        clock: DeterministicClock,
        rng: DeterministicRng,
        notetype: i64,
    }

    impl Fixture {
        fn new() -> MataResult<Self> {
            let clock = DeterministicClock::new(1_700_000_000_000);
            let mut col = Collection::open_in_memory(&clock)?;
            let notetype = col
                .create_notetype(
                    "Basic",
                    &["Front".to_string(), "Back".to_string()],
                    &[TemplateSpec {
                        name: "Card 1".to_string(),
                        qfmt: "{{Front}}".to_string(),
                        afmt: "{{Back}}".to_string(),
                    }],
                    &clock,
                )?
                .id;
            Ok(Self {
                col,
                clock,
                rng: DeterministicRng::from_seed(7),
                notetype,
            })
        }

        fn add(&mut self, tags: &str) -> MataResult<i64> {
            self.clock.advance_ms(1_000);
            let tags: Vec<String> = tags.split(' ').map(str::to_string).collect();
            let (note, _) = self.col.add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: self.notetype,
                    fields: &[tags.join(" "), "b".to_string()],
                    tags: &tags,
                    allow_duplicate: true,
                },
                &self.clock,
                &mut self.rng,
            )?;
            Ok(note.id)
        }

        /// Marks everything synced, as the upstream probe does before each scenario.
        fn settle(&self, sql: &str) -> MataResult<()> {
            self.col.anki_connection().execute_batch(&format!(
                "UPDATE notes SET usn = 0, mod = 1; UPDATE tags SET usn = 0; UPDATE col SET mod = 5; {sql}"
            ))?;
            Ok(())
        }

        fn notes(&self) -> MataResult<Vec<(String, i64)>> {
            let mut stmt = self
                .col
                .anki_connection()
                .prepare("SELECT tags, usn FROM notes ORDER BY id")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        }

        fn registered(&self) -> MataResult<Vec<(String, i64)>> {
            let mut stmt = self
                .col
                .anki_connection()
                .prepare("SELECT tag, usn FROM tags ORDER BY tag")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        }

        fn col_modified(&self) -> MataResult<bool> {
            let m: i64 = self
                .col
                .anki_connection()
                .query_row("SELECT mod FROM col", [], |r| r.get(0))?;
            self.col
                .anki_connection()
                .execute("UPDATE col SET mod = 5", [])?;
            Ok(m != 5)
        }

        fn rename(&mut self, old: &str, new: &str) -> MataResult<usize> {
            self.clock.advance_ms(1_000);
            self.col.rename_tag(old, new, &self.clock)
        }
    }

    fn rows(v: &[(&str, i64)]) -> Vec<(String, i64)> {
        v.iter().map(|(s, n)| (s.to_string(), *n)).collect()
    }

    // Expected values come from Anki 26.9.4 (`col.tags.rename`) on the same steps.
    #[test]
    fn rename_merges_reparents_and_registers_like_upstream() -> MataResult<()> {
        let mut f = Fixture::new()?;
        f.add("Parent::Child parent::other zeta Alpha")?;
        f.add("alpha beta")?;
        f.add("gamma")?;
        f.settle("INSERT INTO tags VALUES ('unused::x', 0, 0, '')")?;
        assert_eq!(
            f.notes()?,
            rows(&[
                (" Alpha Parent::Child parent::other zeta ", 0),
                (" Alpha beta ", 0),
                (" gamma ", 0)
            ])
        );

        assert_eq!(f.rename("parent", "Beta")?, 1);
        assert_eq!(
            f.notes()?[0],
            (" Alpha Beta::Child Beta::other zeta ".to_string(), -1)
        );
        assert_eq!(f.notes()?[1].1, 0, "untouched notes keep their usn");
        assert_eq!(
            f.registered()?,
            rows(&[
                ("Alpha", 0),
                ("beta", 0),
                ("beta::Child", -1),
                ("beta::other", -1),
                ("gamma", 0),
                ("unused::x", 0),
                ("zeta", 0)
            ])
        );

        assert_eq!(f.rename("alpha", "BETA")?, 2);
        assert_eq!(
            f.notes()?,
            rows(&[
                (" BETA Beta::Child Beta::other zeta ", -1),
                (" BETA beta ", -1),
                (" gamma ", 0)
            ])
        );
        assert_eq!(
            f.registered()?,
            rows(&[
                ("beta", 0),
                ("beta::Child", -1),
                ("beta::other", -1),
                ("gamma", 0),
                ("unused::x", 0),
                ("zeta", 0)
            ])
        );

        assert_eq!(f.rename("BETA::child", "x")?, 1);
        assert_eq!(f.notes()?[0].0, " BETA x Beta::other zeta ");
        assert!(f.col_modified()?);
        assert_eq!(f.rename("nomatch", "y")?, 0);
        assert!(
            !f.col_modified()?,
            "a rename that matches nothing changes nothing"
        );
        for bad in ["a b", "a\u{3000}b", ""] {
            assert!(matches!(
                f.rename("beta", bad),
                Err(MataError::InvalidInput(_))
            ));
        }
        assert!(matches!(
            f.rename(" ", "z"),
            Err(MataError::InvalidInput(_))
        ));

        assert_eq!(f.rename(" beta ", "q::::r")?, 2);
        assert_eq!(
            f.notes()?,
            rows(&[
                (" q::blank::r x q::blank::r::other zeta ", -1),
                (" q::blank::r q::blank::r ", -1),
                (" gamma ", 0)
            ])
        );
        assert_eq!(
            f.registered()?,
            rows(&[
                ("gamma", 0),
                ("q::blank::r", -1),
                ("q::blank::r::other", -1),
                ("unused::x", 0),
                ("x", -1),
                ("zeta", 0)
            ])
        );
        Ok(())
    }

    #[test]
    fn rename_adopts_registered_parent_case_before_unregistering() -> MataResult<()> {
        let mut f = Fixture::new()?;
        f.add("X Keep Two::a")?;
        f.add("Two::b")?;
        assert_eq!(f.rename("X", "x::y")?, 1);
        assert_eq!(f.rename("keep", "KEEP::z")?, 1);
        assert_eq!(f.rename("two::a", "Two::b")?, 1);
        assert_eq!(f.notes()?[0].0, " Keep::z Two::b X::y ");
        assert_eq!(
            f.registered()?,
            rows(&[("Keep::z", -1), ("Two::b", -1), ("X::y", -1)])
        );
        Ok(())
    }

    #[test]
    fn delete_and_clear_unused_match_upstream() -> MataResult<()> {
        let mut f = Fixture::new()?;
        f.add("p::c q zeta")?;
        f.add("gamma U::y")?;
        f.settle(
            "INSERT INTO tags VALUES ('p', 0, 0, ''), ('Orphan', 0, 0, ''), ('Orphan::kid', 0, 0, ''), ('qq', 0, 0, '')",
        )?;
        let clock = f.clock.clone();
        assert_eq!(f.col.delete_tags(&["orphan".to_string()], &clock)?, 0);
        assert!(
            f.col_modified()?,
            "unregistering alone still changes the collection"
        );
        assert_eq!(f.col.delete_tags(&["zeta u".to_string()], &clock)?, 2);
        assert_eq!(f.col.delete_tags(&["GAMMA".to_string()], &clock)?, 1);
        assert_eq!(f.notes()?, rows(&[(" p::c q ", -1), ("", -1)]));
        assert!(matches!(
            f.col.delete_tags(&[" ".to_string()], &clock),
            Err(MataError::InvalidInput(_))
        ));
        f.col_modified()?;
        assert_eq!(
            f.col.clear_unused_tags(&clock)?,
            1,
            "only qq: p is the parent of p::c"
        );
        assert_eq!(f.registered()?, rows(&[("p", 0), ("p::c", 0), ("q", 0)]));
        assert!(f.col_modified()?);
        assert_eq!(f.col.clear_unused_tags(&clock)?, 0);
        assert!(!f.col_modified()?);
        assert_eq!(
            f.col.tag_usage()?,
            vec![
                TagUsage {
                    name: "p".to_string(),
                    note_count: 1
                },
                TagUsage {
                    name: "p::c".to_string(),
                    note_count: 1
                },
                TagUsage {
                    name: "q".to_string(),
                    note_count: 1
                },
            ]
        );
        Ok(())
    }

    /// Upstream keeps the first of tags equal but for case, and matches names as given
    /// (`output/p4/probe_tags7.py`, `probe_tags8.py`).
    #[test]
    fn case_twins_keep_the_first_and_matches_do_not_normalize() -> MataResult<()> {
        let mut f = Fixture::new()?;
        let id = f.add("a::b Vocab x::::y")?;
        assert_eq!(f.col.rename_tag("A::b", "VOCAB", &f.clock)?, 1);
        f.col.add_tags(&[id], &["leech".to_string()], &f.clock)?;
        assert_eq!(f.notes()?[0].0, " leech VOCAB x::blank::y ");
        assert_eq!(f.col.delete_tags(&["x::::y".to_string()], &f.clock)?, 0);
        assert_eq!(f.col.rename_tag("x::::y", "z", &f.clock)?, 0);
        assert_eq!(
            f.col.delete_tags(&["X::blank::y".to_string()], &f.clock)?,
            1
        );
        Ok(())
    }
}
