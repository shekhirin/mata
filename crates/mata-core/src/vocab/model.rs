//! What a Japanese vocabulary card means, independent of the notetype that stored it.

use serde::{Deserialize, Serialize};

/// One parsed vocabulary note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VocabNote {
    pub kind: CardKind,
    pub word: Word,
    pub definitions: Definitions,
    pub sentence: Option<Sentence>,
    pub frequency: Option<Frequency>,
    /// Image filenames from the note's picture fields.
    pub pictures: Vec<String>,
    pub source: Option<Source>,
    /// Free-form notes the user or deck author wrote (Kaishi's Notes), as plain text.
    pub notes: Option<String>,
    /// Field content the parser did not understand; empty when everything was read.
    pub unparsed: Vec<Unparsed>,
}

/// What the front of the card tests (Lapis' flag fields; Kaishi is always `Word`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardKind {
    /// The word alone.
    Word,
    /// The word with its sentence as a hint.
    WordAndSentence,
    /// The sentence; the word is revealed on the answer.
    Sentence,
    /// The sentence with the word blanked until the answer.
    Click,
    /// The word's audio alone.
    Audio,
}

/// A run of Japanese text, optionally with its reading above it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ruby {
    pub base: String,
    pub reading: Option<String>,
    /// Marks the word being learned inside a sentence.
    pub target: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Word {
    /// As written, e.g. 読書.
    pub text: String,
    /// In kana, e.g. どくしょ.
    pub reading: Option<String>,
    /// The word split into ruby runs; empty when the note has no furigana.
    pub furigana: Vec<Ruby>,
    pub pitch: Vec<PitchAccent>,
    /// Prose about the pitch (exceptions, compounds), as the deck author wrote it.
    pub pitch_notes: Option<String>,
    /// Sound filenames.
    pub audio: Vec<String>,
}

/// A pitch contour over the reading's morae.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PitchAccent {
    /// The reading split into morae (キョ is one); empty when the note has no reading.
    pub morae: Vec<String>,
    /// High pitch per mora, parallel to `morae`.
    pub high: Vec<bool>,
    /// 1-based morae after which pitch falls, in order. Empty is heiban; phrases with
    /// several accent units (ありがとうございます) have one drop per unit.
    pub drops: Vec<u32>,
}

impl PitchAccent {
    /// The conventional single number: the first drop, or 0 for heiban.
    pub fn downstep(&self) -> u32 {
        self.drops.first().copied().unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Definitions {
    /// A one-line gloss the deck author wrote (Kaishi's Word Meaning).
    pub summary: Option<String>,
    /// Dictionary entries in the note's order.
    pub entries: Vec<DictionaryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictionaryEntry {
    pub dictionary: String,
    /// Term-level tags ("priority form", "★").
    pub tags: Vec<String>,
    pub groups: Vec<SenseGroup>,
    /// Spelling and reading variants with their status.
    pub forms: Vec<Form>,
    /// Where the entry and its examples come from (JMdict, Tatoeba).
    pub attribution: Vec<Link>,
}

/// Senses sharing parts of speech.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenseGroup {
    pub parts_of_speech: Vec<Tag>,
    /// Forms or readings the group is limited to ("載せる" for "〔載せる only〕").
    pub restrictions: Vec<String>,
    pub senses: Vec<Sense>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    /// JMdict code ("n", "vt", "adj-na").
    pub code: Option<String>,
    /// Short label as shown ("noun").
    pub label: String,
    /// Long description ("noun (common) (futsuumeishi)").
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sense {
    /// Sense-specific tags (usage, field, dialect: "usually kana", "comp").
    pub tags: Vec<Tag>,
    /// Forms or readings this sense is limited to.
    pub restrictions: Vec<String>,
    pub glosses: Vec<String>,
    /// Notes on usage, origin, literal meaning.
    pub info: Vec<SenseInfo>,
    pub examples: Vec<Example>,
    pub references: Vec<Reference>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenseInfo {
    /// What kind of note ("Note", "Language of Origin", "Literally").
    pub label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Example {
    pub japanese: Vec<Ruby>,
    pub translation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    SeeAlso,
    Antonym,
}

/// A related word another sense points to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    pub kind: ReferenceKind,
    pub word: String,
    /// The referenced word's own gloss, when the dictionary includes it.
    pub gloss: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Form {
    pub text: String,
    pub reading: String,
    /// The dictionary's description of the combination ("high priority form").
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub label: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sentence {
    pub text: Vec<Ruby>,
    pub translation: Option<String>,
    pub audio: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frequency {
    /// The rank to sort by (Lapis FreqSort, Kaishi Frequency); None when unknown.
    pub rank: Option<u32>,
    pub entries: Vec<FrequencyEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrequencyEntry {
    pub dictionary: String,
    /// As the dictionary writes it ("1234", "121990㋕").
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub kind: SourceKind,
    pub label: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Video,
    Book,
    Post,
    Web,
    /// Not a link: a title or note the miner typed.
    Text,
}

/// Something in a field the parser skipped, kept so coverage can be measured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unparsed {
    pub field: String,
    /// What was not understood, e.g. a structured-content role or tag name.
    pub what: String,
}
