use std::collections::{BTreeMap, BTreeSet};

use mata_core::schema_proto::{NotetypeConfig, decode_notetype_config, encode_notetype_config};
use mata_core::sync_support::{CollectionChanges, apply_changes, extract_changes_since_usn};
use mata_core::{
    Clock, Collection, DuplicateScope, MediaStore, NewNote, NotetypeRecord,
    PACKAGE_SQLITE_BYTES_MAX, RenderContext, Rng, TemplateSpec, import_apkg_bytes, render_template,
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
use crate::{ANKICONNECT_API_VERSION, ANKICONNECT_MIN_VERSION, MULTI_ACTIONS_MAX, MULTI_DEPTH_MAX};

const SUPPORTED_ACTIONS: &[&str] = &[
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
        let req = match AnkiConnectRequest::from_value(&value, None) {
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
            Ok(result) => AnkiConnectResponse::ok(result),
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
        validate_request_envelope(req)?;

        if !inherited_auth && req.action != "version" && req.action != "requestPermission" {
            verify_api_key(ctx.config.api_key.as_deref(), req.key.as_ref())?;
        }

        let params = req.params.as_ref();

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
            "storeMediaFile" => handle_store_media_file(ctx.media, ctx.fetcher, params),
            "retrieveMediaFile" => handle_retrieve_media_file(ctx.media, params),
            "deleteMediaFile" => handle_delete_media_file(ctx.media, params),
            "getMediaFilesNames" => handle_get_media_files_names(ctx.media, params),
            "multi" => handle_multi(ctx, req.version, params, origin, multi_depth),
            "guiBrowse" => handle_gui_browse(ctx, params),
            "guiAddCards" => handle_gui_add_cards(ctx, params),
            "sync" => handle_sync(ctx),
            "apiReflect" => handle_api_reflect(params),
            "getProfiles" => Ok(json!([ctx.config.profile_name])),
            "importPackage" => handle_import_package(ctx, params),
            other => Err(AnkiConnectError::InvalidRequest(format!(
                "unsupported action: {other}"
            ))),
        }
    }
}

fn validate_request_envelope(req: &AnkiConnectRequest) -> Result<(), AnkiConnectError> {
    if req.action.trim().is_empty() {
        return Err(AnkiConnectError::InvalidRequest(
            "field 'action' cannot be empty".to_string(),
        ));
    }
    if !(ANKICONNECT_MIN_VERSION..=ANKICONNECT_API_VERSION).contains(&req.version) {
        return Err(AnkiConnectError::UnsupportedVersion(req.version));
    }
    match &req.key {
        None | Some(Value::Null) | Some(Value::String(_)) => {}
        Some(_) => {
            return Err(AnkiConnectError::InvalidRequest(
                "field 'key' must be a string or null".to_string(),
            ));
        }
    }
    match &req.params {
        None | Some(Value::Null) | Some(Value::Object(_)) => {}
        Some(_) => {
            return Err(AnkiConnectError::InvalidRequest(
                "field 'params' must be an object or null".to_string(),
            ));
        }
    }
    Ok(())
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
            "requireApiKey": config.api_key.is_some(),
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
    let input: CreateModelParams = serde_json::from_value(val.clone()).map_err(|err| {
        AnkiConnectError::InvalidRequest(format!("invalid createModel params: {err}"))
    })?;

    if input.model_name.trim().is_empty() {
        return Err(AnkiConnectError::InvalidRequest(
            "modelName cannot be empty".to_string(),
        ));
    }
    if col.get_notetype_by_name(&input.model_name)?.is_some() {
        return Err(AnkiConnectError::InvalidRequest(format!(
            "model name already exists: {}",
            input.model_name
        )));
    }
    if input.in_order_fields.is_empty() {
        return Err(AnkiConnectError::InvalidRequest(
            "inOrderFields cannot be empty".to_string(),
        ));
    }
    if input.card_templates.is_empty() {
        return Err(AnkiConnectError::InvalidRequest(
            "cardTemplates cannot be empty".to_string(),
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

    let custom_css = input.css.clone();
    let force_cloze = input.is_cloze.unwrap_or(false);
    if custom_css.is_some() || force_cloze {
        let mut all_changes = extract_changes_since_usn(col, -1)?;
        if let Some(mut nt_row) = all_changes
            .notetypes
            .into_iter()
            .find(|n| n.id == created.id)
        {
            let mut cfg = decode_notetype_config(&nt_row.config)?;
            if let Some(css) = &custom_css {
                cfg.css = css.clone();
            }
            if force_cloze {
                cfg.kind = 1;
            }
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

    let effective_css = custom_css.unwrap_or_else(|| NotetypeConfig::default_preset().css);
    let flds_json: Vec<Value> = created
        .fields
        .iter()
        .enumerate()
        .map(|(ord, name)| json!({"name": name, "ord": ord}))
        .collect();
    let tmpls_json: Vec<Value> = created
        .templates
        .iter()
        .enumerate()
        .map(|(ord, tpl)| {
            json!({
                "name": tpl.name,
                "ord": ord,
                "qfmt": tpl.qfmt,
                "afmt": tpl.afmt,
            })
        })
        .collect();

    Ok(json!({
        "id": created.id,
        "name": created.name,
        "css": effective_css,
        "flds": flds_json,
        "tmpls": tmpls_json,
    }))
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
    apply_note_attachments(ctx.media, candidate.staged_media)?;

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
    let note: NoteInput = serde_json::from_value(note_val.clone())
        .map_err(|err| AnkiConnectError::InvalidRequest(format!("invalid note payload: {err}")))?;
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
    let note: NoteInput = serde_json::from_value(raw_note.clone())
        .map_err(|err| AnkiConnectError::InvalidRequest(format!("invalid note payload: {err}")))?;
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
    let query = optional_string(params, "query")?.unwrap_or("");
    let ids = col.find_notes(query, clock)?;
    Ok(json!(ids))
}

fn handle_find_cards(
    col: &Collection,
    clock: &dyn Clock,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let query = optional_string(params, "query")?.unwrap_or("");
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
    let note_ids = if let Some(notes_val) = map.get("notes") {
        serde_json::from_value::<Vec<i64>>(notes_val.clone()).map_err(|err| {
            AnkiConnectError::InvalidRequest(format!(
                "parameter 'notes' must be an integer array: {err}"
            ))
        })?
    } else if let Some(query_val) = map.get("query") {
        let query = query_val.as_str().ok_or_else(|| {
            AnkiConnectError::InvalidRequest("parameter 'query' must be a string".to_string())
        })?;
        col.find_notes(query, clock)?
    } else {
        return Err(AnkiConnectError::InvalidRequest(
            "missing required parameter 'notes'".to_string(),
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
        let mut render_fields = BTreeMap::new();
        for (idx, name) in notetype.fields.iter().enumerate() {
            render_fields.insert(
                name.clone(),
                note.fields.get(idx).cloned().unwrap_or_default(),
            );
        }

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
        ctx.media,
        ctx.fetcher,
        &notetype,
        input.audio,
        input.picture,
        input.video,
        &mut merged,
    )?;

    apply_note_attachments(ctx.media, staged_media)?;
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
    media: &mut dyn MediaStore,
    fetcher: &dyn MediaSourceFetcher,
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
        media,
        fetcher,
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
    media: &mut dyn MediaStore,
    params: Option<&Value>,
) -> Result<Value, AnkiConnectError> {
    let filename = required_string(params, "filename")?;
    delete_media_file(media, filename)?;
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

fn handle_multi(
    ctx: &mut AnkiConnectContext<'_>,
    outer_version: u32,
    params: Option<&Value>,
    origin: Option<&str>,
    current_depth: usize,
) -> Result<Value, AnkiConnectError> {
    let map = params_map(params)?;
    let Some(actions_val) = map.get("actions") else {
        return Err(AnkiConnectError::InvalidRequest(
            "missing required parameter 'actions'".to_string(),
        ));
    };
    let Some(actions) = actions_val.as_array() else {
        return Err(AnkiConnectError::InvalidRequest(
            "parameter 'actions' must be an array".to_string(),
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
        let sub_resp = match AnkiConnectRequest::from_value(raw_action, Some(outer_version)) {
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
    let query = optional_string(params, "query")?.unwrap_or("");
    let card_ids = ctx.col.find_cards(query, ctx.clock)?;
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
