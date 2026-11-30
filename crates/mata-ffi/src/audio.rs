//! Word-audio lookup ([`mata_core::audio`]) for the apps' "Find Audio".
//!
//! Lookups never touch the collection, so they run on a thread of their own: a slow
//! source must not hold the worker that study and editing queue behind. Swift fetches
//! with `URLSession` through [`AudioHttpFetch`], blocking that thread, as sync does.

use std::sync::Arc;

use mata_core::audio::{self, AudioFetch, AudioQuery, AudioResponse, AudioSource};

use crate::collection::MataCollection;
use crate::error::{FfiResult, MataFfiError};
use crate::sync::{HttpResponse, on_thread};

/// Blocking HTTP GET following redirects. Called off the main thread. Return an error only
/// when no HTTP response was received.
#[uniffi::export(with_foreign)]
pub trait AudioHttpFetch: Send + Sync {
    fn get(&self, url: String) -> Result<HttpResponse, MataFfiError>;
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AudioSourceConfig {
    JapanesePod101,
    /// Answers with audio; `{term}` and `{reading}` are filled in.
    Url {
        name: String,
        template: String,
    },
    /// Answers with Yomitan's `audioSourceList` JSON (Local Audio Server, Mata server).
    Json {
        name: String,
        template: String,
    },
}

/// A field that can take the word's pronunciation; `term` is None while the note has no
/// word to look up.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct WordAudioTarget {
    pub field_ord: u32,
    pub term: Option<String>,
    pub reading: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AudioCandidate {
    pub source: String,
    pub label: Option<String>,
    /// Content-addressed, so storing it twice keeps one file.
    pub filename: String,
    pub data: Vec<u8>,
}

/// What a source answered: clips (possibly none), or why it could not be asked.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AudioSourceResult {
    pub source: String,
    pub candidates: Vec<AudioCandidate>,
    pub error: Option<String>,
}

/// Asks `sources` in order for recordings of `term`.
#[uniffi::export]
pub async fn find_word_audio(
    sources: Vec<AudioSourceConfig>,
    term: String,
    reading: Option<String>,
    fetch: Arc<dyn AudioHttpFetch>,
) -> FfiResult<Vec<AudioSourceResult>> {
    on_thread("mata-audio-lookup", move || {
        let sources: Vec<AudioSource> = sources.into_iter().map(source).collect();
        let found = audio::find_audio(&sources, &AudioQuery { term, reading }, &Fetch(fetch));
        Ok(found.into_iter().map(result).collect())
    })
    .await
}

#[uniffi::export]
impl MataCollection {
    /// Where word audio goes in a note of `notetype_id` with these (possibly unsaved)
    /// field values; empty when the notetype has no audio field.
    pub async fn word_audio_targets(
        &self,
        notetype_id: i64,
        fields: Vec<String>,
    ) -> FfiResult<Vec<WordAudioTarget>> {
        self.worker
            .call(move |state| {
                let targets = state.col.word_audio_targets(notetype_id, &fields)?;
                targets
                    .into_iter()
                    .map(|t| {
                        Ok(WordAudioTarget {
                            field_ord: u32::try_from(t.field).map_err(|_| {
                                MataFfiError::invalid(format!("field ord {}", t.field))
                            })?,
                            reading: t.query.as_ref().and_then(|q| q.reading.clone()),
                            term: t.query.map(|q| q.term),
                        })
                    })
                    .collect()
            })
            .await
    }
}

struct Fetch(Arc<dyn AudioHttpFetch>);

impl AudioFetch for Fetch {
    fn get(&self, url: &str) -> Result<AudioResponse, String> {
        let response = self.0.get(url.to_string()).map_err(|e| e.to_string())?;
        let content_type = response
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-type"))
            .map(|h| h.value.clone());
        Ok(AudioResponse {
            status: response.status,
            content_type,
            body: response.body,
        })
    }
}

fn source(config: AudioSourceConfig) -> AudioSource {
    match config {
        AudioSourceConfig::JapanesePod101 => AudioSource::JapanesePod101,
        AudioSourceConfig::Url { name, template } => AudioSource::Url { name, template },
        AudioSourceConfig::Json { name, template } => AudioSource::Json { name, template },
    }
}

fn result(found: audio::SourceAudio) -> AudioSourceResult {
    let source = found.source;
    match found.result {
        Ok(clips) => AudioSourceResult {
            candidates: clips
                .into_iter()
                .map(|c| AudioCandidate {
                    source: source.clone(),
                    label: c.label,
                    filename: c.filename,
                    data: c.data,
                })
                .collect(),
            source,
            error: None,
        },
        Err(error) => AudioSourceResult {
            source,
            candidates: Vec::new(),
            error: Some(error),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::HttpHeader;

    struct Canned;

    impl AudioHttpFetch for Canned {
        fn get(&self, url: String) -> Result<HttpResponse, MataFfiError> {
            if url.contains("offline") {
                return Err(MataFfiError::Network {
                    message: "offline".into(),
                });
            }
            Ok(HttpResponse {
                status: 200,
                headers: vec![HttpHeader {
                    name: "Content-Type".into(),
                    value: "audio/mpeg".into(),
                }],
                body: b"ID3 clip".to_vec(),
            })
        }
    }

    #[tokio::test]
    async fn lookup_runs_every_source_off_the_caller() -> FfiResult<()> {
        let sources = vec![
            AudioSourceConfig::JapanesePod101,
            AudioSourceConfig::Url {
                name: "Down".into(),
                template: "https://offline.example/{term}".into(),
            },
        ];
        let found =
            find_word_audio(sources, "犬".into(), Some("いぬ".into()), Arc::new(Canned)).await?;
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].candidates.len(), 1);
        assert!(found[0].candidates[0].filename.ends_with(".mp3"));
        assert_eq!(found[0].candidates[0].source, "JapanesePod101");
        assert_eq!(
            (found[1].source.as_str(), found[1].candidates.len()),
            ("Down", 0)
        );
        assert!(
            found[1]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("offline"))
        );
        Ok(())
    }
}
