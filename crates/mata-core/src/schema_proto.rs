use prost::Message;

use crate::collection::TemplateSpec;
use crate::error::{MataError, MataResult};

#[derive(Clone, PartialEq, Message)]
pub struct NotetypeConfig {
    #[prost(int32, tag = "1")]
    pub kind: i32,
    #[prost(uint32, tag = "2")]
    pub sort_field_idx: u32,
    #[prost(string, tag = "3")]
    pub css: String,
    #[prost(string, tag = "4")]
    pub latex_pre: String,
    #[prost(string, tag = "5")]
    pub latex_post: String,
    #[prost(bool, tag = "6")]
    pub latex_svg: bool,
    #[prost(bytes = "vec", repeated, tag = "7")]
    pub reqs: Vec<Vec<u8>>,
}

impl NotetypeConfig {
    pub fn default_preset() -> Self {
        Self {
            kind: 0,
            sort_field_idx: 0,
            css: ".card {\n font-family: arial;\n font-size: 20px;\n text-align: center;\n color: black;\n background-color: white;\n}\n".to_string(),
            latex_pre: "\\documentclass[12pt]{article}\n\\special{papersize=3in,5in}\n\\usepackage[utf8]{inputenc}\n\\usepackage{amssymb,amsmath}\n\\pagestyle{empty}\n\\setlength{\\parindent}{0in}\n\\begin{document}\n".to_string(),
            latex_post: "\\end{document}".to_string(),
            latex_svg: false,
            reqs: Vec::new(),
        }
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct FieldConfig {
    #[prost(bool, tag = "1")]
    pub sticky: bool,
    #[prost(bool, tag = "2")]
    pub rtl: bool,
    #[prost(string, tag = "3")]
    pub font_name: String,
    #[prost(uint32, tag = "4")]
    pub font_size: u32,
    #[prost(string, tag = "5")]
    pub description: String,
    #[prost(bool, tag = "6")]
    pub plain_text: bool,
    #[prost(bool, tag = "7")]
    pub collapsed: bool,
    #[prost(bool, tag = "8")]
    pub exclude_from_search: bool,
}

impl FieldConfig {
    pub fn default_preset() -> Self {
        Self {
            sticky: false,
            rtl: false,
            font_name: "Arial".to_string(),
            font_size: 20,
            description: String::new(),
            plain_text: false,
            collapsed: false,
            exclude_from_search: false,
        }
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct TemplateConfig {
    #[prost(string, tag = "1")]
    pub q_format: String,
    #[prost(string, tag = "2")]
    pub a_format: String,
    #[prost(string, tag = "3")]
    pub q_format_browser: String,
    #[prost(string, tag = "4")]
    pub a_format_browser: String,
    #[prost(int64, tag = "5")]
    pub target_deck_id: i64,
    #[prost(string, tag = "6")]
    pub browser_font_name: String,
    #[prost(uint32, tag = "7")]
    pub browser_font_size: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct DeckCommon {
    #[prost(bool, tag = "1")]
    pub study_collapsed: bool,
    #[prost(bool, tag = "2")]
    pub browser_collapsed: bool,
    #[prost(int64, tag = "3")]
    pub last_deck_id: i64,
    #[prost(string, tag = "4")]
    pub description: String,
    #[prost(bool, tag = "5")]
    pub markdown_description: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct NormalDeck {
    #[prost(int64, tag = "1")]
    pub config_id: i64,
    #[prost(uint32, tag = "2")]
    pub extend_new: u32,
    #[prost(uint32, tag = "3")]
    pub extend_review: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct FilteredDeck {
    #[prost(bool, tag = "1")]
    pub reschedule: bool,
    #[prost(float, repeated, tag = "2")]
    pub delays: Vec<f32>,
}

pub mod deck_kind {
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Kind {
        #[prost(message, tag = "1")]
        Normal(super::NormalDeck),
        #[prost(message, tag = "2")]
        Filtered(super::FilteredDeck),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct DeckKind {
    #[prost(oneof = "deck_kind::Kind", tags = "1, 2")]
    pub kind: Option<deck_kind::Kind>,
}

#[derive(Clone, PartialEq, Message)]
pub struct DeckConfigProto {
    #[prost(uint32, tag = "1")]
    pub new_per_day: u32,
    #[prost(uint32, tag = "2")]
    pub reviews_per_day: u32,
    #[prost(float, repeated, tag = "3")]
    pub learn_steps: Vec<f32>,
    #[prost(float, repeated, tag = "4")]
    pub relearn_steps: Vec<f32>,
    #[prost(uint32, tag = "5")]
    pub max_taken: u32,
    #[prost(bool, tag = "6")]
    pub autoplay: bool,
    #[prost(bool, tag = "7")]
    pub replayq: bool,
    #[prost(uint32, tag = "8")]
    pub timer: u32,
    #[prost(float, tag = "9")]
    pub initial_factor: f32,
    #[prost(float, tag = "10")]
    pub hard_multiplier: f32,
    #[prost(float, tag = "11")]
    pub easy_multiplier: f32,
    #[prost(float, tag = "12")]
    pub lapse_multiplier: f32,
    #[prost(uint32, tag = "13")]
    pub lapse_min_interval: u32,
    #[prost(uint32, tag = "14")]
    pub leech_threshold: u32,
}

impl DeckConfigProto {
    pub fn default_preset() -> Self {
        Self {
            new_per_day: 20,
            reviews_per_day: 200,
            learn_steps: vec![1.0, 10.0],
            relearn_steps: vec![10.0],
            max_taken: 60,
            autoplay: true,
            replayq: true,
            timer: 0,
            initial_factor: 2.5,
            hard_multiplier: 1.2,
            easy_multiplier: 1.3,
            lapse_multiplier: 0.0,
            lapse_min_interval: 1,
            leech_threshold: 8,
        }
    }
}

pub mod config_val {
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Val {
        #[prost(string, tag = "1")]
        StringVal(String),
        #[prost(int64, tag = "2")]
        IntVal(i64),
        #[prost(bool, tag = "3")]
        BoolVal(bool),
        #[prost(bytes, tag = "4")]
        BytesVal(Vec<u8>),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct ConfigVal {
    #[prost(oneof = "config_val::Val", tags = "1, 2, 3, 4")]
    pub val: Option<config_val::Val>,
}

pub fn encode_notetype_config(cfg: &NotetypeConfig) -> Vec<u8> {
    cfg.encode_to_vec()
}

pub fn decode_notetype_config(blob: &[u8]) -> MataResult<NotetypeConfig> {
    if blob.is_empty() {
        return Ok(NotetypeConfig::default_preset());
    }
    NotetypeConfig::decode(blob)
        .map_err(|err| MataError::InvalidInput(format!("invalid notetype config protobuf: {err}")))
}

pub fn encode_field_config(cfg: &FieldConfig) -> Vec<u8> {
    cfg.encode_to_vec()
}

pub fn decode_field_config(blob: &[u8]) -> MataResult<FieldConfig> {
    if blob.is_empty() {
        return Ok(FieldConfig::default_preset());
    }
    FieldConfig::decode(blob)
        .map_err(|err| MataError::InvalidInput(format!("invalid field config protobuf: {err}")))
}

pub fn encode_template_config(cfg: &TemplateConfig) -> Vec<u8> {
    cfg.encode_to_vec()
}

pub fn encode_template_spec(spec: &TemplateSpec) -> Vec<u8> {
    let cfg = TemplateConfig {
        q_format: spec.qfmt.clone(),
        a_format: spec.afmt.clone(),
        q_format_browser: String::new(),
        a_format_browser: String::new(),
        target_deck_id: 0,
        browser_font_name: String::new(),
        browser_font_size: 0,
    };
    cfg.encode_to_vec()
}

pub fn decode_template_config(name: &str, blob: &[u8]) -> MataResult<(TemplateConfig, TemplateSpec)> {
    if blob.is_empty() {
        let cfg = TemplateConfig::default();
        let spec = TemplateSpec {
            name: name.to_string(),
            qfmt: String::new(),
            afmt: String::new(),
        };
        return Ok((cfg, spec));
    }
    if blob.first() == Some(&b'{') {
        let spec: TemplateSpec = serde_json::from_slice(blob)?;
        let cfg = TemplateConfig {
            q_format: spec.qfmt.clone(),
            a_format: spec.afmt.clone(),
            ..TemplateConfig::default()
        };
        return Ok((cfg, spec));
    }
    let cfg = TemplateConfig::decode(blob)
        .map_err(|err| MataError::InvalidInput(format!("invalid template config protobuf: {err}")))?;
    let spec = TemplateSpec {
        name: name.to_string(),
        qfmt: cfg.q_format.clone(),
        afmt: cfg.a_format.clone(),
    };
    Ok((cfg, spec))
}

pub fn encode_deck_common(common: &DeckCommon) -> Vec<u8> {
    common.encode_to_vec()
}

pub fn decode_deck_common(blob: &[u8]) -> MataResult<DeckCommon> {
    if blob.is_empty() {
        return Ok(DeckCommon::default());
    }
    DeckCommon::decode(blob)
        .map_err(|err| MataError::InvalidInput(format!("invalid deck common protobuf: {err}")))
}

pub fn encode_deck_kind(kind: &DeckKind) -> Vec<u8> {
    kind.encode_to_vec()
}

pub fn decode_deck_kind(blob: &[u8]) -> MataResult<DeckKind> {
    if blob.is_empty() {
        return Ok(DeckKind {
            kind: Some(deck_kind::Kind::Normal(NormalDeck {
                config_id: 1,
                extend_new: 0,
                extend_review: 0,
            })),
        });
    }
    DeckKind::decode(blob)
        .map_err(|err| MataError::InvalidInput(format!("invalid deck kind protobuf: {err}")))
}

pub fn encode_deck_config(cfg: &DeckConfigProto) -> Vec<u8> {
    cfg.encode_to_vec()
}

pub fn decode_deck_config(blob: &[u8]) -> MataResult<DeckConfigProto> {
    if blob.is_empty() {
        return Ok(DeckConfigProto::default_preset());
    }
    DeckConfigProto::decode(blob)
        .map_err(|err| MataError::InvalidInput(format!("invalid deck_config protobuf: {err}")))
}

pub fn encode_config_val(val: &ConfigVal) -> Vec<u8> {
    val.encode_to_vec()
}

pub fn decode_config_val(blob: &[u8]) -> MataResult<ConfigVal> {
    if blob.is_empty() {
        return Ok(ConfigVal::default());
    }
    ConfigVal::decode(blob)
        .map_err(|err| MataError::InvalidInput(format!("invalid config val protobuf: {err}")))
}

pub fn default_notetype_config_bytes(is_cloze: bool) -> Vec<u8> {
    let cfg = NotetypeConfig {
        kind: i32::from(is_cloze),
        ..NotetypeConfig::default_preset()
    };
    encode_notetype_config(&cfg)
}

pub fn default_field_config_bytes() -> Vec<u8> {
    encode_field_config(&FieldConfig::default_preset())
}

pub fn default_deck_common_bytes() -> Vec<u8> {
    encode_deck_common(&DeckCommon::default())
}

pub fn default_deck_kind_bytes(config_id: i64) -> Vec<u8> {
    encode_deck_kind(&DeckKind {
        kind: Some(deck_kind::Kind::Normal(NormalDeck {
            config_id,
            extend_new: 0,
            extend_review: 0,
        })),
    })
}

pub fn default_deck_config_bytes() -> Vec<u8> {
    encode_deck_config(&DeckConfigProto::default_preset())
}
