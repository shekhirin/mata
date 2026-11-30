//! A derived full-text index over note fields, for typing-speed search and duplicate
//! detection that treats differently written forms of the same text as equal.
//!
//! Field text is indexed folded, never stored folded: `collection.anki2` keeps every
//! field exactly as typed. (Mata does not NFC-normalize note text on write, unlike
//! upstream with its default `normalize_note_text`, which merges distinct CJK
//! compatibility ideographs into their unified forms and so loses what was typed.
//! The differential corpus only feeds NFC-stable text, so this does not surface there.)
//!
//! [`fold_for_search`] is HTML stripped as for `sfld`, then NFKC, case folding and
//! katakana → hiragana. The index is an FTS5 table with the trigram tokenizer, so any
//! substring of three or more characters is an index lookup, which CJK text (no word
//! boundaries) needs. It is derived data: every device builds it from its own notes,
//! it is never synced, and [`adopt`] rebuilds whatever is stale.
//!
//! The folded index is a separate API rather than an accelerator for
//! [`crate::search::find_notes`]: upstream's plain-text terms match raw field HTML with
//! only ASCII case folding, so folded, HTML-stripped matches are neither a subset nor a
//! superset of upstream's. A second index, `note_search_raw`, holds the text those terms
//! do see ([`raw_text`]), so it can narrow them to candidates (see [`notes_containing`]).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OptionalExtension};
use unicode_normalization::UnicodeNormalization;

use crate::collection::ANKI_FIELD_SEPARATOR;
use crate::error::{MataError, MataResult};
use crate::format::Component;
use crate::html_text::strip_html_preserving_media_filenames;
use crate::search::SEARCH_TOKENS_MAX;

pub const COMPONENT: Component = Component {
    name: "search",
    migrations: &[MIGRATION_1, MIGRATION_2],
    triggers: INDEX_TRIGGERS,
    // Derived from notes on every device; never synced.
    synced: &[],
    adopt,
};

// 1: the note text index.
//
// Changing `fold_for_search` must ship a migration that empties `note_search`, so that
// `adopt` refolds every note.
const MIGRATION_1: &str = r#"
    -- One row per note, rowid = notes.id. `text` holds the folded fields joined by 0x1f,
    -- in field order. `source_hash` identifies the notes.flds it was folded from, so
    -- adopt finds rows written by Anki or replaced by a full download whatever their
    -- mod. `case_sensitive 1`: the text is already folded, so a trigram match is
    -- exactly a substring match of what is stored.
    CREATE VIRTUAL TABLE mata.note_search USING fts5(
        text,
        source_hash UNINDEXED,
        tokenize = 'trigram case_sensitive 1'
    );
    "#;

// 2: the raw text index, which narrows `crate::search` text terms to candidate notes.
//
// Changing `raw_text` must ship a migration that empties `note_search_raw`.
const MIGRATION_2: &str = r#"
    -- One row per note, rowid = notes.id, indexing `mata_search_raw(flds, sfld)`.
    -- Contentless: only MATCH reads the text, and `source_hash` (of that text, so equal
    -- hashes mean equal index entries) is all adopt needs back. `case_sensitive 1`: the
    -- text is already ASCII-lowercased, so a trigram match is exactly a substring match.
    CREATE VIRTUAL TABLE mata.note_search_raw USING fts5(
        raw,
        source_hash UNINDEXED,
        content = '',
        contentless_delete = 1,
        contentless_unindexed = 1,
        tokenize = 'trigram case_sensitive 1'
    );
    "#;

/// SQL name of [`fold_note_fields`].
const FOLD_FUNCTION: &str = "mata_search_fold";
/// SQL name of [`raw_text`].
const RAW_FUNCTION: &str = "mata_search_raw";
/// SQL name of [`source_hash`].
const SOURCE_HASH_FUNCTION: &str = "mata_search_source_hash";

/// Keeps the indexes in step with every write to `main.notes` on this connection.
/// `INSERT OR REPLACE` (sync, import) deletes the old row without firing DELETE
/// triggers, so the INSERT trigger drops any previous entry first. `sfld` is read as
/// text because search compares it so, and Schema v18 declares it `integer`.
/// `mata_search_adopted` holds the [`ChangeStamp`] [`adopt`] last brought the index to.
const INDEX_TRIGGERS: &str = r#"
CREATE TEMP TABLE IF NOT EXISTS mata_search_adopted (
    main_data_version INTEGER NOT NULL,
    main_schema_version INTEGER NOT NULL,
    mata_data_version INTEGER NOT NULL,
    mata_schema_version INTEGER NOT NULL
) STRICT;

CREATE TEMP TRIGGER IF NOT EXISTS mata_search_note_inserted
AFTER INSERT ON main.notes
BEGIN
    DELETE FROM note_search WHERE rowid = NEW.id;
    INSERT INTO note_search (rowid, text, source_hash)
    VALUES (NEW.id, mata_search_fold(NEW.flds), mata_search_source_hash(NEW.flds));
    DELETE FROM note_search_raw WHERE rowid = NEW.id;
    INSERT INTO note_search_raw (rowid, raw, source_hash)
    SELECT NEW.id, raw, mata_search_source_hash(raw)
    FROM (SELECT mata_search_raw(NEW.flds, CAST(NEW.sfld AS TEXT)) AS raw);
END;

CREATE TEMP TRIGGER IF NOT EXISTS mata_search_note_raw_updated
AFTER UPDATE OF id, flds, sfld ON main.notes
WHEN OLD.id IS NOT NEW.id
    OR OLD.flds IS NOT NEW.flds
    OR CAST(OLD.sfld AS TEXT) IS NOT CAST(NEW.sfld AS TEXT)
BEGIN
    DELETE FROM note_search_raw WHERE rowid = OLD.id;
    INSERT INTO note_search_raw (rowid, raw, source_hash)
    SELECT NEW.id, raw, mata_search_source_hash(raw)
    FROM (SELECT mata_search_raw(NEW.flds, CAST(NEW.sfld AS TEXT)) AS raw);
END;

CREATE TEMP TRIGGER IF NOT EXISTS mata_search_note_updated
AFTER UPDATE OF id, flds ON main.notes
WHEN OLD.id IS NOT NEW.id OR OLD.flds IS NOT NEW.flds
BEGIN
    DELETE FROM note_search WHERE rowid = OLD.id;
    INSERT INTO note_search (rowid, text, source_hash)
    VALUES (NEW.id, mata_search_fold(NEW.flds), mata_search_source_hash(NEW.flds));
END;

CREATE TEMP TRIGGER IF NOT EXISTS mata_search_note_deleted
AFTER DELETE ON main.notes
BEGIN
    DELETE FROM note_search WHERE rowid = OLD.id;
    DELETE FROM note_search_raw WHERE rowid = OLD.id;
END;
"#;

/// The FTS5 trigram tokenizer indexes runs of this many characters; a shorter term has
/// no trigram to look up and is matched by scanning the folded text instead.
pub(crate) const TRIGRAM_CHARS: usize = 3;

/// Start of the katakana letters (ァ) that have a hiragana counterpart; Unicode lays out
/// both blocks in the same order, `KATAKANA_TO_HIRAGANA_OFFSET` apart.
const KATAKANA_FOLDED_FIRST: char = '\u{30A1}';
/// Last of them (ヶ). ヷ–ヺ have no precomposed hiragana and are kept.
const KATAKANA_FOLDED_LAST: char = '\u{30F6}';
/// The iteration marks ヽヾ, whose hiragana forms are ゝゞ.
const KATAKANA_ITERATION_FIRST: char = '\u{30FD}';
const KATAKANA_ITERATION_LAST: char = '\u{30FE}';
const KATAKANA_TO_HIRAGANA_OFFSET: u32 = 0x60;

/// Registers the SQL functions the index triggers call. They are per connection, so
/// this runs before the triggers are installed.
pub(crate) fn register_functions(conn: &Connection) -> MataResult<()> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    conn.create_scalar_function(FOLD_FUNCTION, 1, flags, |ctx| {
        let flds: String = ctx.get(0)?;
        Ok(fold_note_fields(&flds))
    })?;
    conn.create_scalar_function(RAW_FUNCTION, 2, flags, |ctx| {
        let flds: String = ctx.get(0)?;
        let sfld: String = ctx.get(1)?;
        Ok(raw_text(&flds, &sfld))
    })?;
    conn.create_scalar_function(SOURCE_HASH_FUNCTION, 1, flags, |ctx| {
        let flds: String = ctx.get(0)?;
        Ok(source_hash(&flds))
    })?;
    Ok(())
}

/// Folds text so that forms a reader considers the same compare equal: NFKC (full-width
/// and half-width forms, compatibility ideographs, ligatures), case folding, and
/// katakana as hiragana.
pub fn fold_for_search(text: &str) -> String {
    // Case mapping can leave text that is not NFKC (e.g. İ → i + U+0307), so normalize
    // around it, as Unicode's NFKC_Casefold does. Uppercasing before lowercasing
    // approximates full case folding without a folding table: ß becomes ss and final ς
    // becomes σ, as folding does.
    let cased: String = text
        .nfkc()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect();
    cased.nfkc().map(fold_kana).collect()
}

fn fold_kana(ch: char) -> char {
    let shifted = |ch: char| {
        let folded = char::from_u32(ch as u32 - KATAKANA_TO_HIRAGANA_OFFSET);
        folded.unwrap_or_else(|| panic!("hiragana counterpart of {ch:?} is a valid char"))
    };
    match ch {
        KATAKANA_FOLDED_FIRST..=KATAKANA_FOLDED_LAST => shifted(ch),
        KATAKANA_ITERATION_FIRST..=KATAKANA_ITERATION_LAST => shifted(ch),
        _ => ch,
    }
}

/// The indexed form of a note's `flds`: each field HTML-stripped and folded, joined by
/// the field separator so a match never spans two fields' text unnoticed.
pub fn fold_note_fields(flds: &str) -> String {
    let folded: Vec<String> = flds
        .split(ANKI_FIELD_SEPARATOR)
        .map(|field| fold_for_search(&strip_html_preserving_media_filenames(field)))
        .collect();
    let joined = folded.join(&ANKI_FIELD_SEPARATOR.to_string());
    assert_eq!(
        joined.split(ANKI_FIELD_SEPARATOR).count(),
        flds.split(ANKI_FIELD_SEPARATOR).count(),
        "folding never introduces a field separator"
    );
    joined
}

/// The indexed form of a note for `crate::search`'s text terms, which compare `sfld`
/// and `flds` as stored, folding ASCII case only (SQLite's `LIKE`): both,
/// ASCII-lowercased, joined by the field separator. Lowercasing maps each character on
/// its own, so a lowercased substring of either column is a substring of this.
pub fn raw_text(flds: &str, sfld: &str) -> String {
    let mut raw = String::with_capacity(flds.len() + ANKI_FIELD_SEPARATOR.len_utf8() + sfld.len());
    raw.push_str(flds);
    raw.push(ANKI_FIELD_SEPARATOR);
    raw.push_str(sfld);
    raw.make_ascii_lowercase();
    raw
}

/// First eight bytes of the BLAKE3 hash of `flds`: only compared for equality with
/// the hash of the same note's current `flds`, so a collision costs one stale row
/// until that note is next written, never a wrong row for another note.
fn source_hash(flds: &str) -> i64 {
    let digest = blake3::hash(flds.as_bytes());
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest.as_bytes()[..8]);
    i64::from_le_bytes(head)
}

/// Drops entries of deleted notes and refolds every note whose entry is missing or was
/// folded from other text. Incremental: a collection already indexed costs one hash
/// per note (two with the raw index). Afterwards both indexes match `main.notes` as of
/// the connection's current `data_version`, which [`raw_index_is_current`] relies on.
fn adopt(conn: &Connection) -> MataResult<()> {
    conn.execute_batch(
        "DELETE FROM mata.note_search
         WHERE rowid NOT IN (SELECT id FROM main.notes);
         DELETE FROM mata.note_search
         WHERE rowid IN (
             SELECT n.id FROM main.notes AS n
             JOIN mata.note_search AS s ON s.rowid = n.id
             WHERE s.source_hash IS NOT mata_search_source_hash(n.flds)
         );
         INSERT INTO mata.note_search (rowid, text, source_hash)
         SELECT n.id, mata_search_fold(n.flds), mata_search_source_hash(n.flds)
         FROM main.notes AS n
         WHERE NOT EXISTS (SELECT 1 FROM mata.note_search AS s WHERE s.rowid = n.id);

         DELETE FROM mata.note_search_raw
         WHERE rowid NOT IN (SELECT id FROM main.notes);
         DELETE FROM mata.note_search_raw
         WHERE rowid IN (
             SELECT n.id FROM main.notes AS n
             JOIN mata.note_search_raw AS s ON s.rowid = n.id
             WHERE s.source_hash IS NOT
                 mata_search_source_hash(mata_search_raw(n.flds, CAST(n.sfld AS TEXT)))
         );
         INSERT INTO mata.note_search_raw (rowid, raw, source_hash)
         SELECT id, raw, mata_search_source_hash(raw)
         FROM (
             SELECT n.id AS id, mata_search_raw(n.flds, CAST(n.sfld AS TEXT)) AS raw
             FROM main.notes AS n
             WHERE NOT EXISTS (SELECT 1 FROM mata.note_search_raw AS s WHERE s.rowid = n.id)
         );",
    )?;
    let stamp = ChangeStamp::read(conn)?;
    conn.execute("DELETE FROM temp.mata_search_adopted", [])?;
    conn.execute(
        "INSERT INTO temp.mata_search_adopted
             (main_data_version, main_schema_version, mata_data_version, mata_schema_version)
         VALUES (?1, ?2, ?3, ?4)",
        stamp.0,
    )?;
    Ok(())
}

/// Changes whenever either database file may have been written behind the triggers'
/// back. `data_version` moves when another connection (Anki on the same file, another
/// process) commits; the schema cookie when this connection replaces a database
/// wholesale, which the backup API does by bumping it and `data_version` does not see
/// (a full download into `main`, a snapshot restore into `mata`). Writes through this
/// connection's SQL move neither data version and are what the triggers index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChangeStamp((i64, i64, i64, i64));

impl ChangeStamp {
    fn read(conn: &Connection) -> MataResult<Self> {
        let pragma = |name: &str| -> MataResult<i64> {
            Ok(conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))?)
        };
        Ok(Self((
            pragma("main.data_version")?,
            pragma("main.schema_version")?,
            pragma("mata.data_version")?,
            pragma("mata.schema_version")?,
        )))
    }
}

/// Whether `note_search_raw` holds every note of `collection.anki2` as stored: [`adopt`]
/// ran on this connection and neither file has changed outside the triggers since (see
/// [`ChangeStamp`]). A schema change on this connection also reads as not current,
/// which costs speed until the next adopt, never a result.
pub(crate) fn raw_index_is_current(conn: &Connection) -> MataResult<bool> {
    let adopted = conn
        .query_row(
            "SELECT main_data_version, main_schema_version, mata_data_version, mata_schema_version
             FROM temp.mata_search_adopted",
            [],
            |r| Ok(ChangeStamp((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))),
        )
        .optional()?;
    Ok(adopted == Some(ChangeStamp::read(conn)?))
}

/// Ids of the notes whose [`raw_text`] contains every one of `runs`, ascending. Each run
/// must already be ASCII-lowercased and at least [`TRIGRAM_CHARS`] long, so that the
/// trigram lookup is exactly a substring test.
pub(crate) fn notes_containing(conn: &Connection, runs: &[String]) -> MataResult<BTreeSet<i64>> {
    assert!(!runs.is_empty());
    assert!(runs.iter().all(|run| run.chars().count() >= TRIGRAM_CHARS));
    assert!(runs.iter().all(|run| !run.contains('\0')));
    assert!(
        runs.iter()
            .all(|run| !run.bytes().any(|b| b.is_ascii_uppercase()))
    );
    // Each run is one quoted phrase; FTS5 escapes a quote inside one by doubling it.
    let phrases: Vec<String> = runs
        .iter()
        .map(|run| format!("\"{}\"", run.replace('"', "\"\"")))
        .collect();
    let mut stmt =
        conn.prepare("SELECT rowid FROM mata.note_search_raw WHERE note_search_raw MATCH ?1")?;
    let rows = stmt.query_map([phrases.join(" AND ")], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Note ids whose folded fields contain every whitespace-separated term of `query`
/// (folded the same way), best match first: by FTS5 bm25 rank when some term is long
/// enough for the index, then newest note first.
pub fn search_text(conn: &Connection, query: &str, limit: usize) -> MataResult<Vec<i64>> {
    let folded = fold_for_search(query);
    let terms: Vec<&str> = folded.split_whitespace().collect();
    if terms.is_empty() {
        return Err(MataError::InvalidInput(
            "text search needs at least one term".to_string(),
        ));
    }
    if terms.len() > SEARCH_TOKENS_MAX {
        return Err(MataError::BoundExceeded {
            name: "SEARCH_TOKENS_MAX",
            limit: SEARCH_TOKENS_MAX,
        });
    }
    if terms.iter().any(|term| term.contains(ANKI_FIELD_SEPARATOR)) {
        return Err(MataError::InvalidInput(
            "search term cannot contain ASCII unit separator (0x1f)".to_string(),
        ));
    }
    let limit = i64::try_from(limit)
        .map_err(|_| MataError::InvalidInput(format!("search limit {limit} exceeds i64")))?;
    let (indexed, scanned): (Vec<&str>, Vec<&str>) = terms
        .into_iter()
        .partition(|term| term.chars().count() >= TRIGRAM_CHARS);

    let mut conditions = Vec::new();
    let mut params: Vec<rusqlite::types::Value> = Vec::new();
    if !indexed.is_empty() {
        // Each term is one quoted phrase; FTS5 escapes a quote inside one by doubling it.
        let phrases: Vec<String> = indexed
            .iter()
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect();
        params.push(phrases.join(" AND ").into());
        conditions.push(format!("note_search MATCH ?{}", params.len()));
    }
    for term in &scanned {
        params.push(term.to_string().into());
        conditions.push(format!("instr(text, ?{}) > 0", params.len()));
    }
    params.push(limit.into());
    let order = if indexed.is_empty() {
        "rowid DESC"
    } else {
        "rank, rowid DESC"
    };
    let sql = format!(
        "SELECT rowid FROM mata.note_search WHERE {} ORDER BY {order} LIMIT ?{}",
        conditions.join(" AND "),
        params.len()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Groups of notes of `notetype_id` whose folded fields at `field_ords` are equal
/// (surrounding whitespace ignored), each group ascending, groups ordered by their
/// first note. Notes whose chosen fields are all empty are not duplicates of anything.
pub fn find_duplicates(
    conn: &Connection,
    notetype_id: i64,
    field_count: usize,
    field_ords: &[usize],
) -> MataResult<Vec<Vec<i64>>> {
    assert!(!field_ords.is_empty());
    assert!(field_ords.iter().all(|ord| *ord < field_count));
    let mut stmt = conn.prepare(
        "SELECT n.id, s.text FROM main.notes AS n
         LEFT JOIN mata.note_search AS s ON s.rowid = n.id
         WHERE n.mid = ?1 ORDER BY n.id",
    )?;
    let rows = stmt.query_map([notetype_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    let mut groups: BTreeMap<Vec<String>, Vec<i64>> = BTreeMap::new();
    for row in rows {
        let (note_id, text) = row?;
        // Another process may write the file while it is open; that is outside input,
        // so a gap is reported rather than asserted.
        let text = text.ok_or_else(|| {
            MataError::SchemaViolation(format!("note {note_id} is missing from the search index"))
        })?;
        let fields: Vec<&str> = text.split(ANKI_FIELD_SEPARATOR).collect();
        if fields.len() != field_count {
            return Err(MataError::SchemaViolation(format!(
                "search index has {} fields for note {note_id}; its notetype has {field_count}",
                fields.len()
            )));
        }
        let key: Vec<String> = field_ords
            .iter()
            .map(|ord| fields[*ord].trim().to_string())
            .collect();
        if key.iter().all(String::is_empty) {
            continue;
        }
        groups.entry(key).or_default().push(note_id);
    }
    let mut duplicates: Vec<Vec<i64>> = groups.into_values().filter(|ids| ids.len() > 1).collect();
    duplicates.sort();
    Ok(duplicates)
}

/// Field positions of `field_ids` within a notetype whose fields have `notetype_field_ids`.
pub(crate) fn field_ords(
    notetype_id: i64,
    notetype_field_ids: &[Option<i64>],
    field_ids: &[i64],
) -> MataResult<Vec<usize>> {
    if field_ids.is_empty() {
        return Err(MataError::InvalidInput(
            "duplicate search needs at least one field".to_string(),
        ));
    }
    let unique: BTreeSet<i64> = field_ids.iter().copied().collect();
    if unique.len() != field_ids.len() {
        return Err(MataError::InvalidInput(format!(
            "field ids repeat: {field_ids:?}"
        )));
    }
    field_ids
        .iter()
        .map(|id| {
            notetype_field_ids
                .iter()
                .position(|candidate| *candidate == Some(*id))
                .ok_or_else(|| {
                    MataError::InvalidInput(format!(
                        "field {id} is not a field of notetype {notetype_id}"
                    ))
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{Collection, NewNote, TemplateSpec};
    use crate::platform::{DeterministicClock, DeterministicRng, Rng};

    struct Fixture {
        clock: DeterministicClock,
        rng: DeterministicRng,
        col: Collection,
        deck: i64,
        notetype: i64,
    }

    fn fixture() -> MataResult<Fixture> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let deck = col.create_deck("D", &clock)?.id;
        let notetype = col
            .create_notetype(
                "Two",
                &["Front".to_string(), "Back".to_string()],
                &[TemplateSpec {
                    name: "Card 1".to_string(),
                    qfmt: "{{Front}}".to_string(),
                    afmt: "{{Back}}".to_string(),
                }],
                &clock,
            )?
            .id;
        Ok(Fixture {
            clock,
            rng: DeterministicRng::from_seed(7),
            col,
            deck,
            notetype,
        })
    }

    impl Fixture {
        fn add(&mut self, front: &str, back: &str) -> MataResult<i64> {
            let fields = [front.to_string(), back.to_string()];
            let (note, _) = self.col.add_note(
                &NewNote {
                    deck_id: self.deck,
                    notetype_id: self.notetype,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                &self.clock,
                &mut self.rng,
            )?;
            Ok(note.id)
        }

        fn found(&self, query: &str) -> MataResult<BTreeSet<i64>> {
            Ok(self
                .col
                .search_text(query, usize::MAX >> 1)?
                .into_iter()
                .collect())
        }

        fn index(&self) -> MataResult<Vec<(i64, String, i64)>> {
            let conn = self.col.anki_connection();
            let mut stmt = conn
                .prepare("SELECT rowid, text, source_hash FROM mata.note_search ORDER BY rowid")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        }

        fn field_ids(&self) -> MataResult<Vec<i64>> {
            let notetype = self.col.get_notetype(self.notetype)?;
            let field_ids = notetype.map(|n| n.field_ids).unwrap_or_default();
            field_ids
                .into_iter()
                .map(|id| id.ok_or_else(|| MataError::NotFound("field id".to_string())))
                .collect()
        }
    }

    fn ids(values: &[i64]) -> BTreeSet<i64> {
        values.iter().copied().collect()
    }

    #[test]
    fn folding_merges_width_case_kana_and_compatibility_forms() {
        assert_eq!(fold_for_search("ＡＢＣ abc"), "abc abc");
        assert_eq!(fold_for_search("Straße ΣΟΦΟΣ"), "strasse σοφοσ");
        assert_eq!(fold_for_search("カタカナ ｶﾀｶﾅ"), "かたかな かたかな");
        assert_eq!(fold_for_search("ガヴヵヶヽヾ"), "がゔゕゖゝゞ");
        assert_eq!(fold_for_search("ヷー"), "ヷー", "no hiragana counterpart");
        assert_eq!(
            fold_for_search("\u{F91D}"),
            "\u{6B04}",
            "compatibility ideograph"
        );
        assert_eq!(fold_for_search("ﬁ ①"), "fi 1");
        assert_ne!(
            fold_for_search("は"),
            fold_for_search("ば"),
            "voicing is not folded"
        );
    }

    #[test]
    fn note_fields_fold_per_field_without_html() {
        assert_eq!(
            fold_note_fields("<b>Bold</b> &amp; X\u{1f}<img src=\"Pic.PNG\">"),
            "bold & x\u{1f} pic.png "
        );
        assert_eq!(fold_note_fields(""), "");
    }

    #[test]
    fn text_is_stored_as_typed_and_found_by_any_equivalent_form() -> MataResult<()> {
        let mut f = fixture()?;
        let compatibility = "\u{F91D}\u{6B04}";
        let note = f.add(compatibility, "<b>カタカナ</b>")?;
        let stored = f
            .col
            .get_note(note)?
            .ok_or_else(|| MataError::NotFound("note".to_string()))?;
        assert_eq!(
            stored.fields[0], compatibility,
            "collection.anki2 keeps what was typed"
        );
        assert_eq!(f.found("\u{F91D}")?, ids(&[note]));
        assert_eq!(f.found("\u{6B04}\u{6B04}")?, ids(&[note]));
        assert_eq!(f.found("かたかな")?, ids(&[note]));
        assert_eq!(f.found("ｶﾀ")?, ids(&[note]), "short term is scanned");
        assert!(f.found("<b>")?.is_empty(), "markup is not text");
        assert!(f.found("b")?.is_empty());
        f.col.sanity_check()?;
        Ok(())
    }

    #[test]
    fn search_follows_edits_deletes_and_replacing_inserts() -> MataResult<()> {
        let mut f = fixture()?;
        let japan = f.add("日本語", "Japanese language")?;
        let tokyo = f.add("東京", "Japan's capital")?;
        assert_eq!(f.found("日本")?, ids(&[japan]));
        assert_eq!(f.found("JAPAN")?, ids(&[japan, tokyo]));
        assert_eq!(f.found("japan capital")?, ids(&[tokyo]), "terms are ANDed");
        assert!(f.found("ab")?.is_empty());
        assert!(f.found("語j")?.is_empty(), "a match never spans two fields");

        f.col
            .update_note_fields(japan, &["日本".to_string(), "Japan".to_string()], &f.clock)?;
        assert!(f.found("日本語")?.is_empty());
        assert_eq!(f.found("日本")?, ids(&[japan]));

        // Sync and import write with INSERT OR REPLACE, which fires no DELETE trigger.
        f.col.anki_connection().execute(
            "INSERT OR REPLACE INTO notes SELECT id, guid, mid, mod, usn, tags, 'replaced' || char(31) || 'x', sfld, csum, flags, data FROM notes WHERE id = ?1",
            [tokyo],
        )?;
        assert!(f.found("東京")?.is_empty());
        assert_eq!(f.found("replaced")?, ids(&[tokyo]));

        f.col.delete_notes(&[tokyo], &f.clock)?;
        assert!(f.found("replaced")?.is_empty());
        assert_eq!(f.index()?.len(), 1);
        Ok(())
    }

    #[test]
    fn search_ranks_deterministically_and_respects_limit() -> MataResult<()> {
        let mut f = fixture()?;
        let once = f.add("apple", "")?;
        let often = f.add("apple apple apple", "")?;
        let newer = f.add("apple", "")?;
        assert_eq!(f.col.search_text("apple", 10)?, vec![often, newer, once]);
        assert_eq!(f.col.search_text("apple", 1)?, vec![often]);
        assert_eq!(
            f.col.search_text("ap", 10)?,
            vec![newer, often, once],
            "scan: newest first"
        );
        assert!(f.col.search_text("apple", 0)?.is_empty());
        assert!(matches!(
            f.col.search_text("  ", 10),
            Err(MataError::InvalidInput(_))
        ));
        assert!(matches!(
            f.col.search_text("a\u{1f}b", 10),
            Err(MataError::InvalidInput(_))
        ));
        let too_many = vec!["x"; SEARCH_TOKENS_MAX + 1].join(" ");
        assert!(matches!(
            f.col.search_text(&too_many, 10),
            Err(MataError::BoundExceeded { .. })
        ));
        assert_eq!(
            f.found("\"app\"")?,
            BTreeSet::new(),
            "quotes are literal text"
        );
        Ok(())
    }

    /// The index must agree with a plain substring scan of folded text: the property
    /// that makes trigram MATCH and the short-term scan interchangeable.
    #[test]
    fn search_matches_brute_force_substring_scan() -> MataResult<()> {
        const ALPHABET: &[&str] = &["a", "B", "あ", "ア", "ｱ", "日", " ", "<i>", "&amp;", "\""];
        const NOTES: usize = 60;
        const QUERIES: usize = 200;
        const PIECES_MAX: u64 = 8;
        let mut f = fixture()?;
        let mut rng = DeterministicRng::from_seed(11);
        let pick = |rng: &mut DeterministicRng, pieces: u64| -> String {
            (0..pieces)
                .map(|_| ALPHABET[(rng.next_u64() % ALPHABET.len() as u64) as usize])
                .collect()
        };
        let mut notes = Vec::new();
        for _ in 0..NOTES {
            let front_pieces = rng.next_u64() % PIECES_MAX;
            let back_pieces = rng.next_u64() % PIECES_MAX;
            let (front, back) = (pick(&mut rng, front_pieces), pick(&mut rng, back_pieces));
            let id = f.add(&front, &back)?;
            notes.push((id, fold_note_fields(&format!("{front}\u{1f}{back}"))));
        }
        let mut checked = 0;
        for _ in 0..QUERIES {
            let pieces = 1 + rng.next_u64() % (PIECES_MAX / 2);
            let query = pick(&mut rng, pieces);
            let folded = fold_for_search(&query);
            let terms: Vec<&str> = folded.split_whitespace().collect();
            if terms.is_empty() {
                continue;
            }
            let expected: BTreeSet<i64> = notes
                .iter()
                .filter(|(_, text)| terms.iter().all(|term| text.contains(term)))
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(f.found(&query)?, expected, "query {query:?}");
            checked += 1;
        }
        assert!(checked > QUERIES / 2);
        Ok(())
    }

    #[test]
    fn adopt_rebuilds_stale_rows_and_is_idempotent() -> MataResult<()> {
        let mut f = fixture()?;
        let kept = f.add("kept", "")?;
        let edited = f.add("before", "")?;
        let gone = f.add("gone", "")?;
        let fresh = f.index()?;
        let conn = f.col.anki_connection();
        // Writes Mata did not see: Anki on the same file, or a full download.
        conn.execute_batch(
            "DROP TRIGGER temp.mata_search_note_updated;
             DROP TRIGGER temp.mata_search_note_deleted;
             DROP TRIGGER temp.mata_search_note_inserted;",
        )?;
        conn.execute(
            "UPDATE notes SET flds = 'after' || char(31) WHERE id = ?1",
            [edited],
        )?;
        conn.execute("DELETE FROM notes WHERE id = ?1", [gone])?;
        conn.execute("DELETE FROM mata.note_search WHERE rowid = ?1", [kept])?;
        assert_eq!(f.found("before")?, ids(&[edited]), "stale until adopted");

        crate::format::convert(conn)?;
        let adopted = f.index()?;
        assert_eq!(f.found("after")?, ids(&[edited]));
        assert!(f.found("before")?.is_empty());
        assert!(f.found("gone")?.is_empty());
        assert_eq!(f.found("kept")?, ids(&[kept]));
        assert_eq!(
            adopted[0], fresh[0],
            "a refolded row equals the trigger-written one"
        );

        crate::format::convert(conn)?;
        assert_eq!(f.index()?, adopted);
        Ok(())
    }

    #[test]
    fn duplicates_compare_chosen_fields_folded() -> MataResult<()> {
        let mut f = fixture()?;
        let katakana = f.add("カナ", "x")?;
        let hiragana = f.add("<b>かな</b>", "y")?;
        let halfwidth = f.add(" ｶﾅ ", "X")?;
        let _other = f.add("ほか", "x")?;
        let empty_one = f.add("", "z")?;
        let empty_two = f.add("<br>", "z")?;
        let [front, back] = f.field_ids()?[..] else {
            panic!("two fields")
        };

        assert_eq!(
            f.col.find_duplicates(f.notetype, &[front])?,
            vec![vec![katakana, hiragana, halfwidth]]
        );
        assert_eq!(
            f.col.find_duplicates(f.notetype, &[front, back])?,
            vec![vec![katakana, halfwidth], vec![empty_one, empty_two]],
            "an empty field is a value when another chosen field is not empty"
        );
        let by_back = f.col.find_duplicates(f.notetype, &[back])?;
        assert_eq!(by_back.len(), 2, "x/X group and z/z group: {by_back:?}");

        assert!(matches!(
            f.col.find_duplicates(f.notetype, &[]),
            Err(MataError::InvalidInput(_))
        ));
        assert!(matches!(
            f.col.find_duplicates(f.notetype, &[front, front]),
            Err(MataError::InvalidInput(_))
        ));
        assert!(matches!(
            f.col.find_duplicates(f.notetype, &[front ^ 1]),
            Err(MataError::InvalidInput(_))
        ));
        assert!(matches!(
            f.col.find_duplicates(-1, &[front]),
            Err(MataError::NotFound(_))
        ));
        Ok(())
    }
}
