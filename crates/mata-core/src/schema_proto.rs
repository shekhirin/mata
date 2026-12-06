//! Protobuf payloads stored in Schema v18 BLOB columns.
//!
//! Field numbers, types and defaults mirror upstream Anki's `notetypes.proto`,
//! `decks.proto` and `deck_config.proto` exactly: official clients read these
//! bytes after a full sync, so any divergence silently corrupts their view of
//! the collection. `other` (tag 255) carries legacy schema-11 JSON keys that
//! have no protobuf field, so they survive a round trip through Schema v18.

use prost::Message;

use crate::collection::TemplateSpec;
use crate::error::{MataError, MataResult};

/// Upstream `styling.css`, the CSS of every new notetype.
pub const DEFAULT_CSS: &str = ".card {\n    font-family: arial;\n    font-size: 20px;\n    line-height: 1.5;\n    text-align: center;\n    color: black;\n    background-color: white;\n}\n";
/// Upstream `cloze_styling.css`, appended to the CSS of cloze notetypes.
pub const DEFAULT_CLOZE_CSS: &str = ".cloze {\n    font-weight: bold;\n    color: blue;\n}\n.nightMode .cloze {\n    color: lightblue;\n}\n";
/// Upstream `header.tex`.
pub const DEFAULT_LATEX_HEADER: &str = "\\documentclass[12pt]{article}\n\\special{papersize=3in,5in}\n\\usepackage[utf8]{inputenc}\n\\usepackage{amssymb,amsmath}\n\\pagestyle{empty}\n\\setlength{\\parindent}{0in}\n\\begin{document}\n";
pub const DEFAULT_LATEX_FOOTER: &str = "\\end{document}";

pub const NOTETYPE_KIND_NORMAL: i32 = 0;
pub const NOTETYPE_KIND_CLOZE: i32 = 1;

/// `StockNotetype.OriginalStockKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum OriginalStockKind {
    Unknown = 0,
    Basic = 1,
    BasicAndReversed = 2,
    BasicOptionalReversed = 3,
    BasicTyping = 4,
    Cloze = 5,
    ImageOcclusion = 6,
}

/// `Notetype.Config.CardRequirement`.
#[derive(Clone, PartialEq, Message)]
pub struct CardRequirement {
    #[prost(uint32, tag = "1")]
    pub card_ord: u32,
    /// 0 = none, 1 = any, 2 = all.
    #[prost(int32, tag = "2")]
    pub kind: i32,
    #[prost(uint32, repeated, tag = "3")]
    pub field_ords: Vec<u32>,
}

pub const CARD_REQUIREMENT_NONE: i32 = 0;
pub const CARD_REQUIREMENT_ANY: i32 = 1;
pub const CARD_REQUIREMENT_ALL: i32 = 2;

/// `Notetype.Config` (`notetypes.config`).
#[derive(Clone, PartialEq, Message)]
pub struct NotetypeConfig {
    #[prost(int32, tag = "1")]
    pub kind: i32,
    #[prost(uint32, tag = "2")]
    pub sort_field_idx: u32,
    #[prost(string, tag = "3")]
    pub css: String,
    #[prost(int64, tag = "4")]
    pub target_deck_id_unused: i64,
    #[prost(string, tag = "5")]
    pub latex_pre: String,
    #[prost(string, tag = "6")]
    pub latex_post: String,
    #[prost(bool, tag = "7")]
    pub latex_svg: bool,
    #[prost(message, repeated, tag = "8")]
    pub reqs: Vec<CardRequirement>,
    #[prost(int32, tag = "9")]
    pub original_stock_kind: i32,
    #[prost(int64, optional, tag = "10")]
    pub original_id: Option<i64>,
    #[prost(bytes = "vec", tag = "255")]
    pub other: Vec<u8>,
}

impl NotetypeConfig {
    /// Upstream `Notetype::new_config()`.
    pub fn default_preset() -> Self {
        Self {
            css: DEFAULT_CSS.to_string(),
            latex_pre: DEFAULT_LATEX_HEADER.to_string(),
            latex_post: DEFAULT_LATEX_FOOTER.to_string(),
            ..Self::default()
        }
    }

    /// Upstream `Notetype::new_cloze_config()`.
    pub fn cloze_preset() -> Self {
        let mut cfg = Self::default_preset();
        cfg.css.push_str(DEFAULT_CLOZE_CSS);
        cfg.kind = NOTETYPE_KIND_CLOZE;
        cfg
    }

    pub fn is_cloze(&self) -> bool {
        self.kind == NOTETYPE_KIND_CLOZE
    }
}

/// `Notetype.Field.Config` (`fields.config`).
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
    #[prost(int64, optional, tag = "9")]
    pub id: Option<i64>,
    #[prost(uint32, optional, tag = "10")]
    pub tag: Option<u32>,
    #[prost(bool, tag = "11")]
    pub prevent_deletion: bool,
    #[prost(bytes = "vec", tag = "255")]
    pub other: Vec<u8>,
}

impl FieldConfig {
    /// Upstream `NoteField::new()`, minus the random `id`, which callers assign
    /// from their injected `Rng` to stay deterministic.
    pub fn default_preset() -> Self {
        Self {
            font_name: "Arial".to_string(),
            font_size: 20,
            ..Self::default()
        }
    }
}

/// `Notetype.Template.Config` (`templates.config`).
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
    #[prost(int64, optional, tag = "8")]
    pub id: Option<i64>,
    #[prost(bytes = "vec", tag = "255")]
    pub other: Vec<u8>,
}

/// `Deck.Common` (`decks.common`).
#[derive(Clone, PartialEq, Message)]
pub struct DeckCommon {
    #[prost(bool, tag = "1")]
    pub study_collapsed: bool,
    #[prost(bool, tag = "2")]
    pub browser_collapsed: bool,
    #[prost(uint32, tag = "3")]
    pub last_day_studied: u32,
    #[prost(int32, tag = "4")]
    pub new_studied: i32,
    #[prost(int32, tag = "5")]
    pub review_studied: i32,
    #[prost(int32, tag = "7")]
    pub milliseconds_studied: i32,
    #[prost(int32, tag = "6")]
    pub learning_studied: i32,
    #[prost(bytes = "vec", tag = "255")]
    pub other: Vec<u8>,
}

impl DeckCommon {
    /// Upstream `Deck::new_normal()` / `new_filtered()` collapse new decks.
    pub fn new_deck() -> Self {
        Self {
            study_collapsed: true,
            browser_collapsed: true,
            ..Self::default()
        }
    }
}

/// `Deck.Normal.DayLimit`.
#[derive(Clone, Copy, PartialEq, Message)]
pub struct DayLimit {
    #[prost(uint32, tag = "1")]
    pub limit: u32,
    #[prost(uint32, tag = "2")]
    pub today: u32,
}

/// `Deck.Normal`.
#[derive(Clone, PartialEq, Message)]
pub struct NormalDeck {
    #[prost(int64, tag = "1")]
    pub config_id: i64,
    #[prost(uint32, tag = "2")]
    pub extend_new: u32,
    #[prost(uint32, tag = "3")]
    pub extend_review: u32,
    #[prost(string, tag = "4")]
    pub description: String,
    #[prost(bool, tag = "5")]
    pub markdown_description: bool,
    #[prost(uint32, optional, tag = "6")]
    pub review_limit: Option<u32>,
    #[prost(uint32, optional, tag = "7")]
    pub new_limit: Option<u32>,
    #[prost(message, optional, tag = "8")]
    pub review_limit_today: Option<DayLimit>,
    #[prost(message, optional, tag = "9")]
    pub new_limit_today: Option<DayLimit>,
    #[prost(float, optional, tag = "10")]
    pub desired_retention: Option<f32>,
}

/// `Deck.Filtered.SearchTerm`.
#[derive(Clone, PartialEq, Message)]
pub struct FilteredSearchTerm {
    #[prost(string, tag = "1")]
    pub search: String,
    #[prost(uint32, tag = "2")]
    pub limit: u32,
    /// `Deck.Filtered.SearchTerm.Order`.
    #[prost(int32, tag = "3")]
    pub order: i32,
}

/// `Deck.Filtered`.
#[derive(Clone, PartialEq, Message)]
pub struct FilteredDeck {
    #[prost(bool, tag = "1")]
    pub reschedule: bool,
    #[prost(message, repeated, tag = "2")]
    pub search_terms: Vec<FilteredSearchTerm>,
    #[prost(float, repeated, tag = "3")]
    pub delays: Vec<f32>,
    #[prost(uint32, tag = "4")]
    pub preview_delay: u32,
    #[prost(uint32, tag = "7")]
    pub preview_again_secs: u32,
    #[prost(uint32, tag = "5")]
    pub preview_hard_secs: u32,
    #[prost(uint32, tag = "6")]
    pub preview_good_secs: u32,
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

/// `Deck.KindContainer` (`decks.kind`).
#[derive(Clone, PartialEq, Message)]
pub struct DeckKind {
    #[prost(oneof = "deck_kind::Kind", tags = "1, 2")]
    pub kind: Option<deck_kind::Kind>,
}

/// `DeckConfig.Config` (`deck_config.config`).
#[derive(Clone, PartialEq, Message)]
pub struct DeckConfigProto {
    #[prost(float, repeated, tag = "1")]
    pub learn_steps: Vec<f32>,
    #[prost(float, repeated, tag = "2")]
    pub relearn_steps: Vec<f32>,
    #[prost(float, repeated, tag = "3")]
    pub fsrs_params_4: Vec<f32>,
    #[prost(float, repeated, tag = "5")]
    pub fsrs_params_5: Vec<f32>,
    #[prost(float, repeated, tag = "6")]
    pub fsrs_params_6: Vec<f32>,
    #[prost(uint32, tag = "9")]
    pub new_per_day: u32,
    #[prost(uint32, tag = "10")]
    pub reviews_per_day: u32,
    #[prost(uint32, tag = "35")]
    pub new_per_day_minimum: u32,
    #[prost(float, tag = "11")]
    pub initial_ease: f32,
    #[prost(float, tag = "12")]
    pub easy_multiplier: f32,
    #[prost(float, tag = "13")]
    pub hard_multiplier: f32,
    #[prost(float, tag = "14")]
    pub lapse_multiplier: f32,
    #[prost(float, tag = "15")]
    pub interval_multiplier: f32,
    #[prost(uint32, tag = "16")]
    pub maximum_review_interval: u32,
    #[prost(uint32, tag = "17")]
    pub minimum_lapse_interval: u32,
    #[prost(uint32, tag = "18")]
    pub graduating_interval_good: u32,
    #[prost(uint32, tag = "19")]
    pub graduating_interval_easy: u32,
    #[prost(int32, tag = "20")]
    pub new_card_insert_order: i32,
    #[prost(int32, tag = "34")]
    pub new_card_gather_priority: i32,
    #[prost(int32, tag = "32")]
    pub new_card_sort_order: i32,
    #[prost(int32, tag = "30")]
    pub new_mix: i32,
    #[prost(int32, tag = "33")]
    pub review_order: i32,
    #[prost(int32, tag = "31")]
    pub interday_learning_mix: i32,
    #[prost(int32, tag = "21")]
    pub leech_action: i32,
    #[prost(uint32, tag = "22")]
    pub leech_threshold: u32,
    #[prost(bool, tag = "23")]
    pub disable_autoplay: bool,
    #[prost(uint32, tag = "24")]
    pub cap_answer_time_to_secs: u32,
    #[prost(bool, tag = "25")]
    pub show_timer: bool,
    #[prost(bool, tag = "38")]
    pub stop_timer_on_answer: bool,
    #[prost(float, tag = "41")]
    pub seconds_to_show_question: f32,
    #[prost(float, tag = "42")]
    pub seconds_to_show_answer: f32,
    #[prost(int32, tag = "36")]
    pub question_action: i32,
    #[prost(int32, tag = "43")]
    pub answer_action: i32,
    #[prost(bool, tag = "44")]
    pub wait_for_audio: bool,
    #[prost(bool, tag = "26")]
    pub skip_question_when_replaying_answer: bool,
    #[prost(bool, tag = "27")]
    pub bury_new: bool,
    #[prost(bool, tag = "28")]
    pub bury_reviews: bool,
    #[prost(bool, tag = "29")]
    pub bury_interday_learning: bool,
    #[prost(float, tag = "37")]
    pub desired_retention: f32,
    #[prost(string, tag = "46")]
    pub ignore_revlogs_before_date: String,
    #[prost(float, repeated, tag = "4")]
    pub easy_days_percentages: Vec<f32>,
    #[prost(float, tag = "40")]
    pub historical_retention: f32,
    #[prost(string, tag = "45")]
    pub param_search: String,
    #[prost(bytes = "vec", tag = "255")]
    pub other: Vec<u8>,
}

/// `DeckConfig.Config.LeechAction.SUSPEND`.
pub const LEECH_ACTION_SUSPEND: i32 = 0;
/// `DeckConfig.Config.LeechAction.TAG_ONLY`.
pub const LEECH_ACTION_TAG_ONLY: i32 = 1;

impl DeckConfigProto {
    /// Upstream `DeckConfig::default()`.
    pub fn default_preset() -> Self {
        Self {
            learn_steps: vec![1.0, 10.0],
            relearn_steps: vec![10.0],
            easy_days_percentages: vec![1.0; 7],
            new_per_day: 20,
            reviews_per_day: 200,
            initial_ease: 2.5,
            easy_multiplier: 1.3,
            hard_multiplier: 1.2,
            lapse_multiplier: 0.0,
            interval_multiplier: 1.0,
            maximum_review_interval: 36_500,
            minimum_lapse_interval: 1,
            graduating_interval_good: 1,
            graduating_interval_easy: 4,
            leech_action: LEECH_ACTION_TAG_ONLY,
            leech_threshold: 8,
            cap_answer_time_to_secs: 60,
            wait_for_audio: true,
            desired_retention: 0.9,
            historical_retention: 0.9,
            ..Self::default()
        }
    }
}

fn decode_blob<M: Message + Default>(what: &str, blob: &[u8]) -> MataResult<M> {
    M::decode(blob)
        .map_err(|err| MataError::InvalidInput(format!("invalid {what} protobuf: {err}")))
}

pub fn encode_notetype_config(cfg: &NotetypeConfig) -> Vec<u8> {
    cfg.encode_to_vec()
}

/// An empty blob decodes to all-default fields, exactly as upstream's prost does.
pub fn decode_notetype_config(blob: &[u8]) -> MataResult<NotetypeConfig> {
    decode_blob("notetype config", blob)
}

pub fn encode_field_config(cfg: &FieldConfig) -> Vec<u8> {
    cfg.encode_to_vec()
}

pub fn decode_field_config(blob: &[u8]) -> MataResult<FieldConfig> {
    decode_blob("field config", blob)
}

pub fn encode_template_config(cfg: &TemplateConfig) -> Vec<u8> {
    cfg.encode_to_vec()
}

pub fn template_config_from_spec(spec: &TemplateSpec) -> TemplateConfig {
    TemplateConfig {
        q_format: spec.qfmt.clone(),
        a_format: spec.afmt.clone(),
        ..TemplateConfig::default()
    }
}

pub fn encode_template_spec(spec: &TemplateSpec) -> Vec<u8> {
    encode_template_config(&template_config_from_spec(spec))
}

pub fn decode_template_config(
    name: &str,
    blob: &[u8],
) -> MataResult<(TemplateConfig, TemplateSpec)> {
    let cfg: TemplateConfig = decode_blob("template config", blob)?;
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
    decode_blob("deck common", blob)
}

pub fn encode_deck_kind(kind: &DeckKind) -> Vec<u8> {
    kind.encode_to_vec()
}

/// Upstream rejects a deck whose kind container names neither variant.
pub fn decode_deck_kind(blob: &[u8]) -> MataResult<DeckKind> {
    let kind: DeckKind = decode_blob("deck kind", blob)?;
    if kind.kind.is_none() {
        return Err(MataError::InvalidInput(
            "deck kind protobuf names neither a normal nor a filtered deck".to_string(),
        ));
    }
    Ok(kind)
}

pub fn encode_deck_config(cfg: &DeckConfigProto) -> Vec<u8> {
    cfg.encode_to_vec()
}

pub fn decode_deck_config(blob: &[u8]) -> MataResult<DeckConfigProto> {
    decode_blob("deck_config", blob)
}

pub fn default_notetype_config_bytes(is_cloze: bool) -> Vec<u8> {
    let cfg = if is_cloze {
        NotetypeConfig::cloze_preset()
    } else {
        NotetypeConfig::default_preset()
    };
    encode_notetype_config(&cfg)
}

pub fn default_deck_common_bytes() -> Vec<u8> {
    encode_deck_common(&DeckCommon::new_deck())
}

pub fn normal_deck_kind(config_id: i64) -> DeckKind {
    DeckKind {
        kind: Some(deck_kind::Kind::Normal(NormalDeck {
            config_id,
            ..NormalDeck::default()
        })),
    }
}

pub fn default_deck_kind_bytes(config_id: i64) -> Vec<u8> {
    encode_deck_kind(&normal_deck_kind(config_id))
}

pub fn default_deck_config_bytes() -> Vec<u8> {
    encode_deck_config(&DeckConfigProto::default_preset())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-assembled from upstream's `.proto` wire layout (tag = field << 3 | wire type),
    /// so a renumbered field fails here instead of in an official client. Both prost and
    /// upstream's prost-generated code write fields in tag order, so equal messages
    /// encode to identical bytes, not just compatible ones.
    #[test]
    fn notetype_config_field_numbers_match_upstream() -> MataResult<()> {
        let cfg = NotetypeConfig {
            kind: NOTETYPE_KIND_CLOZE,
            sort_field_idx: 2,
            css: "c".to_string(),
            latex_pre: "p".to_string(),
            latex_post: "q".to_string(),
            latex_svg: true,
            reqs: vec![CardRequirement {
                card_ord: 1,
                kind: CARD_REQUIREMENT_ALL,
                field_ords: vec![0, 3],
            }],
            original_stock_kind: OriginalStockKind::Cloze as i32,
            original_id: Some(7),
            other: b"{}".to_vec(),
            ..NotetypeConfig::default()
        };
        let expected: Vec<u8> = vec![
            0x08, 0x01, // kind = 1
            0x10, 0x02, // sort_field_idx = 2
            0x1a, 0x01, b'c', // css
            0x2a, 0x01, b'p', // latex_pre (5)
            0x32, 0x01, b'q', // latex_post (6)
            0x38, 0x01, // latex_svg (7)
            0x42, 0x08, 0x08, 0x01, 0x10, 0x02, 0x1a, 0x02, 0x00, 0x03, // reqs (8)
            0x48, 0x05, // original_stock_kind (9)
            0x50, 0x07, // original_id (10)
            0xfa, 0x0f, 0x02, b'{', b'}', // other (255)
        ];
        assert_eq!(encode_notetype_config(&cfg), expected);
        assert_eq!(decode_notetype_config(&expected)?, cfg);
        Ok(())
    }

    #[test]
    fn deck_blobs_field_numbers_match_upstream() -> MataResult<()> {
        let common = DeckCommon {
            study_collapsed: true,
            browser_collapsed: true,
            last_day_studied: 3,
            new_studied: 4,
            review_studied: 5,
            learning_studied: 6,
            milliseconds_studied: 7,
            other: Vec::new(),
        };
        assert_eq!(
            encode_deck_common(&common),
            // prost writes fields in tag order whatever the declaration order.
            vec![
                0x08, 1, 0x10, 1, 0x18, 3, 0x20, 4, 0x28, 5, 0x30, 6, 0x38, 7
            ]
        );

        let kind = DeckKind {
            kind: Some(deck_kind::Kind::Normal(NormalDeck {
                config_id: 1,
                description: "d".to_string(),
                markdown_description: true,
                new_limit: Some(0),
                ..NormalDeck::default()
            })),
        };
        let expected = vec![
            0x0a, 0x09, 0x08, 0x01, 0x22, 0x01, b'd', 0x28, 0x01, 0x38, 0x00,
        ];
        assert_eq!(encode_deck_kind(&kind), expected);
        assert_eq!(decode_deck_kind(&expected)?, kind);

        let filtered = DeckKind {
            kind: Some(deck_kind::Kind::Filtered(FilteredDeck {
                reschedule: true,
                search_terms: vec![FilteredSearchTerm {
                    search: "s".to_string(),
                    limit: 100,
                    order: 1,
                }],
                preview_again_secs: 60,
                ..FilteredDeck::default()
            })),
        };
        assert_eq!(
            encode_deck_kind(&filtered),
            vec![
                0x12, 0x0d, 0x08, 0x01, 0x12, 0x07, 0x0a, 0x01, b's', 0x10, 0x64, 0x18, 0x01, 0x38,
                0x3c
            ]
        );
        Ok(())
    }

    #[test]
    fn deck_config_field_numbers_match_upstream() -> MataResult<()> {
        let cfg = DeckConfigProto {
            learn_steps: vec![1.0],
            new_per_day: 20,
            reviews_per_day: 200,
            leech_threshold: 8,
            desired_retention: 0.5,
            ignore_revlogs_before_date: "x".to_string(),
            ..DeckConfigProto::default()
        };
        let expected: Vec<u8> = vec![
            0x0a, 0x04, 0x00, 0x00, 0x80, 0x3f, // learn_steps (1), packed f32 1.0
            0x48, 0x14, // new_per_day (9)
            0x50, 0xc8, 0x01, // reviews_per_day (10)
            0xb0, 0x01, 0x08, // leech_threshold (22)
            0xad, 0x02, 0x00, 0x00, 0x00, 0x3f, // desired_retention (37) fixed32 0.5
            0xf2, 0x02, 0x01, b'x', // ignore_revlogs_before_date (46)
        ];
        assert_eq!(encode_deck_config(&cfg), expected);
        assert_eq!(decode_deck_config(&expected)?, cfg);
        Ok(())
    }

    #[test]
    fn field_and_template_config_field_numbers_match_upstream() -> MataResult<()> {
        let field = FieldConfig {
            font_name: "Arial".to_string(),
            font_size: 20,
            id: Some(5),
            tag: Some(2),
            prevent_deletion: true,
            ..FieldConfig::default()
        };
        assert_eq!(
            encode_field_config(&field),
            vec![
                0x1a, 0x05, b'A', b'r', b'i', b'a', b'l', 0x20, 0x14, 0x48, 0x05, 0x50, 0x02, 0x58,
                0x01
            ]
        );
        let template = TemplateConfig {
            q_format: "q".to_string(),
            a_format: "a".to_string(),
            target_deck_id: 9,
            id: Some(4),
            ..TemplateConfig::default()
        };
        let bytes = encode_template_config(&template);
        assert_eq!(
            bytes,
            vec![0x0a, 0x01, b'q', 0x12, 0x01, b'a', 0x28, 0x09, 0x40, 0x04]
        );
        let (decoded, spec) = decode_template_config("Card 1", &bytes)?;
        assert_eq!(decoded, template);
        assert_eq!((spec.qfmt.as_str(), spec.afmt.as_str()), ("q", "a"));
        Ok(())
    }

    #[test]
    fn empty_kind_container_is_rejected() {
        assert!(decode_deck_kind(&[]).is_err());
    }
}
