use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::error::{MataError, MataResult};
use crate::platform::{Clock, IdGenerator, MonotonicIdGenerator, Rng};
use crate::schema::{init_schema_v18, verify_schema_v18};
use crate::sidecar::SidecarStore;

/// Anki's standard unit separator (`\x1f`) joining note fields in `notes.flds`.
pub const ANKI_FIELD_SEPARATOR: char = '\x1f';

/// Maximum number of fields per Anki note type (caller/sanity bound).
pub const NOTETYPE_FIELDS_MAX: usize = 128;

/// Maximum number of card templates per Anki note type.
pub const NOTETYPE_TEMPLATES_MAX: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckRecord {
    pub id: i64,
    pub name: String,
    pub mtime_secs: i64,
    pub usn: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotetypeRecord {
    pub id: i64,
    pub name: String,
    pub fields: Vec<String>,
    pub templates: Vec<TemplateSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateSpec {
    pub name: String,
    pub qfmt: String,
    pub afmt: String,
}

#[derive(Debug, Clone)]
pub struct NewNote<'a> {
    pub deck_id: i64,
    pub notetype_id: i64,
    pub fields: &'a [String],
    pub tags: &'a [String],
    pub allow_duplicate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteRecord {
    pub id: i64,
    pub guid: String,
    pub notetype_id: i64,
    pub mod_secs: i64,
    pub usn: i64,
    pub tags: Vec<String>,
    pub fields: Vec<String>,
    pub sort_field: String,
    pub checksum: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardRecord {
    pub id: i64,
    pub note_id: i64,
    pub deck_id: i64,
    pub ord: i64,
    pub mod_secs: i64,
    pub usn: i64,
    pub card_type: i64,
    pub queue: i64,
    pub due: i64,
    pub ivl: i64,
    pub factor: i64,
    pub reps: i64,
    pub lapses: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewLogRecord {
    pub id: i64,
    pub card_id: i64,
    pub usn: i64,
    pub ease: i64,
    pub ivl: i64,
    pub last_ivl: i64,
    pub factor: i64,
    pub time_ms: i64,
    pub rev_type: i64,
}

pub struct Collection {
    anki_conn: Connection,
    sidecar: SidecarStore,
    id_gen: MonotonicIdGenerator,
}

impl Collection {
    pub fn open_in_memory(clock: &dyn Clock) -> MataResult<Self> {
        let anki_conn = Connection::open_in_memory()?;
        init_schema_v18(&anki_conn, clock.now_epoch_secs(), clock.now_epoch_ms())?;
        let sidecar = SidecarStore::open_in_memory()?;
        Ok(Self {
            anki_conn,
            sidecar,
            id_gen: MonotonicIdGenerator::default(),
        })
    }

    pub fn open_files(anki_db_path: &Path, sidecar_db_path: &Path, clock: &dyn Clock) -> MataResult<Self> {
        let anki_conn = Connection::open(anki_db_path)?;
        init_schema_v18(&anki_conn, clock.now_epoch_secs(), clock.now_epoch_ms())?;
        let sidecar = SidecarStore::open_file(sidecar_db_path)?;
        Ok(Self {
            anki_conn,
            sidecar,
            id_gen: MonotonicIdGenerator::default(),
        })
    }

    pub fn sidecar(&self) -> &SidecarStore {
        &self.sidecar
    }

    /// Exposes the underlying Anki SQLite connection strictly for low-level
    /// integrity checks and simulator fault injection.
    pub fn anki_connection(&self) -> &Connection {
        &self.anki_conn
    }

    pub fn sanity_check(&self) -> MataResult<()> {
        verify_schema_v18(&self.anki_conn)?;

        let orphan_cards: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM cards WHERE nid NOT IN (SELECT id FROM notes)",
            [],
            |row| row.get(0),
        )?;
        if orphan_cards > 0 {
            return Err(MataError::SchemaViolation(format!(
                "found {orphan_cards} cards referencing missing notes"
            )));
        }

        let missing_deck_cards: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM cards WHERE did NOT IN (SELECT id FROM decks)",
            [],
            |row| row.get(0),
        )?;
        if missing_deck_cards > 0 {
            return Err(MataError::SchemaViolation(format!(
                "found {missing_deck_cards} cards referencing missing decks"
            )));
        }

        Ok(())
    }

    pub fn create_deck(&mut self, name: &str, clock: &dyn Clock) -> MataResult<DeckRecord> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(MataError::InvalidInput("deck name cannot be empty".to_string()));
        }

        let id = self.id_gen.next_id(clock);
        let mtime_secs = clock.now_epoch_secs();
        let usn = -1i64;

        self.anki_conn.execute(
            "INSERT INTO decks (id, name, mtime_secs, usn, common, kind)
             VALUES (?1, ?2, ?3, ?4, X'', X'')",
            (id, trimmed, mtime_secs, usn),
        )?;

        Ok(DeckRecord {
            id,
            name: trimmed.to_string(),
            mtime_secs,
            usn,
        })
    }

    pub fn list_decks(&self) -> MataResult<Vec<DeckRecord>> {
        let mut stmt = self
            .anki_conn
            .prepare("SELECT id, name, mtime_secs, usn FROM decks ORDER BY name ASC, id ASC")?;
        let rows = stmt.query_map([], |row| {
            Ok(DeckRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                mtime_secs: row.get(2)?,
                usn: row.get(3)?,
            })
        })?;

        let mut decks = Vec::new();
        for row in rows {
            decks.push(row?);
        }
        Ok(decks)
    }

    pub fn create_notetype(
        &mut self,
        name: &str,
        fields: &[String],
        templates: &[TemplateSpec],
        clock: &dyn Clock,
    ) -> MataResult<NotetypeRecord> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(MataError::InvalidInput(
                "notetype name cannot be empty".to_string(),
            ));
        }
        if fields.is_empty() {
            return Err(MataError::InvalidInput(
                "notetype must declare at least one field".to_string(),
            ));
        }
        if fields.len() > NOTETYPE_FIELDS_MAX {
            return Err(MataError::BoundExceeded {
                name: "notetype_fields",
                limit: NOTETYPE_FIELDS_MAX,
            });
        }
        if templates.is_empty() {
            return Err(MataError::InvalidInput(
                "notetype must declare at least one template".to_string(),
            ));
        }
        if templates.len() > NOTETYPE_TEMPLATES_MAX {
            return Err(MataError::BoundExceeded {
                name: "notetype_templates",
                limit: NOTETYPE_TEMPLATES_MAX,
            });
        }

        let id = self.id_gen.next_id(clock);
        let mtime_secs = clock.now_epoch_secs();
        let usn = -1i64;

        let tx = self.anki_conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO notetypes (id, name, mtime_secs, usn, config)
             VALUES (?1, ?2, ?3, ?4, X'')",
            (id, trimmed, mtime_secs, usn),
        )?;

        for (ord, field_name) in fields.iter().enumerate() {
            let field_name = field_name.trim();
            if field_name.is_empty() {
                return Err(MataError::InvalidInput(
                    "notetype field name cannot be empty".to_string(),
                ));
            }
            tx.execute(
                "INSERT INTO fields (ntid, ord, name, config) VALUES (?1, ?2, ?3, X'')",
                (id, ord as i64, field_name),
            )?;
        }

        for (ord, tpl) in templates.iter().enumerate() {
            let config = serde_json::to_vec(tpl)?;
            tx.execute(
                "INSERT INTO templates (ntid, ord, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (id, ord as i64, &tpl.name, mtime_secs, usn, config),
            )?;
        }

        tx.commit()?;

        Ok(NotetypeRecord {
            id,
            name: trimmed.to_string(),
            fields: fields.to_vec(),
            templates: templates.to_vec(),
        })
    }

    pub fn add_note(
        &mut self,
        input: &NewNote<'_>,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<(NoteRecord, Vec<CardRecord>)> {
        let deck_id = input.deck_id;
        let notetype_id = input.notetype_id;
        let fields = input.fields;
        let tags = input.tags;
        let allow_duplicate = input.allow_duplicate;
        let deck_exists: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM decks WHERE id = ?1",
            [deck_id],
            |row| row.get(0),
        )?;
        if deck_exists == 0 {
            return Err(MataError::NotFound(format!("deck {deck_id}")));
        }

        let expected_field_count: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM fields WHERE ntid = ?1",
            [notetype_id],
            |row| row.get(0),
        )?;
        if expected_field_count == 0 {
            return Err(MataError::NotFound(format!("notetype {notetype_id}")));
        }
        if fields.len() != expected_field_count as usize {
            return Err(MataError::InvalidInput(format!(
                "expected {expected_field_count} fields for notetype {notetype_id}, got {}",
                fields.len()
            )));
        }

        for field in fields {
            if field.contains(ANKI_FIELD_SEPARATOR) {
                return Err(MataError::InvalidInput(
                    "field value cannot contain ASCII unit separator (0x1f)".to_string(),
                ));
            }
        }

        let sort_field = fields[0].clone();
        let checksum = compute_field_checksum(&sort_field);

        if !allow_duplicate {
            let duplicate_count: i64 = self.anki_conn.query_row(
                "SELECT COUNT(*) FROM notes WHERE mid = ?1 AND csum = ?2 AND sfld = ?3",
                (notetype_id, checksum, &sort_field),
                |row| row.get(0),
            )?;
            if duplicate_count > 0 {
                return Err(MataError::DuplicateNote { deck_id, checksum });
            }
        }

        let template_count: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM templates WHERE ntid = ?1",
            [notetype_id],
            |row| row.get(0),
        )?;
        assert!(
            template_count > 0,
            "notetype {notetype_id} must have at least one template"
        );

        let note_id = self.id_gen.next_id(clock);
        let guid = generate_guid(rng);
        let mod_secs = clock.now_epoch_secs();
        let usn = -1i64;
        let joined_fields = fields.join(&ANKI_FIELD_SEPARATOR.to_string());
        let formatted_tags = format_anki_tags(tags);

        let mut card_ids = Vec::with_capacity(template_count as usize);
        for _ in 0..template_count {
            card_ids.push(self.id_gen.next_id(clock));
        }

        let tx = self.anki_conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO notes (id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, '')",
            (
                note_id,
                &guid,
                notetype_id,
                mod_secs,
                usn,
                &formatted_tags,
                &joined_fields,
                &sort_field,
                checksum,
            ),
        )?;

        let mut cards = Vec::with_capacity(card_ids.len());
        for (ord, card_id) in card_ids.into_iter().enumerate() {
            let ord_i64 = ord as i64;
            tx.execute(
                "INSERT INTO cards
                 (id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?1, 0, 0, 0, 0, 0, 0, 0, 0, '')",
                (card_id, note_id, deck_id, ord_i64, mod_secs, usn),
            )?;
            cards.push(CardRecord {
                id: card_id,
                note_id,
                deck_id,
                ord: ord_i64,
                mod_secs,
                usn,
                card_type: 0,
                queue: 0,
                due: card_id,
                ivl: 0,
                factor: 0,
                reps: 0,
                lapses: 0,
            });
        }
        tx.commit()?;

        let note = NoteRecord {
            id: note_id,
            guid,
            notetype_id,
            mod_secs,
            usn,
            tags: tags.to_vec(),
            fields: fields.to_vec(),
            sort_field,
            checksum,
        };

        // Paired read-back assertion: verify the note and its cards persisted cleanly.
        let persisted_cards: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM cards WHERE nid = ?1",
            [note_id],
            |row| row.get(0),
        )?;
        assert_eq!(
            persisted_cards, template_count,
            "persisted card count must match notetype template count"
        );

        Ok((note, cards))
    }

    pub fn get_note(&self, note_id: i64) -> MataResult<Option<NoteRecord>> {
        let mut stmt = self.anki_conn.prepare(
            "SELECT id, guid, mid, mod, usn, tags, flds, sfld, csum FROM notes WHERE id = ?1",
        )?;
        let mut rows = stmt.query([note_id])?;
        match rows.next()? {
            Some(row) => {
                let raw_tags: String = row.get(5)?;
                let raw_flds: String = row.get(6)?;
                Ok(Some(NoteRecord {
                    id: row.get(0)?,
                    guid: row.get(1)?,
                    notetype_id: row.get(2)?,
                    mod_secs: row.get(3)?,
                    usn: row.get(4)?,
                    tags: parse_anki_tags(&raw_tags),
                    fields: raw_flds
                        .split(ANKI_FIELD_SEPARATOR)
                        .map(str::to_string)
                        .collect(),
                    sort_field: row.get(7)?,
                    checksum: row.get(8)?,
                }))
            }
            None => Ok(None),
        }
    }

    pub fn get_card(&self, card_id: i64) -> MataResult<Option<CardRecord>> {
        let mut stmt = self.anki_conn.prepare(
            "SELECT id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses
             FROM cards WHERE id = ?1",
        )?;
        let mut rows = stmt.query([card_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(CardRecord {
                id: row.get(0)?,
                note_id: row.get(1)?,
                deck_id: row.get(2)?,
                ord: row.get(3)?,
                mod_secs: row.get(4)?,
                usn: row.get(5)?,
                card_type: row.get(6)?,
                queue: row.get(7)?,
                due: row.get(8)?,
                ivl: row.get(9)?,
                factor: row.get(10)?,
                reps: row.get(11)?,
                lapses: row.get(12)?,
            })),
            None => Ok(None),
        }
    }
}

/// Deterministic 32-bit FNV-1a checksum over the normalized sort field.
/// Note: Phase 4 Anki Sync differential fuzzing will verify SHA1-based Anki `csum`
/// parity when exchanging chunks with AnkiWeb.
fn compute_field_checksum(sort_field: &str) -> i64 {
    let mut hash: u32 = 0x811C_9DC5;
    for byte in sort_field.trim().as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    i64::from(hash)
}

fn generate_guid(rng: &mut dyn Rng) -> String {
    const BASE91_CHARS: &[u8] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+,-./:;<=>?@[]^_`{|}~";
    let mut out = String::with_capacity(10);
    let mut n = rng.next_u64();
    for _ in 0..10 {
        let idx = (n % BASE91_CHARS.len() as u64) as usize;
        out.push(BASE91_CHARS[idx] as char);
        n /= BASE91_CHARS.len() as u64;
        if n == 0 {
            n = rng.next_u64();
        }
    }
    assert_eq!(out.len(), 10, "anki guid must be 10 characters");
    out
}

fn format_anki_tags(tags: &[String]) -> String {
    let cleaned: Vec<&str> = tags
        .iter()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty())
        .collect();
    if cleaned.is_empty() {
        String::new()
    } else {
        format!(" {} ", cleaned.join(" "))
    }
}

fn parse_anki_tags(raw: &str) -> Vec<String> {
    raw.split_whitespace().map(str::to_string).collect()
}
