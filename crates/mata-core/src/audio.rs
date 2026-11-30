//! Word pronunciation lookup from online and self-hosted sources.
//!
//! Lookups need the network, which core crates never touch: callers pass an
//! [`AudioFetch`] (`URLSession` in the apps, a fake in tests) and run [`find_audio`] off
//! the collection worker, because a source can take seconds to answer. Clips come back as
//! bytes with a content-addressed filename, so two devices picking the same recording
//! store one file and write the same `[sound:]` value.

use serde::Deserialize;

use crate::collection::Collection;
use crate::error::{MataError, MataResult};
use crate::format::field_types::FieldKind;
use crate::media::{MEDIA_FILE_BYTES_MAX, validate_media_filename};
use crate::vocab::{self, VocabNotetype};

/// A field that can take a word's pronunciation, and the word it should say (`None`
/// while the note has no word).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTarget {
    pub field: usize,
    pub query: Option<AudioQuery>,
}

impl Collection {
    /// Where word audio goes in a note of `notetype_id` holding `values` (unsaved edits
    /// included). A recognised vocab notetype has one word-audio field, so its sentence
    /// audio is never offered a word's recording; other notetypes offer every Audio-kind
    /// field, saying the first field, read from its bracket furigana when it has some.
    pub fn word_audio_targets(
        &self,
        notetype_id: i64,
        values: &[String],
    ) -> MataResult<Vec<AudioTarget>> {
        let notetype = self
            .get_notetype(notetype_id)?
            .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))?;
        if values.len() != notetype.fields.len() {
            return Err(MataError::InvalidInput(format!(
                "notetype {notetype_id} has {} fields, got {} values",
                notetype.fields.len(),
                values.len()
            )));
        }
        if let Some(kind) = VocabNotetype::recognise(&notetype.name, &notetype.fields) {
            return Ok(vocab::word_audio_field(kind, &notetype.fields, values)
                .map(|f| AudioTarget {
                    field: f.field,
                    query: f.word.map(|(term, reading)| AudioQuery { term, reading }),
                })
                .into_iter()
                .collect());
        }
        let kinds = self.field_kinds(notetype_id)?;
        let word = kinds
            .iter()
            .find(|f| !matches!(f.kind, FieldKind::Audio | FieldKind::Image))
            .and_then(|f| word_of(&values[f.ord]));
        Ok(kinds
            .iter()
            .filter(|f| f.kind == FieldKind::Audio)
            .map(|f| AudioTarget {
                field: f.ord,
                query: word.clone(),
            })
            .collect())
    }
}

fn word_of(html: &str) -> Option<AudioQuery> {
    let runs = vocab::ruby::parse_field(html);
    let term = vocab::ruby::plain(&runs).trim().to_string();
    if term.is_empty() {
        return None;
    }
    let reading = runs
        .iter()
        .any(|r| r.reading.is_some())
        .then(|| vocab::ruby::reading(&runs));
    Some(AudioQuery { term, reading })
}

/// Where to look for a word's pronunciation, in the user's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSource {
    /// JapanesePod101's dictionary recordings, the source Yomitan uses by default.
    JapanesePod101,
    /// A URL template answering with the audio itself (Yomitan's "Custom URL").
    Url { name: String, template: String },
    /// A URL template answering with Yomitan's `audioSourceList` JSON, as the Yomitan
    /// Local Audio Server and Mata servers do.
    Json { name: String, template: String },
}

impl AudioSource {
    pub fn name(&self) -> &str {
        match self {
            Self::JapanesePod101 => "JapanesePod101",
            Self::Url { name, .. } | Self::Json { name, .. } => name,
        }
    }
}

/// The word to pronounce. `reading` is kana; sources tell homographs apart by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioQuery {
    pub term: String,
    pub reading: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// Fetches a URL with GET, following redirects (JapanesePod101 redirects every hit to its
/// CDN). Returns an error only when no HTTP response arrived.
pub trait AudioFetch {
    fn get(&self, url: &str) -> Result<AudioResponse, String>;
}

/// One recording a source offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioClip {
    /// The source's own label for the clip (a speaker or dictionary), when it has one.
    pub label: Option<String>,
    pub filename: String,
    pub data: Vec<u8>,
}

/// What one source answered. A failing source does not hide the others' clips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceAudio {
    pub source: String,
    pub result: Result<Vec<AudioClip>, String>,
}

/// SHA-256 of the clip JapanesePod101 serves for words it has no recording of ("the audio
/// for this clip is currently not available"); Yomitan rejects the same hash.
const JPOD101_MISSING_SHA256: &str =
    "ae6398b5a27bc8c0a771df6c907ade794be15518174773c58c7c7ddd17098906";
const JPOD101_URL: &str = "https://assets.languagepod101.com/dictionary/japanese/audiomp3.php";
const FILENAME_PREFIX: &str = "mata-audio-";
/// Hex digits of the content hash in a filename: 128 bits, collision-free for any
/// collection.
const FILENAME_HASH_HEX: usize = 32;

/// Asks every source in order and returns what each answered.
pub fn find_audio(
    sources: &[AudioSource],
    query: &AudioQuery,
    fetch: &dyn AudioFetch,
) -> Vec<SourceAudio> {
    sources
        .iter()
        .map(|source| SourceAudio {
            source: source.name().to_string(),
            result: lookup(source, query, fetch),
        })
        .collect()
}

fn lookup(
    source: &AudioSource,
    query: &AudioQuery,
    fetch: &dyn AudioFetch,
) -> Result<Vec<AudioClip>, String> {
    if query.term.trim().is_empty() {
        return Err("the note has no word to look up".to_string());
    }
    match source {
        AudioSource::JapanesePod101 => {
            jpod101_clip(fetch.get(&jpod101_url(query))?, JPOD101_MISSING_SHA256)
        }
        AudioSource::Url { template, .. } => {
            let response = fetch.get(&expand(template, query)?)?;
            Ok(clip(None, response)?.into_iter().collect())
        }
        AudioSource::Json { template, .. } => {
            let list_url = expand(template, query)?;
            let response = fetch.get(&list_url)?;
            if response.status != 200 {
                return Err(format!("HTTP {}", response.status));
            }
            let list: SourceList = serde_json::from_slice(&response.body)
                .map_err(|e| format!("not an audioSourceList: {e}"))?;
            if list.kind != "audioSourceList" {
                return Err(format!("expected an audioSourceList, got {}", list.kind));
            }
            let mut clips = Vec::new();
            for entry in list.audio_sources {
                let url = resolve(&list_url, &entry.url)?;
                if let Some(found) = clip(entry.name, fetch.get(&url)?)? {
                    clips.push(found);
                }
            }
            Ok(clips)
        }
    }
}

#[derive(Deserialize)]
struct SourceList {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "audioSources")]
    audio_sources: Vec<SourceEntry>,
}

#[derive(Deserialize)]
struct SourceEntry {
    name: Option<String>,
    url: String,
}

/// A clip from a response: `None` when the source has nothing (404, empty body), an error
/// when it answered with something that is not usable audio.
fn clip(label: Option<String>, response: AudioResponse) -> Result<Option<AudioClip>, String> {
    if response.status == 404 || (response.status == 200 && response.body.is_empty()) {
        return Ok(None);
    }
    if response.status != 200 {
        return Err(format!("HTTP {}", response.status));
    }
    if response.body.len() > MEDIA_FILE_BYTES_MAX {
        return Err(format!(
            "clip of {} bytes exceeds Anki's media limit",
            response.body.len()
        ));
    }
    let extension =
        audio_extension(response.content_type.as_deref(), &response.body).ok_or_else(|| {
            format!(
                "not audio ({})",
                response
                    .content_type
                    .as_deref()
                    .unwrap_or("no content type")
            )
        })?;
    let filename = clip_filename(&response.body, extension);
    validate_media_filename(&filename).map_err(|e| e.to_string())?;
    Ok(Some(AudioClip {
        label: label.filter(|l| !l.trim().is_empty()),
        filename,
        data: response.body,
    }))
}

/// The media filename for a clip: its content hash, so identical recordings share a file.
pub fn clip_filename(data: &[u8], extension: &str) -> String {
    let hash = blake3::hash(data).to_hex();
    format!(
        "{FILENAME_PREFIX}{}.{extension}",
        &hash.as_str()[..FILENAME_HASH_HEX]
    )
}

/// The file extension Anki players recognise for this audio. Magic bytes win over the
/// content type, which some servers send as `application/octet-stream`.
fn audio_extension(content_type: Option<&str>, body: &[u8]) -> Option<&'static str> {
    let sniffed = if body.starts_with(b"ID3")
        || (body.len() > 1 && body[0] == 0xFF && body[1] & 0xE0 == 0xE0 && body[1] & 0x06 != 0)
    {
        Some("mp3")
    } else if body.starts_with(b"OggS") {
        Some("ogg")
    } else if body.starts_with(b"RIFF") && body.get(8..12) == Some(b"WAVE") {
        Some("wav")
    } else if body.starts_with(b"fLaC") {
        Some("flac")
    } else if body.get(4..8) == Some(b"ftyp") {
        Some("m4a")
    } else {
        None
    };
    sniffed.or_else(|| {
        let mime = content_type?.split(';').next()?.trim().to_ascii_lowercase();
        match mime.as_str() {
            "audio/mpeg" | "audio/mp3" => Some("mp3"),
            "audio/ogg" | "audio/opus" => Some("ogg"),
            "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
            "audio/flac" | "audio/x-flac" => Some("flac"),
            "audio/mp4" | "audio/aac" | "audio/x-m4a" => Some("m4a"),
            _ => None,
        }
    })
}

/// JapanesePod101 answers 200 with a spoken apology for words it lacks; `missing` is its
/// hash.
fn jpod101_clip(response: AudioResponse, missing: &str) -> Result<Vec<AudioClip>, String> {
    if response.status == 200 && sha256_hex(&response.body) == missing {
        return Ok(Vec::new());
    }
    Ok(clip(None, response)?.into_iter().collect())
}

/// Yomitan's JapanesePod101 query: kana-only words go as `kana` alone.
fn jpod101_url(query: &AudioQuery) -> String {
    let reading = query.reading.as_deref().filter(|r| !r.is_empty());
    let kana_only = reading.is_none_or(|r| r == query.term) && is_kana(&query.term);
    let mut params = Vec::new();
    if !kana_only {
        params.push(format!("kanji={}", percent_encode(&query.term)));
    }
    if let Some(kana) = reading.or(kana_only.then_some(query.term.as_str())) {
        params.push(format!("kana={}", percent_encode(kana)));
    }
    format!("{JPOD101_URL}?{}", params.join("&"))
}

fn is_kana(text: &str) -> bool {
    text.chars()
        .all(|c| matches!(c, '\u{3041}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}'))
}

/// Fills Yomitan's `{term}` and `{reading}` placeholders, percent-encoded. A missing
/// reading is the term, as Yomitan sends it.
fn expand(template: &str, query: &AudioQuery) -> Result<String, String> {
    if !(template.starts_with("https://") || template.starts_with("http://")) {
        return Err(format!("{template} is not an http(s) URL"));
    }
    let reading = query
        .reading
        .as_deref()
        .filter(|r| !r.is_empty())
        .unwrap_or(&query.term);
    Ok(template
        .replace("{term}", &percent_encode(&query.term))
        .replace("{reading}", &percent_encode(reading)))
}

/// An entry URL of a source list; relative paths are on the list's host, which is the
/// address the device reached (the Local Audio Server may be behind a VPN name).
fn resolve(list_url: &str, url: &str) -> Result<String, String> {
    if url.starts_with("https://") || url.starts_with("http://") {
        return Ok(url.to_string());
    }
    if !url.starts_with('/') || url.starts_with("//") {
        return Err(format!("unsupported clip URL {url}"));
    }
    let scheme_end = list_url
        .find("://")
        .map(|i| i + 3)
        .ok_or_else(|| format!("bad list URL {list_url}"))?;
    let origin_end = list_url[scheme_end..]
        .find(['/', '?', '#'])
        .map_or(list_url.len(), |i| scheme_end + i);
    Ok(format!("{}{url}", &list_url[..origin_end]))
}

/// RFC 3986 percent-encoding of everything but unreserved characters.
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use super::*;

    const MP3: &[u8] = b"ID3\x04\x00\x00\x00\x00\x00\x00 inu";

    /// Answers from a fixed table and records every URL asked for.
    struct Fake {
        answers: BTreeMap<String, Result<AudioResponse, String>>,
        asked: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(answers: &[(&str, Result<AudioResponse, String>)]) -> Self {
            Self {
                answers: answers
                    .iter()
                    .map(|(u, r)| (u.to_string(), r.clone()))
                    .collect(),
                asked: RefCell::new(Vec::new()),
            }
        }
    }

    impl AudioFetch for Fake {
        fn get(&self, url: &str) -> Result<AudioResponse, String> {
            self.asked.borrow_mut().push(url.to_string());
            self.answers
                .get(url)
                .cloned()
                .unwrap_or(Ok(ok(404, None, b"")))
        }
    }

    fn ok(status: u16, content_type: Option<&str>, body: &[u8]) -> AudioResponse {
        AudioResponse {
            status,
            content_type: content_type.map(String::from),
            body: body.to_vec(),
        }
    }

    fn query(term: &str, reading: Option<&str>) -> AudioQuery {
        AudioQuery {
            term: term.into(),
            reading: reading.map(String::from),
        }
    }

    const INU: &str = "https://assets.languagepod101.com/dictionary/japanese/audiomp3.php?kanji=%E7%8A%AC&kana=%E3%81%84%E3%81%AC";

    #[test]
    fn jpod101_query_matches_yomitan() {
        assert_eq!(jpod101_url(&query("犬", Some("いぬ"))), INU);
        let kana = "https://assets.languagepod101.com/dictionary/japanese/audiomp3.php?kana=%E3%81%93%E3%82%8C";
        assert_eq!(jpod101_url(&query("これ", None)), kana);
        assert_eq!(jpod101_url(&query("これ", Some("これ"))), kana);
        assert!(jpod101_url(&query("犬", None)).ends_with("?kanji=%E7%8A%AC"));
    }

    #[test]
    fn jpod101_clip_is_named_by_content() {
        let fake = Fake::new(&[(INU, Ok(ok(200, Some("audio/mpeg"), MP3)))]);
        let found = find_audio(
            &[AudioSource::JapanesePod101],
            &query("犬", Some("いぬ")),
            &fake,
        );
        let clips = found[0].result.clone().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].filename, clip_filename(MP3, "mp3"));
        assert!(
            clips[0].filename.starts_with("mata-audio-") && clips[0].filename.ends_with(".mp3")
        );
        assert_eq!(clips[0].data, MP3);
    }

    #[test]
    fn jpod101_placeholder_is_no_clip() {
        // The real placeholder is JapanesePod101's recording, kept out of the tree; any
        // body stands in for it once its hash is the "missing" one.
        let placeholder = ok(200, Some("audio/mpeg"), MP3);
        assert_eq!(
            jpod101_clip(placeholder.clone(), &sha256_hex(MP3)),
            Ok(Vec::new())
        );
        assert_eq!(
            jpod101_clip(placeholder, JPOD101_MISSING_SHA256).map(|c| c.len()),
            Ok(1)
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let fake = Fake::new(&[(INU, Ok(ok(200, Some("text/html"), b"<html>")))]);
        let found = find_audio(
            &[AudioSource::JapanesePod101],
            &query("犬", Some("いぬ")),
            &fake,
        );
        assert!(found[0].result.is_err(), "HTML is not audio");
    }

    #[test]
    fn failing_source_keeps_the_others() {
        let template = "https://audio.example/{term}/{reading}.mp3";
        let url = "https://audio.example/%E7%8A%AC/%E3%81%84%E3%81%AC.mp3";
        let fake = Fake::new(&[
            (INU, Err("offline".into())),
            (url, Ok(ok(200, Some("application/octet-stream"), MP3))),
        ]);
        let sources = [
            AudioSource::JapanesePod101,
            AudioSource::Url {
                name: "Mine".into(),
                template: template.into(),
            },
        ];
        let found = find_audio(&sources, &query("犬", Some("いぬ")), &fake);
        assert_eq!(found[0].result, Err("offline".to_string()));
        assert_eq!(found[1].source, "Mine");
        assert_eq!(found[1].result.as_ref().map(Vec::len), Ok(1));
    }

    #[test]
    fn json_source_fetches_each_entry() {
        let template = "http://box.tail:5050/?term={term}&reading={reading}";
        let list_url = "http://box.tail:5050/?term=%E7%8A%AC&reading=%E3%81%84%E3%81%AC";
        let list = r#"{"type":"audioSourceList","audioSources":[
            {"name":"NHK16","url":"/nhk16/inu.mp3"},
            {"name":"Forvo (x)","url":"https://forvo.example/inu.ogg"},
            {"name":"gone","url":"/missing.mp3"}]}"#;
        let fake = Fake::new(&[
            (
                list_url,
                Ok(ok(200, Some("application/json"), list.as_bytes())),
            ),
            (
                "http://box.tail:5050/nhk16/inu.mp3",
                Ok(ok(200, Some("audio/mpeg"), MP3)),
            ),
            (
                "https://forvo.example/inu.ogg",
                Ok(ok(200, None, b"OggS\x00 inu")),
            ),
        ]);
        let source = AudioSource::Json {
            name: "Local".into(),
            template: template.into(),
        };
        let found = find_audio(&[source], &query("犬", Some("いぬ")), &fake);
        let clips = found[0].result.clone().unwrap_or_else(|e| panic!("{e}"));
        let labels: Vec<_> = clips
            .iter()
            .map(|c| (c.label.as_deref(), c.filename.rsplit('.').next()))
            .collect();
        assert_eq!(
            labels,
            vec![
                (Some("NHK16"), Some("mp3")),
                (Some("Forvo (x)"), Some("ogg"))
            ]
        );
        assert_eq!(fake.asked.borrow().len(), 4);
    }

    #[test]
    fn targets_of_a_plain_notetype_are_its_audio_fields() -> MataResult<()> {
        use crate::collection::TemplateSpec;
        use crate::platform::DeterministicClock;
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let fields: Vec<String> = ["Front", "Sound", "Back"].map(String::from).to_vec();
        let template = TemplateSpec {
            name: "Card 1".into(),
            qfmt: "{{Front}}".into(),
            afmt: "{{Back}}".into(),
        };
        let notetype = col
            .create_notetype("Words", &fields, &[template], &clock)?
            .id;
        let sound = col.field_kinds(notetype)?[1].field_id;
        col.set_field_kind(notetype, sound, &FieldKind::Audio, &clock)?;
        let values = |front: &str| [front, "", ""].map(String::from).to_vec();
        let targets = col.word_audio_targets(notetype, &values(" <b>犬[いぬ]</b>"))?;
        assert_eq!(
            targets,
            vec![AudioTarget {
                field: 1,
                query: Some(query("犬", Some("いぬ")))
            }]
        );
        assert_eq!(
            col.word_audio_targets(notetype, &values("a &amp; b"))?[0].query,
            Some(query("a & b", None))
        );
        assert_eq!(
            col.word_audio_targets(notetype, &values(""))?,
            vec![AudioTarget {
                field: 1,
                query: None
            }]
        );
        assert!(col.word_audio_targets(notetype, &values("x")[..2]).is_err());
        Ok(())
    }

    #[test]
    fn rejects_what_is_not_a_lookup() {
        let fake = Fake::new(&[]);
        let bad = AudioSource::Url {
            name: "x".into(),
            template: "file:///etc/{term}".into(),
        };
        assert!(
            find_audio(&[bad], &query("犬", None), &fake)[0]
                .result
                .is_err()
        );
        assert!(
            find_audio(&[AudioSource::JapanesePod101], &query(" ", None), &fake)[0]
                .result
                .is_err()
        );
        assert!(fake.asked.borrow().is_empty());
        assert_eq!(resolve("http://h:1/x?y", "//evil/a.mp3").ok(), None);
        assert_eq!(
            resolve("http://h:1?q=/a", "/a.mp3").ok().as_deref(),
            Some("http://h:1/a.mp3")
        );
    }
}
