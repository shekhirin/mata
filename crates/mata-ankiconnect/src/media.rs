use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http::Uri;
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use mata_core::format::media::fold_key;
use mata_core::{
    Clock, Collection, MEDIA_FILE_BYTES_MAX, MediaIndexError, MediaStore, NotetypeRecord,
    validate_media_filename,
};
use md5::{Digest, Md5};

use crate::error::AnkiConnectError;
use crate::types::{MediaAttachmentInput, OneOrMany};

/// Maximum attempts to disambiguate a filename when `deleteExisting = false`.
pub const MEDIA_COLLISION_ATTEMPTS_MAX: usize = 10_000;

/// Abstraction over external media resolution (`url` and `path`) so deterministic
/// simulation and offline tests can avoid filesystem/network side effects.
pub trait MediaSourceFetcher: Send + Sync {
    fn fetch_url(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, AnkiConnectError>;
    fn read_path(&self, path: &str, max_bytes: usize) -> Result<Vec<u8>, AnkiConnectError>;
}

/// Deterministic in-memory `MediaSourceFetcher` for unit tests, `mata-sim`, and `mata-fuzz`.
#[derive(Debug, Default, Clone)]
pub struct MockMediaSourceFetcher {
    urls: BTreeMap<String, Vec<u8>>,
    paths: BTreeMap<String, Vec<u8>>,
}

impl MockMediaSourceFetcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_url(&mut self, url: impl Into<String>, bytes: impl Into<Vec<u8>>) {
        self.urls.insert(url.into(), bytes.into());
    }

    pub fn insert_path(&mut self, path: impl Into<String>, bytes: impl Into<Vec<u8>>) {
        self.paths.insert(path.into(), bytes.into());
    }
}

impl MediaSourceFetcher for MockMediaSourceFetcher {
    fn fetch_url(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, AnkiConnectError> {
        let Some(bytes) = self.urls.get(url) else {
            return Err(AnkiConnectError::InvalidMedia(format!(
                "mock media URL not found: {url}"
            )));
        };
        if bytes.len() > max_bytes {
            return Err(AnkiConnectError::BoundExceeded {
                name: "media_file_bytes",
                limit: max_bytes,
            });
        }
        Ok(bytes.clone())
    }

    fn read_path(&self, path: &str, max_bytes: usize) -> Result<Vec<u8>, AnkiConnectError> {
        let Some(bytes) = self.paths.get(path) else {
            return Err(AnkiConnectError::InvalidMedia(format!(
                "mock media path not found: {path}"
            )));
        };
        if bytes.len() > max_bytes {
            return Err(AnkiConnectError::BoundExceeded {
                name: "media_file_bytes",
                limit: max_bytes,
            });
        }
        Ok(bytes.clone())
    }
}

/// Local filesystem + plain HTTP/1.1 `MediaSourceFetcher` backed by `hyper_util`.
///
/// Rejects `https://` URLs with a clear typed error because the offline workspace
/// deliberately excludes TLS crates.
#[derive(Debug, Default, Clone, Copy)]
pub struct HttpMediaSourceFetcher;

impl HttpMediaSourceFetcher {
    pub fn new() -> Self {
        Self
    }
}

impl MediaSourceFetcher for HttpMediaSourceFetcher {
    fn fetch_url(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, AnkiConnectError> {
        let uri: Uri = url.parse().map_err(|err| {
            AnkiConnectError::InvalidMedia(format!("invalid media url '{url}': {err}"))
        })?;

        match uri.scheme_str() {
            Some("http") => {}
            Some("https") => {
                return Err(AnkiConnectError::InvalidMedia(
                    "https:// media URLs are unsupported in offline mode; use data, path, or http://"
                        .to_string(),
                ));
            }
            Some(other) => {
                return Err(AnkiConnectError::InvalidMedia(format!(
                    "unsupported media url scheme '{other}'"
                )));
            }
            None => {
                return Err(AnkiConnectError::InvalidMedia(format!(
                    "media url '{url}' is missing a scheme"
                )));
            }
        }

        let run_fetch = move || -> Result<Vec<u8>, AnkiConnectError> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
                .map_err(|err| {
                    AnkiConnectError::Storage(format!("tokio runtime init failed: {err}"))
                })?;

            rt.block_on(async move {
                let client = Client::builder(TokioExecutor::new()).build_http::<Empty<Bytes>>();
                let mut response = client.get(uri).await.map_err(|err| {
                    AnkiConnectError::InvalidMedia(format!("failed to fetch media url: {err}"))
                })?;

                if !response.status().is_success() {
                    return Err(AnkiConnectError::InvalidMedia(format!(
                        "media url returned HTTP status {}",
                        response.status()
                    )));
                }

                let mut out = Vec::new();
                while let Some(frame_res) = response.body_mut().frame().await {
                    let frame = frame_res.map_err(|err| {
                        AnkiConnectError::InvalidMedia(format!("failed reading media body: {err}"))
                    })?;
                    if let Ok(chunk) = frame.into_data() {
                        if out.len().saturating_add(chunk.len()) > max_bytes {
                            return Err(AnkiConnectError::BoundExceeded {
                                name: "media_file_bytes",
                                limit: max_bytes,
                            });
                        }
                        out.extend_from_slice(&chunk);
                    }
                }
                Ok(out)
            })
        };

        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| {
                let handle = scope.spawn(run_fetch);
                match handle.join() {
                    Ok(res) => res,
                    Err(_) => Err(AnkiConnectError::Storage(
                        "media fetch worker thread panicked".to_string(),
                    )),
                }
            })
        } else {
            run_fetch()
        }
    }

    fn read_path(&self, path: &str, max_bytes: usize) -> Result<Vec<u8>, AnkiConnectError> {
        let file = File::open(path).map_err(|err| {
            AnkiConnectError::InvalidMedia(format!("cannot open '{path}': {err}"))
        })?;
        let cap = max_bytes.saturating_add(1) as u64;
        let mut buf = Vec::new();
        file.take(cap).read_to_end(&mut buf).map_err(|err| {
            AnkiConnectError::InvalidMedia(format!("cannot read '{path}': {err}"))
        })?;
        if buf.len() > max_bytes {
            return Err(AnkiConnectError::BoundExceeded {
                name: "media_file_bytes",
                limit: max_bytes,
            });
        }
        Ok(buf)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Audio,
    Picture,
    Video,
}

#[derive(Debug, Clone)]
pub struct PreparedMediaWrite {
    pub filename: String,
    pub bytes: Vec<u8>,
}

/// Computes lowercase 32-character hexadecimal MD5 digest for AnkiConnect `skipHash`.
pub fn md5_hex(bytes: &[u8]) -> String {
    let digest = Md5::digest(bytes);
    let mut hex = String::with_capacity(32);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn resolve_media_bytes(
    fetcher: &dyn MediaSourceFetcher,
    data: Option<&str>,
    path: Option<&str>,
    url: Option<&str>,
) -> Result<Vec<u8>, AnkiConnectError> {
    if let Some(b64) = data {
        let decoded = STANDARD.decode(b64.trim()).map_err(|err| {
            AnkiConnectError::InvalidMedia(format!("invalid base64 media data: {err}"))
        })?;
        if decoded.len() > MEDIA_FILE_BYTES_MAX {
            return Err(AnkiConnectError::BoundExceeded {
                name: "media_file_bytes",
                limit: MEDIA_FILE_BYTES_MAX,
            });
        }
        return Ok(decoded);
    }
    if let Some(path_str) = path {
        return fetcher.read_path(path_str, MEDIA_FILE_BYTES_MAX);
    }
    if let Some(url_str) = url {
        return fetcher.fetch_url(url_str, MEDIA_FILE_BYTES_MAX);
    }
    Err(AnkiConnectError::InvalidMedia(
        "media request requires one of 'data', 'path', or 'url'".to_string(),
    ))
}

fn should_skip_by_hash(bytes: &[u8], skip_hash: Option<&str>) -> bool {
    let Some(expected) = skip_hash else {
        return false;
    };
    let trimmed = expected.trim();
    if trimmed.is_empty() {
        return false;
    }
    md5_hex(bytes).eq_ignore_ascii_case(trimmed)
}

/// Whether `name` would land on a file already in use: on disk, planned by this request,
/// or (by letter case or Unicode normalization) a different indexed or planned name.
fn name_taken(
    col: &Collection,
    media: &dyn MediaStore,
    name: &str,
    planned_folds: &BTreeMap<String, String>,
) -> Result<bool, AnkiConnectError> {
    if planned_folds.contains_key(&fold_key(name)) || media.get_media(name)?.is_some() {
        return Ok(true);
    }
    match col.check_media_name(name) {
        Ok(()) => Ok(false),
        Err(MediaIndexError::NameCollision(_)) => Ok(true),
        Err(err) => Err(err.into()),
    }
}

/// Refuses `name` if it is one file with an existing or planned name of different spelling.
fn require_distinct_name(
    col: &Collection,
    name: &str,
    planned_folds: &BTreeMap<String, String>,
) -> Result<(), AnkiConnectError> {
    if let Some(existing) = planned_folds.get(&fold_key(name))
        && existing != name
    {
        return Err(AnkiConnectError::from(MediaIndexError::NameCollision(
            mata_core::MediaNameCollision {
                name: name.to_string(),
                existing: existing.clone(),
            },
        )));
    }
    col.check_media_name(name)?;
    Ok(())
}

/// The name a write lands under. With `delete_existing` the requested name is kept and a
/// different spelling of an existing file is refused; without it any taken name,
/// including such a spelling, moves to the first free `_N` variant.
fn resolve_target_filename(
    col: &Collection,
    media: &dyn MediaStore,
    requested: &str,
    delete_existing: bool,
    planned_folds: &BTreeMap<String, String>,
) -> Result<String, AnkiConnectError> {
    validate_media_filename(requested)?;
    if delete_existing {
        require_distinct_name(col, requested, planned_folds)?;
        return Ok(requested.to_string());
    }

    if !name_taken(col, media, requested, planned_folds)? {
        return Ok(requested.to_string());
    }

    let (stem, ext) = match requested.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (requested, None),
    };

    for idx in 1..=MEDIA_COLLISION_ATTEMPTS_MAX {
        let candidate = match ext {
            Some(e) => format!("{stem}_{idx}.{e}"),
            None => format!("{stem}_{idx}"),
        };
        validate_media_filename(&candidate)?;
        if !name_taken(col, media, &candidate, planned_folds)? {
            return Ok(candidate);
        }
    }

    Err(AnkiConnectError::BoundExceeded {
        name: "media_collision_attempts",
        limit: MEDIA_COLLISION_ATTEMPTS_MAX,
    })
}

/// Characters upstream's media writer strips from a name (`MEDIA_ILLEGAL_CHARACTERS`).
const MEDIA_ILLEGAL_CHARACTERS: &[char] = &[
    '[', ']', '>', '<', ':', '"', '/', '?', '*', '^', '\\', '|', '\0', '\r', '\n',
];

/// The name upstream stores an incoming file under: the basename of what the client sent
/// (GSM passes full paths), minus illegal characters, NFC-normalized. Anki desktop takes
/// the host basename, which on macOS and Linux splits on `/` only.
pub fn legacy_media_name(filename: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let base = filename.rsplit('/').next().unwrap_or(filename);
    base.nfc()
        .filter(|c| !MEDIA_ILLEGAL_CHARACTERS.contains(c))
        .collect()
}

/// Upstream's check on names that address an existing file (and on list patterns).
pub fn require_media_basename(filename: &str) -> Result<(), AnkiConnectError> {
    if filename == "." || filename == ".." || filename.contains(['/', '\\', '\0']) {
        return Err(AnkiConnectError::InvalidMedia(
            "Expected a media basename.".to_string(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn store_media_file(
    col: &mut Collection,
    media: &mut dyn MediaStore,
    clock: &dyn Clock,
    fetcher: &dyn MediaSourceFetcher,
    filename: &str,
    data: Option<&str>,
    path: Option<&str>,
    url: Option<&str>,
    skip_hash: Option<&str>,
    delete_existing: bool,
) -> Result<String, AnkiConnectError> {
    let filename = &legacy_media_name(filename);
    validate_media_filename(filename)?;
    let bytes = resolve_media_bytes(fetcher, data, path, url)?;
    if should_skip_by_hash(&bytes, skip_hash) {
        return Ok(filename.to_string());
    }
    let target = resolve_target_filename(col, media, filename, delete_existing, &BTreeMap::new())?;
    col.store_media(media, &target, &bytes, clock)?;
    Ok(target)
}

pub fn retrieve_media_file(
    media: &dyn MediaStore,
    filename: &str,
) -> Result<Option<String>, AnkiConnectError> {
    // Upstream takes the basename first, so a path retrieves its last component.
    let filename = filename.rsplit('/').next().unwrap_or(filename);
    require_media_basename(filename)?;
    validate_media_filename(filename)?;
    let Some(bytes) = media.get_media(filename)? else {
        return Ok(None);
    };
    Ok(Some(STANDARD.encode(bytes)))
}

pub fn delete_media_file(
    col: &mut Collection,
    media: &mut dyn MediaStore,
    clock: &dyn Clock,
    filename: &str,
) -> Result<(), AnkiConnectError> {
    require_media_basename(filename)?;
    validate_media_filename(filename)?;
    let _ = col.remove_media(media, filename, clock)?;
    Ok(())
}

pub fn get_media_files_names(
    media: &dyn MediaStore,
    pattern: &str,
) -> Result<Vec<String>, AnkiConnectError> {
    require_media_basename(pattern)?;
    let all = media.list_media()?;
    Ok(all
        .into_iter()
        .filter(|name| glob_matches(pattern, name))
        .collect())
}

/// Validates and stages note media attachments without mutating `media` or `Collection`.
///
/// Updates `ordered_fields` in-place with `[sound:<name>]` (`Audio`/`Video`) or
/// `<img src="<name>">` (`Picture`) tags for non-skipped attachments.
#[allow(clippy::too_many_arguments)]
pub fn prepare_note_attachments(
    col: &Collection,
    media: &dyn MediaStore,
    fetcher: &dyn MediaSourceFetcher,
    notetype: &NotetypeRecord,
    audio: Option<OneOrMany<MediaAttachmentInput>>,
    picture: Option<OneOrMany<MediaAttachmentInput>>,
    video: Option<OneOrMany<MediaAttachmentInput>>,
    ordered_fields: &mut [String],
) -> Result<Vec<PreparedMediaWrite>, AnkiConnectError> {
    let mut staged = Vec::new();
    // Fold key to planned name: a request naming one file two ways is refused like a
    // collision with the folder.
    let mut planned_folds = BTreeMap::new();

    let groups = [
        (AttachmentKind::Audio, audio),
        (AttachmentKind::Picture, picture),
        (AttachmentKind::Video, video),
    ];

    for (kind, group) in groups {
        let Some(items) = group else {
            continue;
        };
        for mut item in items.into_vec() {
            item.filename = legacy_media_name(&item.filename);
            validate_media_filename(&item.filename)?;
            let bytes = resolve_media_bytes(
                fetcher,
                item.data.as_deref(),
                item.path.as_deref(),
                item.url.as_deref(),
            )?;

            if should_skip_by_hash(&bytes, item.skip_hash.as_deref()) {
                continue;
            }

            let delete_existing = item.delete_existing.unwrap_or(true);
            let target_name = resolve_target_filename(
                col,
                media,
                &item.filename,
                delete_existing,
                &planned_folds,
            )?;
            planned_folds.insert(fold_key(&target_name), target_name.clone());

            let embedded_tag = match kind {
                AttachmentKind::Audio | AttachmentKind::Video => format!("[sound:{target_name}]"),
                AttachmentKind::Picture => format!("<img src=\"{target_name}\">"),
            };

            if let Some(target_fields) = item.fields {
                for field_name in target_fields.into_vec() {
                    if let Some(pos) = notetype.fields.iter().position(|f| f == &field_name) {
                        ordered_fields[pos].push_str(&embedded_tag);
                    }
                }
            }

            staged.push(PreparedMediaWrite {
                filename: target_name,
                bytes,
            });
        }
    }

    Ok(staged)
}

pub fn apply_note_attachments(
    col: &mut Collection,
    media: &mut dyn MediaStore,
    clock: &dyn Clock,
    writes: Vec<PreparedMediaWrite>,
) -> Result<(), AnkiConnectError> {
    for write in writes {
        col.store_media(media, &write.filename, &write.bytes, clock)?;
    }
    Ok(())
}

/// Iterative fnmatch-compatible glob matcher supporting `*`, `?`, and `[...]` / `[!...]` classes.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();

    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < txt.len() {
        if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < pat.len() && pat[pi] == '?' {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '[' {
            if let Some((matched, next_pi)) = match_char_class(&pat, pi, txt[ti]) {
                if matched {
                    pi = next_pi;
                    ti += 1;
                    continue;
                }
            } else if pat[pi] == txt[ti] {
                pi += 1;
                ti += 1;
                continue;
            }
            if let Some(sp) = star_pi {
                star_ti += 1;
                ti = star_ti;
                pi = sp + 1;
            } else {
                return false;
            }
        } else if pi < pat.len() && pat[pi] == txt[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_char_class(pat: &[char], open_idx: usize, ch: char) -> Option<(bool, usize)> {
    let mut idx = open_idx + 1;
    if idx >= pat.len() {
        return None;
    }

    let negated = pat[idx] == '!' || pat[idx] == '^';
    if negated {
        idx += 1;
    }

    let first_content = idx;
    let mut matched = false;

    while idx < pat.len() {
        if pat[idx] == ']' && idx > first_content {
            let final_match = if negated { !matched } else { matched };
            return Some((final_match, idx + 1));
        }
        if idx + 2 < pat.len() && pat[idx + 1] == '-' && pat[idx + 2] != ']' {
            let start = pat[idx];
            let end = pat[idx + 2];
            if start <= ch && ch <= end {
                matched = true;
            }
            idx += 3;
        } else {
            if pat[idx] == ch {
                matched = true;
            }
            idx += 1;
        }
    }

    None
}
