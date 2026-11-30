//! Field text normalisation used for `notes.sfld`, `notes.csum`, duplicate checks and the
//! empty-note check. These bytes are compared against values written by upstream Anki
//! (sync, `.apkg` import, AnkiConnect duplicate detection), so every rule here mirrors
//! upstream's observable behaviour exactly, including its quirks:
//!
//! - media tags (`<img src=..>`, `<audio>`, `<video>`, `<object data=..>`, `<source>`) are
//!   replaced by their filename padded with one space on each side;
//! - comments, `<style>`/`<script>` blocks and every other tag are removed;
//! - `[sound:...]` references are plain text and are kept verbatim;
//! - entities are decoded with the full HTML entity table, and a decoded no-break space
//!   becomes a normal space; text whose entities fail to decode is left untouched;
//! - no trimming: surrounding whitespace is significant to the checksum.

use std::sync::LazyLock;

use regex::Regex;

fn static_regex(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("static regex must compile: {err}"))
}

/// Tags removed outright. Comments and style/script blocks go first so their bodies are
/// dropped along with the tags; the final alternative is any other tag.
static HTML: LazyLock<Regex> = LazyLock::new(|| {
    static_regex(concat!(
        "(?si)",
        r"(<!--.*?-->)|(<style.*?>.*?</style>)|(<script.*?>.*?</script>)",
        r"|(<.*?>)",
    ))
});

/// A media tag and the filename in its `src`/`data` attribute: group 1 double-quoted,
/// group 2 single-quoted, group 3 unquoted.
static MEDIA_TAG: LazyLock<Regex> = LazyLock::new(|| {
    static_regex(
        r#"(?xsi)
            <\b(?:img|audio|video|object|source)\b
            # attribute text before src/data; quoted values may contain `>`
            (?: [^>] | "[^"]+?" | '[^']+?' )+?
            \b(?:src|data)\b=
            (?:
                "([^"]+?)" [^>]*>
              | '([^']+?)' [^>]*>
              | ([^\x20>]+?) (?: \x20[^>]*> | > )
            )
        "#,
    )
});

/// Normalises a field the way upstream derives `sfld`/`csum` from it.
pub fn strip_html_preserving_media_filenames(html: &str) -> String {
    let with_filenames = MEDIA_TAG.replace_all(html, " ${1}${2}${3} ");
    let without_tags = HTML.replace_all(&with_filenames, "");
    decode_entities(&without_tags)
}

/// Upstream `strip_html_preserving_entities`: tags, comments and style/script blocks removed.
pub(crate) fn strip_html_preserving_entities(html: &str) -> String {
    HTML.replace_all(html, "").into_owned()
}

/// Upstream `strip_html`, the `{{text:}}` filter: tags removed, then entities decoded.
pub(crate) fn strip_html(html: &str) -> String {
    decode_entities(&strip_html_preserving_entities(html))
}

/// Decodes HTML entities. Upstream leaves the input unchanged when any entity in it is
/// malformed, rather than decoding the well-formed ones, so this does the same.
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    match htmlescape::decode_html(text) {
        Ok(decoded) => decoded.replace('\u{a0}', " "),
        Err(_) => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tags_and_blocks() {
        assert_eq!(strip_html_preserving_media_filenames("test"), "test");
        assert_eq!(strip_html_preserving_media_filenames("t<b>e</b>st"), "test");
        assert_eq!(
            strip_html_preserving_media_filenames("so<SCRIPT>t<b>e</b>st</script>me"),
            "some"
        );
        assert_eq!(
            strip_html_preserving_media_filenames("a<style type=x>p{}</style>b<!-- c -->d"),
            "abd"
        );
        assert_eq!(strip_html_preserving_media_filenames("<html>"), "");
        assert_eq!(
            strip_html_preserving_media_filenames("<div><b>食べる</b></div>"),
            "食べる"
        );
    }

    #[test]
    fn preserves_media_filenames_with_padding() {
        assert_eq!(
            strip_html_preserving_media_filenames("<img src=foo.jpg>"),
            " foo.jpg "
        );
        assert_eq!(
            strip_html_preserving_media_filenames("<img src='foo.jpg'><html>"),
            " foo.jpg "
        );
        assert_eq!(
            strip_html_preserving_media_filenames(r#"x<img alt="a>b" src="p q.png" />y"#),
            "x p q.png y"
        );
        assert_eq!(
            strip_html_preserving_media_filenames("<IMG SRC=a.png width=3>"),
            " a.png "
        );
        assert_eq!(
            strip_html_preserving_media_filenames(r#"<object data="clip.swf"></object>"#),
            " clip.swf "
        );
        assert_eq!(
            strip_html_preserving_media_filenames(r#"<audio src="a&amp;b.mp3">"#),
            " a&b.mp3 "
        );
        // Not a media element: removed like any other tag.
        assert_eq!(
            strip_html_preserving_media_filenames(r#"<a href="x.png">l</a>"#),
            "l"
        );
    }

    #[test]
    fn keeps_sound_tags_verbatim() {
        assert_eq!(
            strip_html_preserving_media_filenames("食べる[sound:eat.mp3]"),
            "食べる[sound:eat.mp3]"
        );
        assert_eq!(
            strip_html_preserving_media_filenames("<b>x</b>[sound:a b.mp3]"),
            "x[sound:a b.mp3]"
        );
    }

    #[test]
    fn decodes_entities_like_upstream() {
        assert_eq!(strip_html_preserving_media_filenames("a&amp;b"), "a&b");
        assert_eq!(strip_html_preserving_media_filenames("a&nbsp;b"), "a b");
        assert_eq!(
            strip_html_preserving_media_filenames("&eacute;&#x41;&#66;"),
            "éAB"
        );
        assert_eq!(strip_html_preserving_media_filenames("&lt;b&gt;"), "<b>");
        // A raw no-break space without any entity is not touched.
        assert_eq!(
            strip_html_preserving_media_filenames("a\u{a0}b"),
            "a\u{a0}b"
        );
        // One malformed entity leaves the whole text undecoded.
        assert_eq!(
            strip_html_preserving_media_filenames("&amp; &bogus;"),
            "&amp; &bogus;"
        );
        assert_eq!(strip_html_preserving_media_filenames("R&D"), "R&D");
    }

    #[test]
    fn does_not_trim_or_collapse_whitespace() {
        assert_eq!(
            strip_html_preserving_media_filenames("  a <br> b  "),
            "  a  b  "
        );
        assert_eq!(strip_html_preserving_media_filenames("a\nb"), "a\nb");
    }
}
