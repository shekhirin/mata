use std::collections::{BTreeMap, BTreeSet};

use mata_core::schema_proto::{NotetypeConfig, decode_notetype_config, encode_notetype_config};
use mata_core::sync_support::{CollectionChanges, apply_changes, extract_changes_since_usn};
use mata_core::{
    Clock, Collection, DuplicateScope, MediaStore, NewNote, NotetypeRecord, NotetypeRows,
    PACKAGE_SQLITE_BYTES_MAX, RenderContext, Rng, SpecialFields, TemplateSpec, card_field_map,
    import_apkg_bytes, notetype_to_schema11, render_template,
};
use serde_json::{Value, json};

use crate::duplicate::{
    prepare_ordered_fields, resolve_duplicate_scope, validate_first_field_non_empty,
};
use crate::error::AnkiConnectError;
use crate::media::{
    MediaSourceFetcher, apply_note_attachments, delete_media_file, get_media_files_names,
    prepare_note_attachments, retrieve_media_file, store_media_file,
};
use crate::types::{
    AnkiConnectRequest, AnkiConnectResponse, CanAddErrorDetail, CardInfoDto, CreateModelParams,
    FieldInfoDto, NoteInfoDto, NoteInput, UpdateNoteInput,
};
use crate::{ANKICONNECT_API_VERSION, MULTI_ACTIONS_MAX, MULTI_DEPTH_MAX};

/// Every action the dispatcher answers, as `apiReflect` lists them.
pub const SUPPORTED_ACTIONS: &[&str] = &[
    "addNote",
    "addNotes",
    "addTags",
    "apiReflect",
    "canAddNotes",
    "canAddNotesWithErrorDetail",
    "cardsInfo",
    "createDeck",
    "createModel",
    "deckNames",
    "deckNamesAndIds",
    "deleteMediaFile",
    "deleteNotes",
    "findCards",
    "findNotes",
    "getMediaFilesNames",
    "getProfiles",
    "getTags",
    "guiAddCards",
    "guiBrowse",
    "importPackage",
    "modelFieldNames",
    "modelNames",
    "modelNamesAndIds",
    "modelStyling",
    "modelTemplates",
    "multi",
    "notesInfo",
    "removeTags",
    "requestPermission",
    "retrieveMediaFile",
    "storeMediaFile",
    "sync",
    "updateNoteFields",
    "version",
];

/// Optional GUI lifecycle callbacks for desktop/hybrid hosts.
pub trait GuiHooks: Send + Sync {
    fn on_gui_browse(&self, _query: &str, _card_ids: &[i64]) -> Result<(), AnkiConnectError> {
        Ok(())
    }

    fn on_gui_add_cards(&self, _note_id: Option<i64>) -> Result<(), AnkiConnectError> {
        Ok(())
    }
}

/// Optional synchronization callback triggered by the AnkiConnect `sync` action.
pub trait SyncTrigger: Send + Sync {
    fn trigger_sync(
        &self,
        col: &mut Collection,
        media: &mut dyn MediaStore,
        clock: &dyn Clock,
    ) -> Result<(), AnkiConnectError>;
}

/// Configuration for the AnkiConnect JSON-RPC dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnkiConnectConfig {
    pub api_key: Option<String>,
    pub allowed_origins: BTreeSet<String>,
    pub profile_name: String,
}

impl Default for AnkiConnectConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            allowed_origins: BTreeSet::new(),
            profile_name: "User 1".to_string(),
        }
    }
}

/// Mutable execution context injected into [`AnkiConnectDispatcher`].
pub struct AnkiConnectContext<'a> {
    pub col: &'a mut Collection,
    pub media: &'a mut dyn MediaStore,
    pub clock: &'a dyn Clock,
    pub rng: &'a mut dyn Rng,
    pub fetcher: &'a dyn MediaSourceFetcher,
    pub gui_hooks: Option<&'a dyn GuiHooks>,
    pub sync_trigger: Option<&'a dyn SyncTrigger>,
    pub config: &'a AnkiConnectConfig,
}

/// Pure, synchronous, deterministic AnkiConnect v5/v6 JSON-RPC dispatcher.
pub struct AnkiConnectDispatcher;

impl AnkiConnectDispatcher {
    /// Parses raw JSON request bytes and dispatches the action synchronously.
    pub fn dispatch_bytes(
        ctx: &mut AnkiConnectContext<'_>,
        raw_bytes: &[u8],
        origin: Option<&str>,
    ) -> AnkiConnectResponse {
        let value: Value = match serde_json::from_slice(raw_bytes) {
            Ok(v) => v,
            Err(err) => {
                return AnkiConnectResponse::err(format!("invalid JSON request: {err}"));
            }
        };
        let req = match AnkiConnectRequest::from_value(&value) {
            Ok(r) => r,
            Err(err) => return AnkiConnectResponse::err(err.to_string()),
        };
        Self::dispatch(ctx, &req, origin)
    }

    /// Validates and executes a structured [`AnkiConnectRequest`].
    pub fn dispatch(
        ctx: &mut AnkiConnectContext<'_>,
        req: &AnkiConnectRequest,
        origin: Option<&str>,
    ) -> AnkiConnectResponse {
        Self::dispatch_inner(ctx, req, origin, 0, false)
    }

    fn dispatch_inner(
        ctx: &mut AnkiConnectContext<'_>,
        req: &AnkiConnectRequest,
        origin: Option<&str>,
        multi_depth: usize,
        inherited_auth: bool,
    ) -> AnkiConnectResponse {
        match Self::execute(ctx, req, origin, multi_depth, inherited_auth) {
            Ok(result) => AnkiConnectResponse::ok(result).for_version(req.version),
            Err(err) => AnkiConnectResponse::err(err.to_string()),
        }
    }

    fn execute(
        ctx: &mut AnkiConnectContext<'_>,
        req: &AnkiConnectRequest,
        origin: Option<&str>,
        multi_depth: usize,
        inherited_auth: bool,
    ) -> Result<Value, AnkiConnectError> {
        if !inherited_auth && req.action != "requestPermission" {
            verify_api_key(ctx.config.api_key.as_deref(), req.key.as_ref())?;
        }

        let bound = normalize_params(
            &req.action,
            bind_params(&req.action, req.params.as_ref(), multi_depth > 0)?,
        )?;
        let params = Some(&bound);

        match req.action.as_str() {
            "version" => Ok(json!(ANKICONNECT_API_VERSION)),
            "requestPermission" => Ok(handle_request_permission(origin, ctx.config)),
            "deckNames" => handle_deck_names(ctx.col),
            "deckNamesAndIds" => handle_deck_names_and_ids(ctx.col),
            "createDeck" => handle_create_deck(ctx.col, ctx.clock, params),
            "modelNames" => handle_model_names(ctx.col),
            "modelNamesAndIds" => handle_model_names_and_ids(ctx.col),
            "modelFieldNames" => handle_model_field_names(ctx.col, params),
            "createModel" => handle_create_model(ctx.col, ctx.clock, params),
            "modelTemplates" => handle_model_templates(ctx.col, params),
            "modelStyling" => handle_model_styling(ctx.col, params),
            "addNote" => handle_add_note(ctx, params),
            "addNotes" => handle_add_notes(ctx, params),
            "canAddNotes" => handle_can_add_notes(ctx, params),
            "canAddNotesWithErrorDetail" => handle_can_add_notes_detail(ctx, params),
            "deleteNotes" => handle_delete_notes(ctx.col, ctx.clock, params),
            "findNotes" => handle_find_notes(ctx.col, ctx.clock, params),
            "findCards" => handle_find_cards(ctx.col, ctx.clock, params),
            "notesInfo" => handle_notes_info(ctx.col, ctx.clock, &ctx.config.profile_name, params),
            "cardsInfo" => handle_cards_info(ctx.col, params),
            "updateNoteFields" => handle_update_note_fields(ctx, params),
            "addTags" => handle_add_tags(ctx.col, ctx.clock, params),
            "removeTags" => handle_remove_tags(ctx.col, ctx.clock, params),
            "getTags" => handle_get_tags(ctx.col),
            "storeMediaFile" => handle_store_media_file(ctx, params),
            "retrieveMediaFile" => handle_retrieve_media_file(ctx.media, params),
            "deleteMediaFile" => handle_delete_media_file(ctx, params),
            "getMediaFilesNames" => handle_get_media_files_names(ctx.media, params),
            "multi" => handle_multi(ctx, params, origin, multi_depth),
            "guiBrowse" => handle_gui_browse(ctx, params),
            "guiAddCards" => handle_gui_add_cards(ctx, params),
            "sync" => handle_sync(ctx),
            "apiReflect" => handle_api_reflect(params),
            "getProfiles" => Ok(json!([ctx.config.profile_name])),
            "importPackage" => handle_import_package(ctx, params),
            // `bind_params` admits only the actions listed in `SIGNATURES`.
            _ => Err(unsupported_action()),
        }
    }
}

fn unsupported_action() -> AnkiConnectError {
    AnkiConnectError::InvalidRequest("unsupported action".to_string())
}

/// Upstream's declared parameters per action, in order, and whether each has a default.
/// Its dispatcher binds request params to these Python signatures: unknown keys are
/// dropped, `null` for a defaulted parameter means the default, and a missing required
/// one fails with Python's own binder message.
const SIGNATURES: &[(&str, &[(&str, bool)])] = &[
    ("version", &[]),
    ("requestPermission", &[("origin", true), ("allowed", true)]),
    ("getProfiles", &[]),
    ("sync", &[]),
    ("multi", &[("actions", true)]),
    ("deckNames", &[]),
    ("deckNamesAndIds", &[]),
    ("createDeck", &[("deck", true)]),
    (
        "storeMediaFile",
        &[
            ("filename", true),
            ("data", false),
            ("path", false),
            ("url", false),
            ("skipHash", false),
            ("deleteExisting", false),
        ],
    ),
    ("retrieveMediaFile", &[("filename", true)]),
    ("getMediaFilesNames", &[("pattern", false)]),
    ("deleteMediaFile", &[("filename", true)]),
    ("addNote", &[("note", true)]),
    ("updateNoteFields", &[("note", true)]),
    (
        "addTags",
        &[("notes", true), ("tags", true), ("add", false)],
    ),
    ("removeTags", &[("notes", true), ("tags", true)]),
    ("getTags", &[]),
    ("modelNames", &[]),
    (
        "createModel",
        &[
            ("modelName", true),
            ("inOrderFields", true),
            ("cardTemplates", true),
            ("css", false),
            ("isCloze", false),
        ],
    ),
    ("modelNamesAndIds", &[]),
    ("modelFieldNames", &[("modelName", true)]),
    ("modelTemplates", &[("modelName", true)]),
    ("modelStyling", &[("modelName", true)]),
    ("findNotes", &[("query", false)]),
    ("findCards", &[("query", false)]),
    ("cardsInfo", &[("cards", true), ("fields", false)]),
    ("notesInfo", &[("notes", false), ("query", false)]),
    ("deleteNotes", &[("notes", true)]),
    ("guiBrowse", &[("query", false), ("reorderCards", false)]),
    ("guiAddCards", &[("note", false)]),
    ("addNotes", &[("notes", true)]),
    ("canAddNotes", &[("notes", true)]),
    ("canAddNotesWithErrorDetail", &[("notes", true)]),
    ("importPackage", &[("path", true)]),
    ("apiReflect", &[("scopes", false), ("actions", false)]),
];

/// Binds `params` to `action`'s upstream signature (see [`SIGNATURES`]). Top-level
/// `requestPermission` gets `origin`/`allowed` from the HTTP layer, as upstream injects
/// them; inside `multi` nothing does, so it fails to bind there exactly as upstream.
fn bind_params(
    action: &str,
    params: Option<&Value>,
    nested: bool,
) -> Result<Value, AnkiConnectError> {
    let (_, signature) = SIGNATURES
        .iter()
        .find(|(name, _)| *name == action)
        .ok_or_else(unsupported_action)?;
    let empty = serde_json::Map::new();
    let given = params.and_then(Value::as_object).unwrap_or(&empty);
    let mut bound = serde_json::Map::new();
    let mut missing = Vec::new();
    for (name, required) in signature.iter() {
        let injected = action == "requestPermission" && !nested;
        match given.get(*name) {
            Some(Value::Null) if !required => {}
            Some(v) => {
                bound.insert((*name).to_string(), v.clone());
            }
            None if *required && !injected => missing.push(format!("'{name}'")),
            None => {}
        }
    }
    if !missing.is_empty() {
        let n = missing.len();
        let list = match missing.as_slice() {
            [one] => one.clone(),
            [a, b] => format!("{a} and {b}"),
            [init @ .., last] => format!("{}, and {last}", init.join(", ")),
            [] => String::new(),
        };
        return Err(AnkiConnectError::InvalidRequest(format!(
            "AnkiConnect.{action}() missing {n} required positional argument{}: {list}",
            if n == 1 { "" } else { "s" }
        )));
    }
    Ok(Value::Object(bound))
}

fn invalid_id() -> AnkiConnectError {
    AnkiConnectError::InvalidRequest("Expected a positive signed 64-bit decimal ID.".to_string())
}

/// Upstream's `Legacy.identifier`: a positive signed 64-bit id, also as a decimal string.
fn legacy_identifier(value: &Value) -> Result<Value, AnkiConnectError> {
    if value.is_boolean() {
        return Err(invalid_id());
    }
    match crate::types::legacy_integer(value) {
        Some(id) if id > 0 => Ok(json!(id)),
        _ => Err(invalid_id()),
    }
}

/// Upstream's `Legacy.boolean`: null is the default; `"true"`/`"false"`/`"1"`/`"0"` and
/// the integers 0/1 count as booleans.
fn legacy_boolean(value: &Value, default: bool, label: &str) -> Result<Value, AnkiConnectError> {
    let b = match value {
        Value::Null => Some(default),
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        Value::Number(n) => match n.as_i64() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        _ => None,
    };
    b.map(Value::Bool)
        .ok_or_else(|| AnkiConnectError::InvalidRequest(format!("{label} must be boolean")))
}

/// A scalar where upstream wants a list becomes a one-element list; null becomes empty.
fn legacy_array(value: &Value) -> Value {
    match value {
        Value::Null => json!([]),
        Value::Array(_) => value.clone(),
        other => json!([other]),
    }
}

/// Upstream's `Legacy.normalize_note`: null option objects mean empty ones, attachment
/// lists accept a single attachment, and attachment `deleteExisting` defaults to false.
fn legacy_note(note: &Value) -> Result<Value, AnkiConnectError> {
    let Some(map) = note.as_object() else {
        return Ok(note.clone());
    };
    let mut map = map.clone();
    if let Some(id) = map.get("id") {
        let id = crate::types::legacy_integer(id)
            .filter(|_| !id.is_boolean())
            .map_or_else(|| id.clone(), |i| json!(i));
        map.insert("id".to_string(), id);
    }
    let mut options = match map.get("options") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(other) => {
            map.insert("options".to_string(), other.clone());
            return finish_note_media(map);
        }
    };
    if matches!(
        options.get("duplicateScopeOptions"),
        None | Some(Value::Null)
    ) {
        options.insert("duplicateScopeOptions".to_string(), json!({}));
    }
    map.insert("options".to_string(), Value::Object(options));
    finish_note_media(map)
}

fn finish_note_media(mut map: serde_json::Map<String, Value>) -> Result<Value, AnkiConnectError> {
    for kind in ["audio", "video", "picture"] {
        let Some(v) = map.get(kind) else { continue };
        if !truthy(v) {
            continue;
        }
        let mut entries = Vec::new();
        for entry in legacy_array(v).as_array().into_iter().flatten() {
            let mut entry = entry.clone();
            if let Some(obj) = entry.as_object_mut() {
                let flag = obj.get("deleteExisting").cloned().unwrap_or(Value::Null);
                obj.insert(
                    "deleteExisting".to_string(),
                    legacy_boolean(&flag, false, "deleteExisting")?,
                );
            }
            entries.push(entry);
        }
        map.insert(kind.to_string(), Value::Array(entries));
    }
    Ok(Value::Object(map))
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Upstream's `Legacy.normalize_params`, for the actions Mata implements: list
/// coercion, id validation and boolean coercion before any handler runs.
fn normalize_params(action: &str, bound: Value) -> Result<Value, AnkiConnectError> {
    let Value::Object(mut p) = bound else {
        return Ok(bound);
    };
    let note_lists = matches!(
        action,
        "addNotes" | "canAddNotes" | "canAddNotesWithErrorDetail"
    );
    for key in ["cards", "notes", "inOrderFields", "cardTemplates"] {
        if let Some(v) = p.get(key)
            && !(action == "notesInfo" && key == "notes" && v.is_null())
        {
            let arr = legacy_array(v);
            p.insert(key.to_string(), arr);
        }
    }
    for key in ["cards", "notes"] {
        if key == "notes" && note_lists {
            continue;
        }
        if let Some(Value::Array(items)) = p.get(key) {
            let ids = items
                .iter()
                .map(legacy_identifier)
                .collect::<Result<Vec<_>, _>>()?;
            p.insert(key.to_string(), Value::Array(ids));
        }
    }
    if let Some(note) = p.get("note")
        && !note.is_object()
        && !note.is_boolean()
        && let Some(i) = crate::types::legacy_integer(note)
    {
        p.insert("note".to_string(), json!(i));
    }
    for (key, default) in [("deleteExisting", true), ("add", true), ("isCloze", false)] {
        if let Some(v) = p.get(key) {
            let b = legacy_boolean(v, default, key)?;
            p.insert(key.to_string(), b);
        }
    }
    if let Some(note) = p.get("note")
        && note.is_object()
    {
        let n = legacy_note(note)?;
        p.insert("note".to_string(), n);
    }
    if note_lists && let Some(Value::Array(notes)) = p.get("notes") {
        let notes = notes
            .iter()
            .map(legacy_note)
            .collect::<Result<Vec<_>, _>>()?;
        p.insert("notes".to_string(), Value::Array(notes));
    }
    Ok(Value::Object(p))
}

fn verify_api_key(
    expected: Option<&str>,
    provided: Option<&Value>,
) -> Result<(), AnkiConnectError> {
    let Some(expected_key) = expected else {
        return Ok(());
    };
    let provided_str = provided.and_then(Value::as_str);
    if provided_str == Some(expected_key) {
        Ok(())
    } else {
        Err(AnkiConnectError::Unauthorized)
    }
}

fn is_trusted_origin(origin: Option<&str>, allowed_origins: &BTreeSet<String>) -> bool {
    let Some(raw) = origin else {
        return true;
    };
    let orig = raw.trim();
    if orig.is_empty() {
        return true;
    }
    if allowed_origins.contains("*") || allowed_origins.contains(orig) {
        return true;
    }

    const TRUSTED_PREFIXES: &[&str] = &[
        "chrome-extension://",
        "moz-extension://",
        "safari-web-extension://",
        "app://",
        "capacitor://",
        "file://",
    ];
    if TRUSTED_PREFIXES
        .iter()
        .any(|prefix| orig.starts_with(prefix))
    {
        return true;
    }

    is_localhost_origin(orig)
}

fn is_localhost_origin(origin: &str) -> bool {
    for prefix in ["http://localhost", "http://127.0.0.1", "http://[::1]"] {
        if let Some(rest) = origin.strip_prefix(prefix) {
            if rest.is_empty() || rest.starts_with('/') {
                return true;
            }
            if let Some(port_and_rest) = rest.strip_prefix(':') {
                let port_digits = port_and_rest.split('/').next().unwrap_or("");
                if !port_digits.is_empty() && port_digits.chars().all(|c| c.is_ascii_digit()) {
                    return true;
                }
            }
        }
    }
    false
}

fn handle_request_permission(origin: Option<&str>, config: &AnkiConnectConfig) -> Value {
    if is_trusted_origin(origin, &config.allowed_origins) {
        json!({
            "permission": "granted",
            // Upstream's spelling, which Yomitan reads.
            "requireApikey": config.api_key.is_some(),
            "version": ANKICONNECT_API_VERSION,
        })
    } else {
        json!({
            "permission": "denied",
        })
    }
}

fn params_map(params: Option<&Value>) -> Result<&serde_json::Map<String, Value>, AnkiConnectError> {
    match params {
        Some(Value::Object(map)) => Ok(map),
        _ => Err(AnkiConnectError::InvalidRequest(
            "missing required parameters object".to_string(),
        )),
    }
}

fn required_string<'a>(params: Option<&'a Value>, key: &str) -> Result<&'a str, AnkiConnectError> {
    let map = params_map(params)?;
    let Some(val) = map.get(key) else {
        return Err(AnkiConnectError::InvalidRequest(format!(
            "missing required parameter '{key}'"
        )));
    };
    val.as_str().ok_or_else(|| {
        AnkiConnectError::InvalidRequest(format!("parameter '{key}' must be a string"))
    })
}

fn optional_string<'a>(
    params: Option<&'a Value>,
    key: &str,
) -> Result<Option<&'a str>, AnkiConnectError> {
    let Some(Value::Object(map)) = params else {
        return Ok(None);
    };
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(AnkiConnectError::InvalidRequest(format!(
            "parameter '{key}' must be a string or null"
        ))),
    }
}

fn handle_deck_names(col: &Collection) -> Result<Value, AnkiConnectError> {
    let names: Vec<String> = col.list_decks()?.into_iter().map(|d| d.name).collect();
    Ok(json!(names))
}

fn handle_deck_names_and_ids(col: &Collection) -> Result<Value, AnkiConnectError> {
    let mut map = BTreeMap::new();
    for deck in col.list_decks()? {
        map.insert(deck.name, deck.id);
    }
    Ok(json!(map))
}

fn handle_create_deck(
    col: &mut Collection,
    clock: &dyn Clock,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let deck_name = required_string(params, "deck")?;
    // Upstream's `decks.create` schema demands a non-empty name (`minLength: 1`); a
    // whitespace-only one is accepted and normalized like any other.
    if deck_name.is_empty() {
        return Err(AnkiConnectError::InvalidRequest(
            "{'name': ''} is not valid under any of the given schemas".to_string(),
        ));
    }
    let deck = col.create_deck(deck_name, clock)?;
    Ok(json!(deck.id))
}

fn handle_model_names(col: &Collection) -> Result<Value, AnkiConnectError> {
    let names: Vec<String> = col.list_notetypes()?.into_iter().map(|n| n.name).collect();
    Ok(json!(names))
}

fn handle_model_names_and_ids(col: &Collection) -> Result<Value, AnkiConnectError> {
    let mut map = BTreeMap::new();
    for nt in col.list_notetypes()? {
        map.insert(nt.name, nt.id);
    }
    Ok(json!(map))
}

fn handle_model_field_names(
    col: &Collection,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let model_name = required_string(params, "modelName")?;
    if model_name.trim().is_empty() {
        return Err(AnkiConnectError::InvalidRequest(
            "parameter 'modelName' cannot be empty".to_string(),
        ));
    }
    let Some(nt) = col.get_notetype_by_name(model_name)? else {
        return Err(AnkiConnectError::NotFound(format!(
            "model was not found: {model_name}"
        )));
    };
    Ok(json!(nt.fields))
}

fn handle_create_model(
    col: &mut Collection,
    clock: &dyn Clock,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let val = params.ok_or_else(|| {
        AnkiConnectError::InvalidRequest("missing required parameters for createModel".to_string())
    })?;
    // Upstream's order: list emptiness, then a name clash, then template parsing.
    for (key, what) in [("inOrderFields", "field"), ("cardTemplates", "card")] {
        if val[key].as_array().is_some_and(Vec::is_empty) {
            return Err(AnkiConnectError::InvalidRequest(format!(
                "Must provide at least one {what} for {key}"
            )));
        }
    }
    if let Some(name) = val["modelName"].as_str()
        && col.get_notetype_by_name(name)?.is_some()
    {
        return Err(AnkiConnectError::InvalidRequest(
            "Model name already exists".to_string(),
        ));
    }
    let input: CreateModelParams = serde_json::from_value(val.clone()).map_err(|err| {
        AnkiConnectError::InvalidRequest(format!("invalid createModel params: {err}"))
    })?;
    if input.model_name.trim().is_empty() {
        return Err(AnkiConnectError::InvalidRequest(
            "modelName cannot be empty".to_string(),
        ));
    }

    let specs: Vec<TemplateSpec> = input
        .card_templates
        .iter()
        .enumerate()
        .map(|(idx, tpl)| TemplateSpec {
            name: tpl
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Card {}", idx + 1)),
            qfmt: tpl.front.clone(),
            afmt: tpl.back.clone(),
        })
        .collect();

    let created = col.create_notetype(&input.model_name, &input.in_order_fields, &specs, clock)?;

    // Upstream builds every model from Basic: Basic's CSS unless `css` is given, and
    // cloze only when `isCloze` says so, whatever the templates contain. The core infers
    // cloze from `{{cloze:}}` templates, so the kind and CSS are set explicitly here.
    let want_css = input
        .css
        .clone()
        .unwrap_or_else(|| NotetypeConfig::default_preset().css);
    let want_kind = i32::from(input.is_cloze.unwrap_or(false));
    let mut all_changes = extract_changes_since_usn(col, -1)?;
    if let Some(mut nt_row) = all_changes
        .notetypes
        .into_iter()
        .find(|n| n.id == created.id)
    {
        let mut cfg = decode_notetype_config(&nt_row.config)?;
        if cfg.css != want_css || cfg.kind != want_kind {
            cfg.css = want_css;
            cfg.kind = want_kind;
            nt_row.config = encode_notetype_config(&cfg);
            all_changes.fields.retain(|f| f.ntid == created.id);
            all_changes.templates.retain(|t| t.ntid == created.id);
            let patch = CollectionChanges {
                notetypes: vec![nt_row],
                fields: all_changes.fields,
                templates: all_changes.templates,
                ..CollectionChanges::default()
            };
            apply_changes(col, &patch)?;
        }
    }

    // Upstream answers with the full legacy notetype dict, as `findModelsById` would.
    let changes = extract_changes_since_usn(col, -1)?;
    let notetype = changes
        .notetypes
        .into_iter()
        .find(|n| n.id == created.id)
        .ok_or_else(|| AnkiConnectError::Storage("created notetype vanished".to_string()))?;
    let mut fields: Vec<_> = changes
        .fields
        .into_iter()
        .filter(|f| f.ntid == created.id)
        .collect();
    fields.sort_by_key(|f| f.ord);
    let mut templates: Vec<_> = changes
        .templates
        .into_iter()
        .filter(|t| t.ntid == created.id)
        .collect();
    templates.sort_by_key(|t| t.ord);
    Ok(notetype_to_schema11(&NotetypeRows {
        notetype,
        fields,
        templates,
    })?)
}

fn handle_model_templates(
    col: &Collection,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let model_name = required_string(params, "modelName")?;
    let Some(nt) = col.get_notetype_by_name(model_name)? else {
        return Err(AnkiConnectError::NotFound(format!(
            "model was not found: {model_name}"
        )));
    };
    let mut map = BTreeMap::new();
    for tpl in nt.templates {
        let mut inner = BTreeMap::new();
        inner.insert("Front".to_string(), tpl.qfmt);
        inner.insert("Back".to_string(), tpl.afmt);
        map.insert(tpl.name, inner);
    }
    Ok(json!(map))
}

fn load_notetype_css_map(col: &Collection) -> Result<BTreeMap<i64, String>, AnkiConnectError> {
    let changes = extract_changes_since_usn(col, -1)?;
    let mut css_map = BTreeMap::new();
    for nt in changes.notetypes {
        let cfg = decode_notetype_config(&nt.config)?;
        css_map.insert(nt.id, cfg.css);
    }
    Ok(css_map)
}

fn handle_model_styling(
    col: &Collection,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let model_name = required_string(params, "modelName")?;
    let Some(nt) = col.get_notetype_by_name(model_name)? else {
        return Err(AnkiConnectError::NotFound(format!(
            "model was not found: {model_name}"
        )));
    };
    let css_map = load_notetype_css_map(col)?;
    let css = css_map
        .get(&nt.id)
        .cloned()
        .unwrap_or_else(|| NotetypeConfig::default_preset().css);
    Ok(json!({ "css": css }))
}

struct ValidatedNoteCandidate {
    deck_id: i64,
    notetype_id: i64,
    ordered_fields: Vec<String>,
    tags: Vec<String>,
    allow_duplicate: bool,
    scope: DuplicateScope,
    staged_media: Vec<crate::media::PreparedMediaWrite>,
}

fn validate_note_candidate(
    ctx: &AnkiConnectContext<'_>,
    note: NoteInput,
    stage_media: bool,
) -> Result<ValidatedNoteCandidate, AnkiConnectError> {
    let (allow_duplicate, scope) = resolve_duplicate_scope(ctx.col, note.options.as_ref())?;

    let Some(deck) = ctx.col.get_deck_by_name(&note.deck_name)? else {
        return Err(AnkiConnectError::NotFound(format!(
            "deck was not found: {}",
            note.deck_name
        )));
    };
    let Some(notetype) = ctx.col.get_notetype_by_name(&note.model_name)? else {
        return Err(AnkiConnectError::NotFound(format!(
            "model was not found: {}",
            note.model_name
        )));
    };

    let mut ordered_fields = prepare_ordered_fields(&notetype, &note.fields)?;

    let staged_media = if stage_media {
        prepare_note_attachments(
            ctx.col,
            ctx.media,
            ctx.fetcher,
            &notetype,
            note.audio,
            note.picture,
            note.video,
            &mut ordered_fields,
        )?
    } else {
        Vec::new()
    };

    validate_first_field_non_empty(&ordered_fields)?;

    let new_note = NewNote {
        deck_id: deck.id,
        notetype_id: notetype.id,
        fields: &ordered_fields,
        tags: &note.tags,
        allow_duplicate,
    };

    match ctx
        .col
        .can_add_note(&new_note, allow_duplicate, scope.clone())?
    {
        Ok(()) => Ok(ValidatedNoteCandidate {
            deck_id: deck.id,
            notetype_id: notetype.id,
            ordered_fields,
            tags: note.tags,
            allow_duplicate,
            scope,
            staged_media,
        }),
        Err(reason) => {
            if reason.contains("empty") {
                Err(AnkiConnectError::EmptyNote(reason))
            } else {
                Err(AnkiConnectError::Duplicate(reason))
            }
        }
    }
}

fn add_single_note_input(
    ctx: &mut AnkiConnectContext<'_>,
    note: NoteInput,
) -> Result<i64, AnkiConnectError> {
    let candidate = validate_note_candidate(ctx, note, true)?;
    apply_note_attachments(ctx.col, ctx.media, ctx.clock, candidate.staged_media)?;

    let new_note = NewNote {
        deck_id: candidate.deck_id,
        notetype_id: candidate.notetype_id,
        fields: &candidate.ordered_fields,
        tags: &candidate.tags,
        allow_duplicate: candidate.allow_duplicate,
    };
    let (created_note, _) =
        ctx.col
            .add_note_with_scope(&new_note, candidate.scope, ctx.clock, ctx.rng)?;
    Ok(created_note.id)
}

/// A note object as upstream's `created_note` reads it: names are checked for presence
/// first, and an empty attachment list (or object) means no attachments.
fn parse_note_input(raw: &Value) -> Result<NoteInput, AnkiConnectError> {
    if let Some(map) = raw.as_object() {
        for (key, label) in [("modelName", "Model"), ("deckName", "Deck")] {
            if !map.contains_key(key) {
                return Err(AnkiConnectError::InvalidRequest(format!(
                    "{label} name is required"
                )));
            }
        }
        let mut map = map.clone();
        for kind in ["audio", "video", "picture"] {
            if map.get(kind).is_some_and(|v| !truthy(v)) {
                map.remove(kind);
            }
        }
        return serde_json::from_value(Value::Object(map)).map_err(|err| {
            AnkiConnectError::InvalidRequest(format!("invalid note payload: {err}"))
        });
    }
    serde_json::from_value(raw.clone())
        .map_err(|err| AnkiConnectError::InvalidRequest(format!("invalid note payload: {err}")))
}

fn handle_add_note(
    ctx: &mut AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let map = params_map(params)?;
    let Some(note_val) = map.get("note") else {
        return Err(AnkiConnectError::InvalidRequest(
            "missing required parameter 'note'".to_string(),
        ));
    };
    let note = parse_note_input(note_val)?;
    let note_id = add_single_note_input(ctx, note)?;
    Ok(json!(note_id))
}

fn extract_notes_array(params: Option<&Value>) -> Result<&Vec<Value>, AnkiConnectError> {
    let map = params_map(params)?;
    let Some(val) = map.get("notes") else {
        return Err(AnkiConnectError::InvalidRequest(
            "missing required parameter 'notes'".to_string(),
        ));
    };
    val.as_array().ok_or_else(|| {
        AnkiConnectError::InvalidRequest("parameter 'notes' must be an array".to_string())
    })
}

fn handle_add_notes(
    ctx: &mut AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let raw_notes = extract_notes_array(params)?;
    let mut results: Vec<Option<i64>> = Vec::with_capacity(raw_notes.len());
    for raw_note in raw_notes {
        let Ok(note) = serde_json::from_value::<NoteInput>(raw_note.clone()) else {
            results.push(None);
            continue;
        };
        match add_single_note_input(ctx, note) {
            Ok(id) => results.push(Some(id)),
            Err(_) => results.push(None),
        }
    }
    Ok(json!(results))
}

fn check_can_add_value(
    ctx: &AnkiConnectContext<'_>,
    raw_note: &Value,
) -> Result<(), AnkiConnectError> {
    let note = parse_note_input(raw_note)?;
    let _ = validate_note_candidate(ctx, note, true)?;
    Ok(())
}

fn handle_can_add_notes(
    ctx: &AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let raw_notes = extract_notes_array(params)?;
    let mut results = Vec::with_capacity(raw_notes.len());
    for raw_note in raw_notes {
        results.push(check_can_add_value(ctx, raw_note).is_ok());
    }
    Ok(json!(results))
}

fn handle_can_add_notes_detail(
    ctx: &AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let raw_notes = extract_notes_array(params)?;
    let mut results = Vec::with_capacity(raw_notes.len());
    for raw_note in raw_notes {
        match check_can_add_value(ctx, raw_note) {
            Ok(()) => results.push(CanAddErrorDetail {
                can_add: true,
                error: None,
            }),
            Err(err) => results.push(CanAddErrorDetail {
                can_add: false,
                error: Some(err.to_string()),
            }),
        }
    }
    Ok(json!(results))
}

fn extract_i64_array(params: Option<&Value>, key: &str) -> Result<Vec<i64>, AnkiConnectError> {
    let map = params_map(params)?;
    let Some(val) = map.get(key) else {
        return Err(AnkiConnectError::InvalidRequest(format!(
            "missing required parameter '{key}'"
        )));
    };
    serde_json::from_value(val.clone()).map_err(|err| {
        AnkiConnectError::InvalidRequest(format!(
            "parameter '{key}' must be an integer array: {err}"
        ))
    })
}

fn handle_delete_notes(
    col: &mut Collection,
    clock: &dyn Clock,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let note_ids = extract_i64_array(params, "notes")?;
    let _ = col.delete_notes(&note_ids, clock)?;
    Ok(Value::Null)
}

fn handle_find_notes(
    col: &Collection,
    clock: &dyn Clock,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    // Upstream answers a missing query with no notes, not with every note.
    let Some(query) = optional_string(params, "query")? else {
        return Ok(json!([]));
    };
    let ids = col.find_notes(query, clock)?;
    Ok(json!(ids))
}

fn handle_find_cards(
    col: &Collection,
    clock: &dyn Clock,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let Some(query) = optional_string(params, "query")? else {
        return Ok(json!([]));
    };
    let ids = col.find_cards(query, clock)?;
    Ok(json!(ids))
}

fn build_fields_info(
    notetype: &NotetypeRecord,
    values: &[String],
) -> BTreeMap<String, FieldInfoDto> {
    let mut fields = BTreeMap::new();
    for (order, name) in notetype.fields.iter().enumerate() {
        let value = values.get(order).cloned().unwrap_or_default();
        fields.insert(name.clone(), FieldInfoDto { value, order });
    }
    fields
}

fn handle_notes_info(
    col: &Collection,
    clock: &dyn Clock,
    profile_name: &str,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let map = params_map(params)?;
    // A query wins over ids, as upstream reads them.
    let note_ids = if let Some(query_val) = map.get("query") {
        let query = query_val.as_str().ok_or_else(|| {
            AnkiConnectError::InvalidRequest("parameter 'query' must be a string".to_string())
        })?;
        col.find_notes(query, clock)?
    } else if let Some(notes_val) = map.get("notes").filter(|v| !v.is_null()) {
        serde_json::from_value::<Vec<i64>>(notes_val.clone()).map_err(|err| {
            AnkiConnectError::InvalidRequest(format!(
                "parameter 'notes' must be an integer array: {err}"
            ))
        })?
    } else {
        return Err(AnkiConnectError::InvalidRequest(
            "Must provide either \"notes\" or a \"query\"".to_string(),
        ));
    };

    if note_ids.is_empty() {
        return Ok(json!([]));
    }

    let mut out = Vec::with_capacity(note_ids.len());
    for note_id in note_ids {
        let Some(note) = col.get_note(note_id)? else {
            out.push(json!({}));
            continue;
        };
        let Some(notetype) = col.get_notetype(note.notetype_id)? else {
            out.push(json!({}));
            continue;
        };
        let cards: Vec<i64> = col
            .list_cards_for_note(note.id)?
            .into_iter()
            .map(|c| c.id)
            .collect();
        let fields = build_fields_info(&notetype, &note.fields);
        let dto = NoteInfoDto {
            note_id: note.id,
            profile: profile_name.to_string(),
            model_name: notetype.name,
            tags: note.tags,
            fields,
            mod_secs: note.mod_secs,
            cards,
        };
        out.push(serde_json::to_value(dto).map_err(|err| {
            AnkiConnectError::Storage(format!("failed to serialize note info: {err}"))
        })?);
    }

    Ok(Value::Array(out))
}

fn handle_cards_info(col: &Collection, params: Option<&Value>) -> Result<Value, AnkiConnectError> {
    let card_ids = extract_i64_array(params, "cards")?;
    if card_ids.is_empty() {
        return Ok(json!([]));
    }

    let css_map = load_notetype_css_map(col)?;
    let default_css = NotetypeConfig::default_preset().css;
    let mut out = Vec::with_capacity(card_ids.len());

    for card_id in card_ids {
        let Some(card) = col.get_card(card_id)? else {
            out.push(json!({}));
            continue;
        };
        let Some(note) = col.get_note(card.note_id)? else {
            out.push(json!({}));
            continue;
        };
        let Some(notetype) = col.get_notetype(note.notetype_id)? else {
            out.push(json!({}));
            continue;
        };
        let deck_name = col
            .get_deck(card.deck_id)?
            .map(|d| d.name)
            .unwrap_or_else(|| "Default".to_string());

        let fields_info = build_fields_info(&notetype, &note.fields);
        // Templates see the original deck of a card in a filtered deck, as upstream.
        let render_deck_id = if card.odid != 0 {
            card.odid
        } else {
            card.deck_id
        };
        let render_deck_name = col.get_deck(render_deck_id)?.map(|d| d.name);

        let template_spec = usize::try_from(card.ord)
            .ok()
            .and_then(|idx| notetype.templates.get(idx))
            .or_else(|| notetype.templates.first());

        let cloze_ordinal = u32::try_from(card.ord.saturating_add(1))
            .ok()
            .filter(|&n| n > 0)
            .or(Some(1));

        let (template_name, question, answer) = match template_spec {
            Some(tpl) => {
                let render_fields = card_field_map(
                    &notetype.fields,
                    &note.fields,
                    &SpecialFields {
                        tags: &note.tags,
                        notetype_name: &notetype.name,
                        deck_name: render_deck_name.as_deref(),
                        template_name: &tpl.name,
                        card_id: card.id,
                        card_flags: card.flags,
                    },
                );
                let q = render_template(
                    &tpl.qfmt,
                    &RenderContext {
                        fields: &render_fields,
                        front_side: None,
                        cloze_ordinal,
                        reveal_cloze: false,
                    },
                )?;
                let a = render_template(
                    &tpl.afmt,
                    &RenderContext {
                        fields: &render_fields,
                        front_side: Some(&q),
                        cloze_ordinal,
                        reveal_cloze: true,
                    },
                )?;
                (tpl.name.clone(), q, a)
            }
            None => (String::new(), String::new(), String::new()),
        };

        let css = css_map
            .get(&notetype.id)
            .cloned()
            .unwrap_or_else(|| default_css.clone());

        let dto = CardInfoDto {
            card_id: card.id,
            note: card.note_id,
            deck_name,
            model_name: notetype.name,
            question,
            answer,
            css,
            ord: card.ord,
            field_order: 0,
            fields: fields_info,
            template: template_name,
            interval: card.ivl,
            factor: card.factor,
            reps: card.reps,
            lapses: card.lapses,
            card_type: card.card_type,
            queue: card.queue,
            due: card.due,
            left: card.left,
            mod_secs: card.mod_secs,
            reviews: card.reps,
            next_reviews: Vec::new(),
        };
        out.push(serde_json::to_value(dto).map_err(|err| {
            AnkiConnectError::Storage(format!("failed to serialize card info: {err}"))
        })?);
    }

    Ok(Value::Array(out))
}

fn handle_update_note_fields(
    ctx: &mut AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let map = params_map(params)?;
    let Some(note_val) = map.get("note") else {
        return Err(AnkiConnectError::InvalidRequest(
            "missing required parameter 'note'".to_string(),
        ));
    };
    let input: UpdateNoteInput = serde_json::from_value(note_val.clone()).map_err(|err| {
        AnkiConnectError::InvalidRequest(format!("invalid updateNoteFields payload: {err}"))
    })?;

    for value in input.fields.values() {
        if value.contains('\x1f') {
            return Err(AnkiConnectError::InvalidRequest(
                "field value cannot contain ASCII unit separator (0x1f)".to_string(),
            ));
        }
    }

    let Some(existing) = ctx.col.get_note(input.id)? else {
        return Err(AnkiConnectError::NotFound(format!(
            "note was not found: {}",
            input.id
        )));
    };
    let Some(notetype) = ctx.col.get_notetype(existing.notetype_id)? else {
        return Err(AnkiConnectError::NotFound(format!(
            "model was not found: {}",
            existing.notetype_id
        )));
    };

    let mut merged = Vec::with_capacity(notetype.fields.len());
    for (idx, field_name) in notetype.fields.iter().enumerate() {
        let base = existing.fields.get(idx).cloned().unwrap_or_default();
        merged.push(input.fields.get(field_name).cloned().unwrap_or(base));
    }

    let staged_media = prepare_note_attachments(
        ctx.col,
        ctx.media,
        ctx.fetcher,
        &notetype,
        input.audio,
        input.picture,
        input.video,
        &mut merged,
    )?;

    apply_note_attachments(ctx.col, ctx.media, ctx.clock, staged_media)?;
    let _ = ctx
        .col
        .update_note_fields(existing.id, &merged, ctx.clock)?;
    Ok(Value::Null)
}

fn handle_add_tags(
    col: &mut Collection,
    clock: &dyn Clock,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let notes = extract_i64_array(params, "notes")?;
    let tags = required_string(params, "tags")?.to_string();
    col.add_tags(&notes, &[tags], clock)?;
    Ok(Value::Null)
}

fn handle_remove_tags(
    col: &mut Collection,
    clock: &dyn Clock,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let notes = extract_i64_array(params, "notes")?;
    let tags = required_string(params, "tags")?.to_string();
    col.remove_tags(&notes, &[tags], clock)?;
    Ok(Value::Null)
}

fn handle_get_tags(col: &Collection) -> Result<Value, AnkiConnectError> {
    let tags = col.list_tags()?;
    Ok(json!(tags))
}

fn handle_store_media_file(
    ctx: &mut AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let map = params_map(params)?;
    let filename = required_string(params, "filename")?;
    let data = optional_string(params, "data")?;
    let path = optional_string(params, "path")?;
    let url = optional_string(params, "url")?;
    let skip_hash = optional_string(params, "skipHash")?;
    let delete_existing = match map.get("deleteExisting") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(AnkiConnectError::InvalidRequest(
                "parameter 'deleteExisting' must be a boolean".to_string(),
            ));
        }
    };

    let stored = store_media_file(
        ctx.col,
        ctx.media,
        ctx.clock,
        ctx.fetcher,
        filename,
        data,
        path,
        url,
        skip_hash,
        delete_existing,
    )?;
    Ok(json!(stored))
}

fn handle_retrieve_media_file(
    media: &dyn MediaStore,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let filename = required_string(params, "filename")?;
    match retrieve_media_file(media, filename)? {
        Some(b64) => Ok(Value::String(b64)),
        None => Ok(Value::Bool(false)),
    }
}

fn handle_delete_media_file(
    ctx: &mut AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let filename = required_string(params, "filename")?;
    delete_media_file(ctx.col, ctx.media, ctx.clock, filename)?;
    Ok(Value::Null)
}

fn handle_get_media_files_names(
    media: &dyn MediaStore,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let pattern = optional_string(params, "pattern")?.unwrap_or("*");
    let names = get_media_files_names(media, pattern)?;
    Ok(json!(names))
}

fn validate_multi_bounds(actions: &[Value], start_depth: usize) -> Result<(), AnkiConnectError> {
    if start_depth > MULTI_DEPTH_MAX {
        return Err(AnkiConnectError::BoundExceeded {
            name: "multi_depth",
            limit: MULTI_DEPTH_MAX,
        });
    }

    let mut stack: Vec<(usize, &Value)> = Vec::with_capacity(actions.len());
    for item in actions.iter().rev() {
        stack.push((start_depth, item));
    }
    let mut total_actions = 0usize;

    while let Some((depth, val)) = stack.pop() {
        total_actions += 1;
        if total_actions > MULTI_ACTIONS_MAX {
            return Err(AnkiConnectError::BoundExceeded {
                name: "multi_actions",
                limit: MULTI_ACTIONS_MAX,
            });
        }
        if depth > MULTI_DEPTH_MAX {
            return Err(AnkiConnectError::BoundExceeded {
                name: "multi_depth",
                limit: MULTI_DEPTH_MAX,
            });
        }

        let Some(obj) = val.as_object() else {
            continue;
        };
        if obj.get("action").and_then(Value::as_str) == Some("multi") {
            let next_depth = depth + 1;
            if next_depth > MULTI_DEPTH_MAX {
                return Err(AnkiConnectError::BoundExceeded {
                    name: "multi_depth",
                    limit: MULTI_DEPTH_MAX,
                });
            }
            if let Some(sub_actions) = obj
                .get("params")
                .and_then(Value::as_object)
                .and_then(|p| p.get("actions"))
                .and_then(Value::as_array)
            {
                for sub in sub_actions.iter().rev() {
                    stack.push((next_depth, sub));
                }
            }
        }
    }

    Ok(())
}

/// Upstream's `validate_multi` preflight: the whole tree must be arrays of request
/// objects before any action runs. Items that fail to resolve get their own error slot.
fn validate_multi_shape(actions: &Value) -> Result<(), AnkiConnectError> {
    let Some(items) = actions.as_array() else {
        return Err(AnkiConnectError::InvalidRequest(
            "multi actions must be an array".to_string(),
        ));
    };
    for item in items {
        if !item.is_object() {
            return Err(AnkiConnectError::InvalidRequest(
                "multi actions must be request objects".to_string(),
            ));
        }
        let Ok(sub) = AnkiConnectRequest::from_multi_item(item) else {
            continue;
        };
        if sub.action == "multi"
            && let Ok(bound) = bind_params("multi", sub.params.as_ref(), true)
        {
            validate_multi_shape(&bound["actions"])?;
        }
    }
    Ok(())
}

fn handle_multi(
    ctx: &mut AnkiConnectContext<'_>,
    params: Option<&Value>,
    origin: Option<&str>,
    current_depth: usize,
) -> Result<Value, AnkiConnectError> {
    let map = params_map(params)?;
    let actions_val = map.get("actions").unwrap_or(&Value::Null);
    if current_depth == 0 {
        validate_multi_shape(actions_val)?;
    }
    let Some(actions) = actions_val.as_array() else {
        return Err(AnkiConnectError::InvalidRequest(
            "multi actions must be an array".to_string(),
        ));
    };

    if current_depth == 0 {
        validate_multi_bounds(actions, 1)?;
    } else if current_depth >= MULTI_DEPTH_MAX {
        return Err(AnkiConnectError::BoundExceeded {
            name: "multi_depth",
            limit: MULTI_DEPTH_MAX,
        });
    }

    let mut responses = Vec::with_capacity(actions.len());
    for raw_action in actions {
        let sub_resp = match AnkiConnectRequest::from_multi_item(raw_action) {
            Ok(sub_req) => {
                let inherited_auth = sub_req.key.is_none();
                AnkiConnectDispatcher::dispatch_inner(
                    ctx,
                    &sub_req,
                    origin,
                    current_depth + 1,
                    inherited_auth,
                )
            }
            Err(err) => AnkiConnectResponse::err(err.to_string()),
        };
        let val = serde_json::to_value(sub_resp).map_err(|err| {
            AnkiConnectError::Storage(format!("failed to serialize multi response: {err}"))
        })?;
        responses.push(val);
    }

    Ok(Value::Array(responses))
}

fn handle_gui_browse(
    ctx: &AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let query = optional_string(params, "query")?;
    let card_ids = match query {
        Some(q) => ctx.col.find_cards(q, ctx.clock)?,
        None => Vec::new(),
    };
    let query = query.unwrap_or("");
    if let Some(hooks) = ctx.gui_hooks {
        hooks.on_gui_browse(query, &card_ids)?;
    }
    Ok(json!(card_ids))
}

fn handle_gui_add_cards(
    ctx: &mut AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let note_id = match params
        .and_then(Value::as_object)
        .and_then(|m| m.get("note"))
    {
        None | Some(Value::Null) => None,
        Some(note_val) => {
            let note: NoteInput = serde_json::from_value(note_val.clone()).map_err(|err| {
                AnkiConnectError::InvalidRequest(format!("invalid guiAddCards note: {err}"))
            })?;
            Some(add_single_note_input(ctx, note)?)
        }
    };
    if let Some(hooks) = ctx.gui_hooks {
        hooks.on_gui_add_cards(note_id)?;
    }
    Ok(match note_id {
        Some(id) => json!(id),
        None => Value::Null,
    })
}

fn handle_sync(ctx: &mut AnkiConnectContext<'_>) -> Result<Value, AnkiConnectError> {
    let Some(trigger) = ctx.sync_trigger else {
        return Err(AnkiConnectError::SyncNotConfigured);
    };
    trigger.trigger_sync(ctx.col, ctx.media, ctx.clock)?;
    Ok(Value::Null)
}

fn handle_api_reflect(params: Option<&Value>) -> Result<Value, AnkiConnectError> {
    let requested_scopes: Vec<String> = match params
        .and_then(Value::as_object)
        .and_then(|m| m.get("scopes"))
    {
        None | Some(Value::Null) => vec!["actions".to_string()],
        Some(val) => serde_json::from_value(val.clone()).map_err(|err| {
            AnkiConnectError::InvalidRequest(format!(
                "parameter 'scopes' must be a string array: {err}"
            ))
        })?,
    };

    let filter_actions: Option<BTreeSet<String>> = match params
        .and_then(Value::as_object)
        .and_then(|m| m.get("actions"))
    {
        None | Some(Value::Null) => None,
        Some(val) => {
            let list: Vec<String> = serde_json::from_value(val.clone()).map_err(|err| {
                AnkiConnectError::InvalidRequest(format!(
                    "parameter 'actions' must be a string array: {err}"
                ))
            })?;
            Some(list.into_iter().collect())
        }
    };

    let include_actions = requested_scopes.iter().any(|s| s == "actions");
    let scopes: Vec<&str> = if include_actions {
        vec!["actions"]
    } else {
        Vec::new()
    };

    let actions: Vec<&str> = if include_actions {
        SUPPORTED_ACTIONS
            .iter()
            .copied()
            .filter(|name| {
                filter_actions
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(*name))
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(json!({
        "scopes": scopes,
        "actions": actions,
    }))
}

fn handle_import_package(
    ctx: &mut AnkiConnectContext<'_>,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let path = required_string(params, "path")?;
    let bytes = ctx.fetcher.read_path(path, PACKAGE_SQLITE_BYTES_MAX)?;
    let _report = import_apkg_bytes(&bytes, ctx.col, ctx.media, ctx.clock)?;
    Ok(Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use mata_core::{DeterministicClock, DeterministicRng, InMemoryMediaStore};
    use serde_json::{Value, json};

    use super::{AnkiConnectConfig, AnkiConnectContext, AnkiConnectDispatcher};
    use crate::media::MockMediaSourceFetcher;

    struct World {
        col: mata_core::Collection,
        media: InMemoryMediaStore,
        clock: DeterministicClock,
        rng: DeterministicRng,
        fetcher: MockMediaSourceFetcher,
        config: AnkiConnectConfig,
    }

    impl World {
        fn new() -> Result<Self, String> {
            let clock = DeterministicClock::new(1_700_000_000_000);
            let mut col =
                mata_core::Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
            col.add_stock_notetypes(&clock).map_err(|e| e.to_string())?;
            Ok(Self {
                col,
                media: InMemoryMediaStore::new(),
                clock,
                rng: DeterministicRng::from_seed(7),
                fetcher: MockMediaSourceFetcher::new(),
                config: AnkiConnectConfig::default(),
            })
        }

        /// The serialized HTTP body for `request`.
        fn call(&mut self, request: Value) -> Result<Value, String> {
            self.clock.advance_ms(1_000);
            let mut ctx = AnkiConnectContext {
                col: &mut self.col,
                media: &mut self.media,
                clock: &self.clock,
                rng: &mut self.rng,
                fetcher: &self.fetcher,
                gui_hooks: None,
                sync_trigger: None,
                config: &self.config,
            };
            let raw = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
            let resp = AnkiConnectDispatcher::dispatch_bytes(&mut ctx, &raw, None);
            serde_json::to_value(resp).map_err(|e| e.to_string())
        }
    }

    fn error(body: &Value) -> &str {
        body["error"].as_str().unwrap_or_default()
    }

    #[test]
    fn version_selects_reply_shape_and_is_never_rejected() -> Result<(), String> {
        let mut w = World::new()?;
        assert_eq!(w.call(json!({"action": "version"}))?, json!(6));
        assert_eq!(
            w.call(json!({"action": "version", "version": "4"}))?,
            json!(6)
        );
        assert_eq!(
            w.call(json!({"action": "version", "version": 99}))?,
            json!({"result": 6, "error": null})
        );
        assert_eq!(
            error(&w.call(json!({"action": "version", "version": true}))?),
            "version must be an integer."
        );
        Ok(())
    }

    #[test]
    fn envelope_errors_match_upstream() -> Result<(), String> {
        let mut w = World::new()?;
        assert_eq!(
            error(&w.call(json!([1]))?),
            "Legacy requests must be objects."
        );
        assert_eq!(
            error(&w.call(json!({"action": "deckNames", "version": 6, "params": 3}))?),
            "params must be an object."
        );
        assert_eq!(
            error(&w.call(json!({"action": "fooBar", "version": 6}))?),
            "unsupported action"
        );
        assert_eq!(
            w.call(json!({"action": "deckNames", "version": 6, "params": []}))?,
            json!({"result": ["Default"], "error": null})
        );
        Ok(())
    }

    #[test]
    fn params_bind_like_upstream_signatures() -> Result<(), String> {
        let mut w = World::new()?;
        assert_eq!(
            error(&w.call(json!({"action": "createDeck", "version": 6, "params": {"name": "x"}}))?),
            "AnkiConnect.createDeck() missing 1 required positional argument: 'deck'"
        );
        assert_eq!(
            error(&w.call(json!({"action": "createModel", "version": 6}))?),
            "AnkiConnect.createModel() missing 3 required positional arguments: 'modelName', \
             'inOrderFields', and 'cardTemplates'"
        );
        assert_eq!(
            error(&w.call(
                json!({"action": "deleteNotes", "version": 6, "params": {"notes": ["x"]}})
            )?),
            "Expected a positive signed 64-bit decimal ID."
        );
        Ok(())
    }

    #[test]
    fn multi_items_default_to_the_bare_legacy_shape() -> Result<(), String> {
        let mut w = World::new()?;
        let body = w.call(
            json!({"action": "multi", "version": 6, "params": {"actions": [
                {"action": "version"},
                {"action": "version", "version": 6},
                {"action": 5},
                {"action": "requestPermission"},
            ]}}),
        )?;
        let r = &body["result"];
        assert_eq!(r[0], json!(6));
        assert_eq!(r[1], json!({"result": 6, "error": null}));
        assert_eq!(error(&r[2]), "unsupported action");
        assert!(error(&r[3]).contains("missing 2 required positional arguments"));
        assert_eq!(
            error(&w.call(json!({"action": "multi", "version": 6, "params": {"actions": [1]}}))?),
            "multi actions must be request objects"
        );
        Ok(())
    }

    #[test]
    fn permission_media_and_queries_match_upstream() -> Result<(), String> {
        let mut w = World::new()?;
        let perm = w.call(json!({"action": "requestPermission", "version": 6}))?;
        assert_eq!(perm["result"]["requireApikey"], json!(false));
        let stored = w.call(json!({"action": "storeMediaFile", "version": 6,
            "params": {"filename": "../a<b>.mp3", "data": "aGk="}}))?;
        assert_eq!(stored["result"], json!("ab.mp3"));
        assert_eq!(
            w.call(json!({"action": "findNotes", "version": 6}))?["result"],
            json!([])
        );
        assert_eq!(
            error(&w.call(json!({"action": "notesInfo", "version": 6}))?),
            "Must provide either \"notes\" or a \"query\""
        );
        let detail = w.call(json!({"action": "canAddNotesWithErrorDetail", "version": 6,
            "params": {"notes": [{"deckName": "Default", "modelName": "Basic",
                "fields": {"Front": "f", "Back": "b"}}]}}))?;
        assert_eq!(detail["result"], json!([{"canAdd": true}]));
        assert_eq!(
            error(&w.call(json!({"action": "addNote", "version": 6,
                "params": {"note": {"deckName": "Default", "fields": {}}}}))?),
            "Model name is required"
        );
        Ok(())
    }

    #[test]
    fn create_model_answers_the_full_model_and_rejects_clashes_first() -> Result<(), String> {
        let mut w = World::new()?;
        let req = json!({"action": "createModel", "version": 6, "params": {
            "modelName": "M", "inOrderFields": ["A"],
            "cardTemplates": [{"Name": "C", "Front": "{{A}}", "Back": "{{A}}"}]}});
        let created = w.call(req.clone())?;
        assert_eq!(created["result"]["name"], json!("M"));
        assert!(created["result"]["latexPre"].is_string());
        assert!(created["result"]["flds"][0]["font"].is_string());
        let mut clash = req;
        clash["params"]["cardTemplates"] = json!([{"Front": "{{A}}"}]);
        assert_eq!(error(&w.call(clash)?), "Model name already exists");
        Ok(())
    }

    #[test]
    fn create_model_kind_follows_is_cloze_and_empty_deck_names_fail() -> Result<(), String> {
        let mut w = World::new()?;
        let model = |name: &str, cloze: bool| {
            json!({"action": "createModel", "version": 6, "params": {
                "modelName": name, "inOrderFields": ["Text"], "isCloze": cloze,
                "cardTemplates": [{"Front": "{{cloze:Text}}", "Back": "{{cloze:Text}}"}]}})
        };
        let plain = w.call(model("NoFlag", false))?;
        let cloze = w.call(model("Flag", true))?;
        assert_eq!(plain["result"]["type"], json!(0));
        assert_eq!(cloze["result"]["type"], json!(1));
        assert_eq!(plain["result"]["css"], cloze["result"]["css"]);
        assert!(
            !plain["result"]["css"]
                .as_str()
                .unwrap_or_default()
                .contains(".cloze")
        );
        assert_eq!(
            error(&w.call(json!({"action": "createDeck", "version": 6, "params": {"deck": ""}}))?),
            "{'name': ''} is not valid under any of the given schemas"
        );
        Ok(())
    }

    #[test]
    fn media_writes_are_indexed_and_case_collisions_refused() -> Result<(), String> {
        use mata_core::MediaStore;
        let mut w = World::new()?;
        let store = |name: &str, data: &str, delete_existing: bool| {
            json!({"action": "storeMediaFile", "version": 6,
                "params": {"filename": name, "data": data, "deleteExisting": delete_existing}})
        };
        assert_eq!(
            w.call(store("dog.png", "aGk=", true))?["result"],
            json!("dog.png")
        );
        let entry = w.col.media_entry("dog.png").map_err(|e| e.to_string())?;
        assert_eq!(entry.map(|e| e.sha1), Some(mata_core::media_sha1(b"hi")));

        let refused = w.call(store("Dog.png", "aGk=", true))?;
        assert_eq!(
            error(&refused),
            "media file name \"Dog.png\" differs from existing \"dog.png\" only by letter case or Unicode normalization"
        );
        assert!(
            w.media
                .get_media("Dog.png")
                .map_err(|e| e.to_string())?
                .is_none()
        );
        // Without deleteExisting a taken spelling moves to a free name, as a taken name does.
        assert_eq!(
            w.call(store("Dog.png", "aGk=", false))?["result"],
            json!("Dog_1.png")
        );

        // The same name within one note is one file too.
        let add = w.call(json!({"action": "addNote", "version": 6, "params": {"note": {
            "deckName": "Default", "modelName": "Basic", "fields": {"Front": "f", "Back": "b"},
            "audio": [{"filename": "a.mp3", "data": "aGk=", "fields": ["Back"], "deleteExisting": true},
                      {"filename": "A.mp3", "data": "aGk=", "fields": ["Back"], "deleteExisting": true}]}}}))?;
        assert_eq!(
            error(&add),
            "media file name \"A.mp3\" differs from existing \"a.mp3\" only by letter case or Unicode normalization"
        );
        assert!(
            w.media
                .get_media("a.mp3")
                .map_err(|e| e.to_string())?
                .is_none(),
            "nothing written"
        );

        assert_eq!(
            w.call(json!({"action": "deleteMediaFile", "version": 6,
            "params": {"filename": "dog.png"}}))?["result"],
            json!(null)
        );
        let entry = w.col.media_entry("dog.png").map_err(|e| e.to_string())?;
        assert_eq!(entry.map(|e| e.deleted), Some(true));
        // A deleted name frees its spelling.
        assert_eq!(
            w.call(store("DOG.png", "aGk=", true))?["result"],
            json!("DOG.png")
        );
        Ok(())
    }
}
