use std::collections::BTreeMap;

use mata_core::{Collection, DuplicateScope, NotetypeRecord, strip_html_for_checksum};

use crate::error::AnkiConnectError;
use crate::types::NoteOptionsInput;

const ANKI_FIELD_SEPARATOR: char = '\x1f';

/// Resolves AnkiConnect note duplicate-checking options into a validated `DuplicateScope`.
///
/// Explicitly verifies that `duplicateScope` is `"collection"` or `"deck"` and that
/// any `duplicateScopeOptions.deckName` override refers to an existing deck (`T2-R3.6-03`, `T2-R3.6-04`).
pub fn resolve_duplicate_scope(
    col: &Collection,
    options: Option<&NoteOptionsInput>,
) -> Result<(bool, DuplicateScope), AnkiConnectError> {
    let allow_duplicate = options.and_then(|o| o.allow_duplicate).unwrap_or(false);
    let scope_str = options
        .and_then(|o| o.duplicate_scope.as_deref())
        .unwrap_or("collection");
    let scope_opts = options.and_then(|o| o.duplicate_scope_options.as_ref());
    let check_children = scope_opts.and_then(|o| o.check_children).unwrap_or(false);
    let check_all_models = scope_opts.and_then(|o| o.check_all_models).unwrap_or(false);
    let override_deck = scope_opts.and_then(|o| o.deck_name.as_ref());

    match scope_str {
        "collection" => Ok((
            allow_duplicate,
            DuplicateScope::Collection { check_all_models },
        )),
        "deck" => {
            if let Some(deck_name) = override_deck
                && (deck_name.trim().is_empty() || col.get_deck_by_name(deck_name)?.is_none())
            {
                return Err(AnkiConnectError::NotFound(format!(
                    "deck was not found: {deck_name}"
                )));
            }
            Ok((
                allow_duplicate,
                DuplicateScope::Deck {
                    deck_name: override_deck.cloned(),
                    check_children,
                    check_all_models,
                },
            ))
        }
        other => Err(AnkiConnectError::InvalidRequest(format!(
            "invalid duplicateScope '{other}' (expected 'collection' or 'deck')"
        ))),
    }
}

/// Maps an AnkiConnect partial field map onto the notetype's ordered field list.
///
/// Omitted fields default to `""`. Unknown field names are ignored cleanly, and any
/// ASCII unit separator (`\x1f`) in provided field values is rejected.
pub fn prepare_ordered_fields(
    notetype: &NotetypeRecord,
    provided_fields: &BTreeMap<String, String>,
) -> Result<Vec<String>, AnkiConnectError> {
    for value in provided_fields.values() {
        if value.contains(ANKI_FIELD_SEPARATOR) {
            return Err(AnkiConnectError::InvalidRequest(
                "field value cannot contain ASCII unit separator (0x1f)".to_string(),
            ));
        }
    }

    let mut ordered = Vec::with_capacity(notetype.fields.len());
    for field_name in &notetype.fields {
        ordered.push(provided_fields.get(field_name).cloned().unwrap_or_default());
    }
    Ok(ordered)
}

/// Validates that the note's sort field (first field after HTML/sound stripping) is non-empty.
pub fn validate_first_field_non_empty(fields: &[String]) -> Result<(), AnkiConnectError> {
    let Some(first) = fields.first() else {
        return Err(AnkiConnectError::EmptyNote(
            "cannot create note because it is empty".to_string(),
        ));
    };
    if strip_html_for_checksum(first).trim().is_empty() {
        return Err(AnkiConnectError::EmptyNote(
            "cannot create note because it is empty".to_string(),
        ));
    }
    Ok(())
}
