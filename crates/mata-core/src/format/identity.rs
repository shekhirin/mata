//! Every field and template has a stable id.
//!
//! Schema v18 has optional ids on fields and templates (`FieldConfig.id`,
//! `TemplateConfig.id`), but only uses them to match notetypes on import, and fields
//! written by older clients have none. Mata keys everything that refers to a field or
//! template (structured field types, merges across notetype changes) on these ids rather
//! than on position or name, so conversion gives every one an id.

use std::collections::BTreeSet;

use rusqlite::Connection;

use crate::collection::{SchemaIdKind, stable_schema_id};
use crate::error::MataResult;
use crate::format::Component;
use crate::schema_proto::{
    decode_field_config, decode_template_config, encode_field_config, encode_template_config,
};

pub const COMPONENT: Component = Component {
    name: "identity",
    migrations: &[],
    triggers: "",
    synced: &[],
    adopt,
};

/// The ids are derived like those of notetypes Mata creates, so two devices converting
/// the same collection agree on them without syncing. The row's usn is left alone: an id
/// is not a change Anki needs to see, and every Mata device derives the same one.
fn adopt(conn: &Connection) -> MataResult<()> {
    for (table, kind) in [
        ("fields", SchemaIdKind::Field),
        ("templates", SchemaIdKind::Template),
    ] {
        let mut stmt = conn.prepare(&format!(
            "SELECT ntid, ord, config FROM {table} ORDER BY ntid, ord"
        ))?;
        let rows: Vec<(i64, i64, Vec<u8>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        let mut by_notetype: std::collections::BTreeMap<i64, Vec<(i64, Vec<u8>)>> =
            Default::default();
        for (ntid, ord, config) in rows {
            by_notetype.entry(ntid).or_default().push((ord, config));
        }
        for (ntid, entries) in by_notetype {
            let ids = |config: &[u8]| -> MataResult<Option<i64>> {
                Ok(match kind {
                    SchemaIdKind::Field => decode_field_config(config)?.id,
                    SchemaIdKind::Template => decode_template_config("", config)?.0.id,
                })
            };
            let mut taken = BTreeSet::new();
            for (_, config) in &entries {
                if let Some(id) = ids(config)? {
                    taken.insert(id);
                }
            }
            let count = entries.len();
            for (ord, config) in &entries {
                if ids(config)?.is_some() {
                    continue;
                }
                let ord_index = usize::try_from(*ord).unwrap_or_default();
                // `stable_schema_id` is a bijection, so stepping by the entry count
                // reaches an unused id in at most `taken.len() + 1` tries.
                let id = (0..=taken.len())
                    .map(|attempt| stable_schema_id(ntid, kind, ord_index + attempt * count))
                    .find(|candidate| !taken.contains(candidate))
                    .unwrap_or_else(|| stable_schema_id(ntid, kind, ord_index));
                taken.insert(id);
                let encoded = match kind {
                    SchemaIdKind::Field => {
                        let mut cfg = decode_field_config(config)?;
                        cfg.id = Some(id);
                        encode_field_config(&cfg)
                    }
                    SchemaIdKind::Template => {
                        let (mut cfg, _) = decode_template_config("", config)?;
                        cfg.id = Some(id);
                        encode_template_config(&cfg)
                    }
                };
                conn.execute(
                    &format!("UPDATE {table} SET config = ?1 WHERE ntid = ?2 AND ord = ?3"),
                    (encoded, ntid, ord),
                )?;
            }
        }
    }
    Ok(())
}
