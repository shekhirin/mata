//! Japanese vocabulary notes parsed into one model ([`VocabNote`]) whatever notetype
//! stored them, so apps draw every vocab card the same way.
//!
//! Each recognised notetype has its own reader. Recognition needs the notetype name and a
//! field signature, never the name alone, so a renamed or reworked notetype is left to
//! its own HTML rather than misread.

pub(crate) mod dom;
mod jitendex;
pub mod model;
mod pitch;
pub(crate) mod ruby;
mod store;

use std::collections::BTreeMap;

use crate::html_text::decode_entities;

pub use model::*;
pub use store::{VocabRefresh, fields_hash};

/// Bumped whenever parsing output changes, so stored models are rebuilt.
pub const PARSER_VERSION: u32 = 1;

/// Which reader a notetype uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VocabNotetype {
    Kaishi,
    Lapis,
}

impl VocabNotetype {
    /// Recognises a notetype by name and fields.
    pub fn recognise(name: &str, fields: &[String]) -> Option<Self> {
        let roles = Roles::new(fields);
        let name = name.to_lowercase();
        if name.contains("kaishi") && roles.has("word") && roles.has("wordmeaning") {
            return Some(Self::Kaishi);
        }
        if name.contains("lapis")
            && roles.has("expression")
            && (roles.has("glossary") || roles.has("maindefinition"))
        {
            return Some(Self::Lapis);
        }
        None
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Kaishi => "Kaishi 1.5k",
            Self::Lapis => "Lapis",
        }
    }
}

/// Parses a note of a recognised notetype. `field_names` and `values` are parallel.
pub fn parse_note(kind: VocabNotetype, field_names: &[String], values: &[String]) -> VocabNote {
    let fields = Fields::new(field_names, values);
    match kind {
        VocabNotetype::Kaishi => kaishi(&fields),
        VocabNotetype::Lapis => lapis(&fields),
    }
}

/// The word-audio field of a note of a recognised notetype, with the word it should say
/// (`None` until the note has one). None when the notetype has no such field.
pub fn word_audio_field(
    kind: VocabNotetype,
    field_names: &[String],
    values: &[String],
) -> Option<WordAudioField> {
    let roles: &[&str] = match kind {
        VocabNotetype::Kaishi => &["wordaudio"],
        VocabNotetype::Lapis => &["expressionaudio", "wordaudio"],
    };
    let index = Roles::new(field_names).index(roles)?;
    let word = parse_note(kind, field_names, values).word;
    let spoken = (!word.text.is_empty()).then(|| {
        let reading = word
            .reading
            .or_else(|| Some(ruby::reading(&word.furigana)))
            .filter(|r| !r.is_empty() && *r != word.text);
        (word.text, reading)
    });
    Some(WordAudioField {
        field: index,
        word: spoken,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordAudioField {
    pub field: usize,
    /// Term and kana reading.
    pub word: Option<(String, Option<String>)>,
}

/// Field names normalised the way published notetype versions differ ("Word Reading" vs
/// "WordReading").
fn normalise(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

struct Roles(BTreeMap<String, usize>);

impl Roles {
    fn new(fields: &[String]) -> Self {
        let mut map = BTreeMap::new();
        for (index, field) in fields.iter().enumerate() {
            map.entry(normalise(field)).or_insert(index);
        }
        Self(map)
    }

    fn has(&self, role: &str) -> bool {
        self.0.contains_key(role)
    }

    fn index(&self, roles: &[&str]) -> Option<usize> {
        roles.iter().find_map(|role| self.0.get(*role).copied())
    }
}

struct Fields<'a> {
    names: &'a [String],
    values: &'a [String],
    roles: Roles,
}

impl<'a> Fields<'a> {
    fn new(names: &'a [String], values: &'a [String]) -> Self {
        Self {
            names,
            values,
            roles: Roles::new(names),
        }
    }

    /// The field filling `role` (first of the alternatives present), with its name.
    fn get(&self, roles: &[&str]) -> Option<(&'a str, &'a str)> {
        roles.iter().find_map(|role| {
            let index = *self.roles.0.get(*role)?;
            Some((
                self.names[index].as_str(),
                self.values.get(index).map_or("", String::as_str),
            ))
        })
    }

    /// The value, or None when the field is absent or blank (`<br>` and whitespace only).
    fn value(&self, roles: &[&str]) -> Option<&'a str> {
        self.get(roles).map(|(_, v)| v).filter(|v| !is_blank(v))
    }

    fn text(&self, roles: &[&str]) -> Option<String> {
        self.value(roles).map(plain_text).filter(|t| !t.is_empty())
    }
}

fn is_blank(html: &str) -> bool {
    plain_text(html).is_empty() && media(html).is_empty() && sounds(html).is_empty()
}

/// Visible text with `<br>` as newlines.
fn plain_text(html: &str) -> String {
    dom::fragment(html).text()
}

/// `[sound:…]` filenames in order.
fn sounds(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("[sound:") {
        let after = &rest[start + 7..];
        let Some(end) = after.find(']') else { break };
        let name = decode_entities(after[..end].trim());
        if !name.is_empty() {
            out.push(name);
        }
        rest = &after[end + 1..];
    }
    out
}

/// `<img src>` filenames in order; remote images are not collection media.
fn media(html: &str) -> Vec<String> {
    let root = dom::fragment(html);
    let mut images = Vec::new();
    root.find_all(&|e| e.tag == "img", &mut images);
    images
        .into_iter()
        .filter_map(|img| img.attr("src"))
        .filter(|src| !src.contains("://") && !src.is_empty())
        .map(String::from)
        .collect()
}

fn word(
    fields: &Fields<'_>,
    text: &[&str],
    reading: &[&str],
    furigana: &[&str],
    audio: &[&str],
) -> Word {
    Word {
        text: fields.text(text).unwrap_or_default(),
        reading: fields.text(reading),
        furigana: fields
            .value(furigana)
            .map(ruby::parse_field)
            .unwrap_or_default(),
        pitch: Vec::new(),
        pitch_notes: None,
        audio: fields.value(audio).map(sounds).unwrap_or_default(),
    }
}

fn sentence(
    fields: &Fields<'_>,
    furigana: &[&str],
    text: &[&str],
    translation: &[&str],
    audio: &[&str],
) -> Option<Sentence> {
    let source = fields.value(furigana).or_else(|| fields.value(text))?;
    Some(Sentence {
        text: ruby::parse_field(source),
        translation: fields.text(translation),
        audio: fields.value(audio).map(sounds).unwrap_or_default(),
    })
}

// MARK: Kaishi 1.5k

fn kaishi(fields: &Fields<'_>) -> VocabNote {
    let mut unparsed = Vec::new();
    let mut word = word(
        fields,
        &["word"],
        &["wordreading"],
        &["wordfurigana"],
        &["wordaudio"],
    );
    if let Some((name, html)) = fields
        .get(&["pitchaccent", "pitch"])
        .filter(|(_, v)| !is_blank(v))
    {
        match pitch::parse_overline_html(html) {
            Some(accents) => word.pitch = accents,
            None => unparsed.push(Unparsed {
                field: name.into(),
                what: "pitch markup".into(),
            }),
        }
    }
    word.pitch_notes = fields.text(&["pitchaccentnotes"]);
    VocabNote {
        kind: CardKind::Word,
        word,
        definitions: Definitions {
            summary: fields.text(&["wordmeaning"]),
            entries: Vec::new(),
        },
        sentence: sentence(
            fields,
            &["sentencefurigana"],
            &["sentence"],
            &["sentencemeaning"],
            &["sentenceaudio"],
        ),
        frequency: fields
            .text(&["frequency"])
            .and_then(|f| f.parse::<u32>().ok())
            .map(|rank| Frequency {
                rank: Some(rank),
                entries: Vec::new(),
            }),
        pictures: fields
            .value(&["picture", "image"])
            .map(media)
            .unwrap_or_default(),
        source: None,
        notes: fields.text(&["notes"]),
        unparsed,
    }
}

// MARK: Lapis

/// Lapis writes this rank into FreqSort when no dictionary knows the word.
const LAPIS_UNKNOWN_RANK: u32 = 9_999_999;

fn lapis(fields: &Fields<'_>) -> VocabNote {
    let mut unparsed = Vec::new();
    let mut word = word(
        fields,
        &["expression"],
        &["expressionreading"],
        &["expressionfurigana"],
        &["expressionaudio", "wordaudio"],
    );
    let reading = word
        .reading
        .clone()
        .unwrap_or_else(|| ruby::reading(&word.furigana));
    word.pitch = fields
        .value(&["pitchposition"])
        .map(|html| pitch::parse_positions(html, &reading))
        .unwrap_or_default();

    let mut entries = Vec::new();
    for role in ["maindefinition", "glossary"] {
        if let Some((name, html)) = fields.get(&[role]).filter(|(_, v)| !is_blank(v)) {
            for entry in jitendex::parse(html, name, &mut unparsed) {
                if !entries.contains(&entry) {
                    entries.push(entry);
                }
            }
        }
    }

    let flag = |roles: &[&str]| fields.text(roles).is_some();
    let kind = if flag(&["isaudiocard"]) {
        CardKind::Audio
    } else if flag(&["issentencecard"]) {
        CardKind::Sentence
    } else if flag(&["isclickcard"]) {
        CardKind::Click
    } else if flag(&["iswordandsentencecard", "ishintcard"]) {
        CardKind::WordAndSentence
    } else {
        CardKind::Word
    };

    VocabNote {
        kind,
        word,
        definitions: Definitions {
            summary: None,
            entries,
        },
        sentence: sentence(
            fields,
            &["sentencefurigana"],
            &["sentence"],
            &[],
            &["sentenceaudio"],
        ),
        frequency: lapis_frequency(fields),
        pictures: [&["picture"][..], &["definitionpicture"][..]]
            .iter()
            .flat_map(|roles| fields.value(roles).map(media).unwrap_or_default())
            .collect(),
        source: fields.value(&["miscinfo"]).and_then(source),
        notes: None,
        unparsed,
    }
}

fn lapis_frequency(fields: &Fields<'_>) -> Option<Frequency> {
    let entries: Vec<FrequencyEntry> = fields
        .value(&["frequency"])
        .map(|html| {
            let root = dom::fragment(html);
            let mut items = Vec::new();
            root.find_all(&|e| e.tag == "li", &mut items);
            items
                .into_iter()
                .filter_map(|li| {
                    let text = li.text();
                    let (dictionary, value) = text.split_once(':')?;
                    Some(FrequencyEntry {
                        dictionary: dictionary.trim().into(),
                        value: value.trim().into(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let rank = fields
        .text(&["freqsort"])
        .and_then(|f| f.parse::<u32>().ok())
        .filter(|&r| r != LAPIS_UNKNOWN_RANK);
    (rank.is_some() || !entries.is_empty()).then_some(Frequency { rank, entries })
}

/// Where a card was mined, from Lapis' MiscInfo (`{url}` or free text).
fn source(html: &str) -> Option<Source> {
    let root = dom::fragment(html);
    let mut anchors = Vec::new();
    root.find_all(&|e| e.tag == "a", &mut anchors);
    let url = anchors
        .first()
        .and_then(|a| a.attr("href"))
        .map(String::from)
        .or_else(|| {
            let text = root.text();
            (text.starts_with("http://") || text.starts_with("https://")).then_some(text)
        });
    let Some(url) = url else {
        let text = root.text();
        return (!text.is_empty()).then_some(Source {
            kind: SourceKind::Text,
            label: text,
            url: None,
        });
    };
    let host = url
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .unwrap_or_default()
        .to_lowercase();
    let bare = host.trim_start_matches("www.").trim_start_matches("m.");
    let (kind, label) = match bare {
        "youtube.com" | "youtu.be" | "music.youtube.com" => {
            (SourceKind::Video, "YouTube".to_string())
        }
        "netflix.com" => (SourceKind::Video, "Netflix".to_string()),
        "x.com" | "twitter.com" => (SourceKind::Post, "X".to_string()),
        "reader.ttsu.app" => (SourceKind::Book, "ッツ Reader".to_string()),
        // Jellyfin serves its web player on 8096 by default.
        h if h.ends_with(":8096") || url.contains("/web/#/") => {
            (SourceKind::Video, "Jellyfin".to_string())
        }
        h => (SourceKind::Web, h.to_string()),
    };
    Some(Source {
        kind,
        label,
        url: Some(url),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn recognises_by_name_and_signature() {
        let lapis = names(&["Expression", "MainDefinition"]);
        assert_eq!(
            VocabNotetype::recognise("Lapis", &lapis),
            Some(VocabNotetype::Lapis)
        );
        assert_eq!(VocabNotetype::recognise("Mining", &lapis), None);
        assert_eq!(
            VocabNotetype::recognise("Lapis", &names(&["Front", "Back"])),
            None
        );
        let kaishi = names(&["Word", "Word Meaning"]);
        assert_eq!(
            VocabNotetype::recognise("Kaishi 1.5k", &kaishi),
            Some(VocabNotetype::Kaishi)
        );
    }

    #[test]
    fn lapis_fields() {
        let field_names = names(&[
            "Expression",
            "ExpressionFurigana",
            "ExpressionReading",
            "ExpressionAudio",
            "MainDefinition",
            "Sentence",
            "SentenceFurigana",
            "SentenceAudio",
            "Picture",
            "IsHintCard",
            "PitchPosition",
            "Frequency",
            "FreqSort",
            "MiscInfo",
        ]);
        let values = names(&[
            "正面",
            "正面[しょうめん]",
            "しょうめん",
            "[sound:a.mp3]",
            r#"<li data-dictionary="J"><ul data-sc-content="glossary"><li>front</li></ul></li>"#,
            "こちらが<b>正面</b>",
            "こちらが<b> 正面[しょうめん]</b>",
            "[sound:s.mp3]",
            r#"<img src="p.jpeg">"#,
            "x",
            "",
            "<ul><li>JPDBv2㋕: 2336</li><li>JPDBv2㋕: 121990㋕</li></ul>",
            "2336",
            r#"<a href="https://www.youtube.com/watch?v=1">https://www.youtube.com/watch?v=1</a>"#,
        ]);
        let note = parse_note(VocabNotetype::Lapis, &field_names, &values);
        assert!(note.unparsed.is_empty(), "{:?}", note.unparsed);
        assert_eq!(note.kind, CardKind::WordAndSentence);
        assert_eq!(note.word.text, "正面");
        assert_eq!(note.word.audio, vec!["a.mp3"]);
        assert_eq!(
            note.definitions.entries[0].groups[0].senses[0].glosses,
            vec!["front"]
        );
        let Some(sentence) = note.sentence else {
            panic!("expected sentence")
        };
        assert_eq!(sentence.audio, vec!["s.mp3"]);
        assert!(
            sentence
                .text
                .iter()
                .any(|r| r.target && r.reading.as_deref() == Some("しょうめん"))
        );
        assert_eq!(note.pictures, vec!["p.jpeg"]);
        let Some(frequency) = note.frequency else {
            panic!("expected frequency")
        };
        assert_eq!(frequency.rank, Some(2336));
        assert_eq!(frequency.entries[1].value, "121990㋕");
        let Some(source) = note.source else {
            panic!("expected source")
        };
        assert_eq!(
            (source.kind, source.label.as_str()),
            (SourceKind::Video, "YouTube")
        );
    }

    #[test]
    fn kaishi_fields() {
        let field_names = names(&[
            "Word",
            "Word Reading",
            "Word Meaning",
            "Word Furigana",
            "Word Audio",
            "Sentence",
            "Sentence Meaning",
            "Sentence Furigana",
            "Sentence Audio",
            "Notes",
            "Pitch Accent",
            "Pitch Accent Notes",
            "Frequency",
            "Picture",
        ]);
        let high = r#"<span style="display:inline-block;"><span>タシ</span><span style="border-top-style:solid;"></span></span>"#;
        let values = names(&[
            "私",
            "わたし",
            "I (polite, general)",
            "私[わたし]",
            "[sound:私.mp3]",
            "<b>私</b>はアンです。",
            "I am Ann.",
            "<b>私[わたし]</b>はアンです。",
            "[sound:s.mp3]",
            "Also わたくし.<br>More.",
            &format!("ワ{high}"),
            "",
            "19",
            r#"<img alt="x" src="i.webp">"#,
        ]);
        let note = parse_note(VocabNotetype::Kaishi, &field_names, &values);
        assert!(note.unparsed.is_empty(), "{:?}", note.unparsed);
        assert_eq!(
            note.word
                .pitch
                .iter()
                .map(PitchAccent::downstep)
                .collect::<Vec<_>>(),
            vec![0]
        );
        assert_eq!(
            note.definitions.summary.as_deref(),
            Some("I (polite, general)")
        );
        assert_eq!(
            note.sentence.and_then(|s| s.translation).as_deref(),
            Some("I am Ann.")
        );
        assert_eq!(note.notes.as_deref(), Some("Also わたくし.\nMore."));
        assert_eq!(note.frequency.and_then(|f| f.rank), Some(19));
        assert_eq!(note.pictures, vec!["i.webp"]);
    }

    #[test]
    fn word_audio_field_takes_reading_from_furigana() {
        let lapis = names(&[
            "Expression",
            "ExpressionFurigana",
            "ExpressionAudio",
            "MainDefinition",
            "SentenceAudio",
        ]);
        let found = word_audio_field(
            VocabNotetype::Lapis,
            &lapis,
            &names(&["正面", "正面[しょうめん]", "", "", ""]),
        );
        assert_eq!(
            found,
            Some(WordAudioField {
                field: 2,
                word: Some(("正面".into(), Some("しょうめん".into())))
            })
        );
        let kana = word_audio_field(
            VocabNotetype::Lapis,
            &lapis,
            &names(&["これ", "これ", "", "", ""]),
        );
        assert_eq!(kana.and_then(|f| f.word), Some(("これ".into(), None)));
        let blank = word_audio_field(VocabNotetype::Lapis, &lapis, &names(&["", "", "", "", ""]));
        assert_eq!(
            blank,
            Some(WordAudioField {
                field: 2,
                word: None
            })
        );
        let kaishi = names(&["Word", "Word Reading", "Word Meaning", "Word Audio"]);
        let found = word_audio_field(
            VocabNotetype::Kaishi,
            &kaishi,
            &names(&["私", "わたし", "I", ""]),
        );
        assert_eq!(
            found.map(|f| (f.field, f.word)),
            Some((3, Some(("私".into(), Some("わたし".into())))))
        );
    }
}
