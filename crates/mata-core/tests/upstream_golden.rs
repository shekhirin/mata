//! Golden vectors produced by upstream Anki itself (`tests/data/upstream_golden.json`):
//! a fresh upstream collection plus a nested deck, a filtered deck and a tuned preset,
//! dumped as Schema v18 rows and as upstream's own schema 11 downgrade of the same
//! collection. Regenerate with the scratch harness described in the file's
//! `upstream_rev` commit (`mata-interop golden <path>` built against upstream `rslib`).

use std::collections::BTreeMap;

use mata_core::schema_proto::{
    default_deck_common_bytes, default_deck_config_bytes, default_deck_kind_bytes,
};
use mata_core::{
    MataResult, NotetypeRows, SyncDeckConfigRow, SyncDeckRow, SyncFieldRow, SyncNotetypeRow,
    SyncTemplateRow, deck_config_from_schema11, deck_config_to_schema11, deck_from_schema11,
    deck_to_schema11, notetype_from_schema11, notetype_to_schema11, open_anki_in_memory,
};
use serde_json::Value;

fn golden() -> Value {
    let raw = include_str!("data/upstream_golden.json");
    serde_json::from_str(raw).unwrap_or_else(|e| panic!("golden JSON parses: {e}"))
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap_or_else(|e| panic!("hex: {e}")))
        .collect()
}

fn i(v: &Value, k: &str) -> i64 {
    v[k].as_i64()
        .unwrap_or_else(|| panic!("{k} is an integer in {v}"))
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str()
        .unwrap_or_else(|| panic!("{k} is a string in {v}"))
        .to_string()
}

fn rows(doc: &Value, table: &str) -> Vec<Value> {
    doc["v18"][table]
        .as_array()
        .unwrap_or_else(|| panic!("{table} rows"))
        .clone()
}

/// SQLite keeps `CREATE` text verbatim apart from the leading keywords; compare
/// statements modulo whitespace and Mata's `IF NOT EXISTS` (needed to reopen files).
fn normalize_sql(sql: &str) -> String {
    sql.replace("IF NOT EXISTS ", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn fresh_collection_ddl_matches_upstream_exactly() -> MataResult<()> {
    let doc = golden();
    let conn = open_anki_in_memory()?;
    mata_core::schema::init_schema_v18(&conn, 1_700_000_000, 1_700_000_000_000)?;
    let mut stmt = conn.prepare(
        "SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )?;
    let ours: Vec<(String, String, String)> = stmt
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, normalize_sql(&r.get::<_, String>(2)?)))
        })?
        .collect::<Result<_, _>>()?;
    let theirs: Vec<(String, String, String)> = rows(&doc, "ddl")
        .iter()
        .map(|r| (s(r, "type"), s(r, "name"), normalize_sql(&s(r, "sql"))))
        .collect();
    assert_eq!(ours, theirs);
    Ok(())
}

#[test]
fn fresh_collection_defaults_match_upstream_bytes() -> MataResult<()> {
    let doc = golden();
    let conn = open_anki_in_memory()?;
    mata_core::schema::init_schema_v18(&conn, 1_700_000_000, 1_700_000_000_000)?;

    let (conf, models, decks, dconf, tags): (String, String, String, String, String) = conn
        .query_row(
            "SELECT conf, models, decks, dconf, tags FROM col",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
    let col = &rows(&doc, "col")[0];
    assert_eq!(
        (conf, models, decks, dconf, tags),
        (
            s(col, "conf"),
            s(col, "models"),
            s(col, "decks"),
            s(col, "dconf"),
            s(col, "tags")
        )
    );

    let mut stmt = conn.prepare("SELECT KEY, usn, mtime_secs, val FROM config ORDER BY KEY")?;
    let ours: Vec<(String, i64, i64, Vec<u8>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let theirs: Vec<(String, i64, i64, Vec<u8>)> = rows(&doc, "config")
        .iter()
        .map(|r| {
            (
                s(r, "key"),
                i(r, "usn"),
                i(r, "mtime_secs"),
                unhex(&s(r, "val")),
            )
        })
        .collect();
    assert_eq!(
        ours.iter().map(|r| &r.0).collect::<Vec<_>>(),
        theirs.iter().map(|r| &r.0).collect::<Vec<_>>()
    );
    // The golden collection was created client-side: upstream stamped the host's
    // UTC offset into `creationOffset` and pointed `curModel` at the stock notetype
    // it had just added. Mata's deterministic core writes the server-side `null`s.
    let environmental = ["creationOffset", "curModel"];
    for (ours, theirs) in ours.iter().zip(&theirs) {
        if environmental.contains(&ours.0.as_str()) {
            assert_eq!(ours.3, b"null", "{}", ours.0);
        } else {
            assert_eq!(ours, theirs);
        }
    }

    let default_deck = rows(&doc, "decks")
        .into_iter()
        .find(|d| i(d, "id") == 1)
        .unwrap_or_else(|| panic!("deck 1"));
    assert_eq!(
        default_deck_common_bytes(),
        unhex(&s(&default_deck, "common"))
    );
    assert_eq!(default_deck_kind_bytes(1), unhex(&s(&default_deck, "kind")));
    let default_conf = rows(&doc, "deck_config")
        .into_iter()
        .find(|d| i(d, "id") == 1)
        .unwrap_or_else(|| panic!("conf 1"));
    assert_eq!(
        default_deck_config_bytes(),
        unhex(&s(&default_conf, "config"))
    );
    Ok(())
}

fn upstream_notetypes(doc: &Value) -> Vec<NotetypeRows> {
    let fields = rows(doc, "fields");
    let templates = rows(doc, "templates");
    rows(doc, "notetypes")
        .iter()
        .map(|nt| {
            let id = i(nt, "id");
            NotetypeRows {
                notetype: SyncNotetypeRow {
                    id,
                    name: s(nt, "name"),
                    mtime_secs: i(nt, "mtime_secs"),
                    usn: i(nt, "usn"),
                    config: unhex(&s(nt, "config")),
                },
                fields: fields
                    .iter()
                    .filter(|f| i(f, "ntid") == id)
                    .map(|f| SyncFieldRow {
                        ntid: id,
                        ord: i(f, "ord"),
                        name: s(f, "name"),
                        config: unhex(&s(f, "config")),
                    })
                    .collect(),
                templates: templates
                    .iter()
                    .filter(|t| i(t, "ntid") == id)
                    .map(|t| SyncTemplateRow {
                        ntid: id,
                        ord: i(t, "ord"),
                        name: s(t, "name"),
                        mtime_secs: i(t, "mtime_secs"),
                        usn: i(t, "usn"),
                        config: unhex(&s(t, "config")),
                    })
                    .collect(),
            }
        })
        .collect()
}

/// Upstream's schema 11 downgrade only rewrites `usn` on objects it serialises,
/// so compare the JSON objects key by key.
fn assert_same_json(ours: &Value, theirs: &Value, what: &str) {
    let ours: BTreeMap<&String, &Value> = ours
        .as_object()
        .unwrap_or_else(|| panic!("{what}: object"))
        .iter()
        .collect();
    let theirs: BTreeMap<&String, &Value> = theirs
        .as_object()
        .unwrap_or_else(|| panic!("{what}: object"))
        .iter()
        .collect();
    assert_eq!(
        ours.keys().collect::<Vec<_>>(),
        theirs.keys().collect::<Vec<_>>(),
        "{what}: keys"
    );
    for (key, value) in &theirs {
        assert_eq!(ours[key], *value, "{what}: `{key}`");
    }
}

#[test]
fn notetypes_convert_like_upstream_both_ways() -> MataResult<()> {
    let doc = golden();
    let models = &doc["schema11"]["models"];
    for rows in upstream_notetypes(&doc) {
        let id = rows.notetype.id.to_string();
        let theirs = &models[&id];
        assert_same_json(&notetype_to_schema11(&rows)?, theirs, &rows.notetype.name);

        let back = notetype_from_schema11(theirs)?;
        assert_eq!(back.notetype, rows.notetype, "{}", rows.notetype.name);
        for (b, r) in back.fields.iter().zip(&rows.fields) {
            assert_eq!((&b.name, b.ord, &b.config), (&r.name, r.ord, &r.config));
        }
        for (b, r) in back.templates.iter().zip(&rows.templates) {
            assert_eq!((&b.name, b.ord, &b.config), (&r.name, r.ord, &r.config));
        }
    }
    Ok(())
}

#[test]
fn decks_convert_like_upstream_both_ways() -> MataResult<()> {
    let doc = golden();
    let decks = &doc["schema11"]["decks"];
    for d in rows(&doc, "decks") {
        let row = SyncDeckRow {
            id: i(&d, "id"),
            name: s(&d, "name"),
            mtime_secs: i(&d, "mtime_secs"),
            usn: i(&d, "usn"),
            common: unhex(&s(&d, "common")),
            kind: unhex(&s(&d, "kind")),
        };
        let theirs = &decks[&row.id.to_string()];
        assert_same_json(&deck_to_schema11(&row)?, theirs, &row.name);
        assert_eq!(deck_from_schema11(theirs)?, row, "{}", row.name);
    }
    Ok(())
}

#[test]
fn deck_configs_convert_like_upstream_both_ways() -> MataResult<()> {
    let doc = golden();
    let dconf = &doc["schema11"]["dconf"];
    for c in rows(&doc, "deck_config") {
        let row = SyncDeckConfigRow {
            id: i(&c, "id"),
            name: s(&c, "name"),
            mtime_secs: i(&c, "mtime_secs"),
            usn: i(&c, "usn"),
            config: unhex(&s(&c, "config")),
        };
        let theirs = &dconf[&row.id.to_string()];
        assert_same_json(&deck_config_to_schema11(&row)?, theirs, &row.name);
        assert_eq!(deck_config_from_schema11(theirs)?, row, "{}", row.name);
    }
    Ok(())
}

/// Mata's stock notetypes against upstream's, ignoring the random field ids upstream
/// assigns. Image Occlusion is skipped: Mata does not ship its editor yet.
#[test]
fn stock_notetypes_match_upstream() -> MataResult<()> {
    use mata_core::schema_proto::{
        decode_field_config, decode_notetype_config, decode_template_config,
    };
    let doc = golden();
    let clock = mata_core::DeterministicClock::new(1_700_000_000_000);
    let mut col = mata_core::Collection::open_in_memory(&clock)?;
    col.add_stock_notetypes(&clock)?;
    let ours: Vec<NotetypeRows> = {
        let all = mata_core::extract_changes_since_usn(&col, -1)?;
        all.notetypes
            .iter()
            .map(|nt| NotetypeRows {
                notetype: nt.clone(),
                fields: all
                    .fields
                    .iter()
                    .filter(|f| f.ntid == nt.id)
                    .cloned()
                    .collect(),
                templates: all
                    .templates
                    .iter()
                    .filter(|t| t.ntid == nt.id)
                    .cloned()
                    .collect(),
            })
            .collect()
    };
    for theirs in upstream_notetypes(&doc) {
        if theirs.notetype.name == "Image Occlusion" {
            continue;
        }
        let ours = ours
            .iter()
            .find(|o| o.notetype.name == theirs.notetype.name)
            .unwrap_or_else(|| panic!("missing stock notetype {}", theirs.notetype.name));
        let name = &theirs.notetype.name;
        assert_eq!(
            decode_notetype_config(&ours.notetype.config)?,
            decode_notetype_config(&theirs.notetype.config)?,
            "{name}: config"
        );
        assert_eq!(
            ours.fields.len(),
            theirs.fields.len(),
            "{name}: field count"
        );
        for (o, t) in ours.fields.iter().zip(&theirs.fields) {
            let mut oc = decode_field_config(&o.config)?;
            let mut tc = decode_field_config(&t.config)?;
            oc.id = None;
            tc.id = None;
            assert_eq!((&o.name, oc), (&t.name, tc), "{name}: field");
        }
        assert_eq!(
            ours.templates.len(),
            theirs.templates.len(),
            "{name}: template count"
        );
        for (o, t) in ours.templates.iter().zip(&theirs.templates) {
            let (mut oc, _) = decode_template_config(&o.name, &o.config)?;
            let (mut tc, _) = decode_template_config(&t.name, &t.config)?;
            oc.id = None;
            tc.id = None;
            assert_eq!((&o.name, oc), (&t.name, tc), "{name}: template");
        }
    }
    Ok(())
}
