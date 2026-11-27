import Foundation
#if canImport(UIKit)
import UIKit
#endif

/// `mata-media://media/<filename>` URLs serve collection media to the web renderer.
///
/// The card document's base URL is `mata-media://media/`, so Anki's relative
/// `<img src="x.png">` resolves here without rewriting the template HTML.
public enum MediaURL {
    public static let scheme = "mata-media"
    public static let host = "media"
    public static let baseURL = URL(string: "\(scheme)://\(host)/")!

    /// Upstream Anki and `mata_core::MEDIA_FILENAME_BYTES_MAX` both cap names at 255 bytes.
    public static let filenameBytesMax = 255
    /// Reserved by `mata_core::FsMediaStore` for atomic-write staging files.
    static let stagingPrefix = ".mata_tmp."

    public static func url(for filename: String) -> URL? {
        guard isValidFilename(filename),
              let encoded = filename.addingPercentEncoding(withAllowedCharacters: pathComponentAllowed)
        else { return nil }
        return URL(string: "\(scheme)://\(host)/\(encoded)")
    }

    /// The media filename a request asks for, or `nil` if the URL could address
    /// anything other than one file directly inside the media folder.
    public static func filename(from url: URL) -> String? {
        guard url.scheme?.lowercased() == scheme, url.host?.lowercased() == host else { return nil }
        // Work on the raw (still percent-encoded) path so an encoded `%2F` cannot
        // smuggle a separator past the single-component check.
        let rawPath = URLComponents(url: url, resolvingAgainstBaseURL: false)?.percentEncodedPath ?? ""
        guard rawPath.hasPrefix("/") else { return nil }
        let encoded = rawPath.dropFirst()
        guard !encoded.contains("/"), let name = String(encoded).removingPercentEncoding else { return nil }
        return isValidFilename(name) ? name : nil
    }

    /// Mirrors `mata_core::validate_media_filename`.
    public static func isValidFilename(_ name: String) -> Bool {
        !name.trimmingCharacters(in: .whitespaces).isEmpty
            && name.utf8.count <= filenameBytesMax
            && name != "." && name != ".."
            && !name.hasPrefix(stagingPrefix)
            && !name.contains("/") && !name.contains("\\")
            && !name.unicodeScalars.contains { CharacterSet.controlCharacters.contains($0) }
    }

    static let pathComponentAllowed: CharacterSet = {
        var set = CharacterSet.urlPathAllowed
        set.remove(charactersIn: "/?#%")
        return set
    }()
}

/// Builds the self-contained HTML document for one card side.
public enum AnkiHTMLDocument {
    /// Links with this scheme are intercepted to play audio natively; WebKit never loads them.
    public static let soundScheme = "mata-sound"

    /// Script message carrying a tap's horizontal position (fraction of the width).
    public static let tapMessage = "mataTap"

    /// Reports taps on non-interactive card content to native code for the study tap
    /// zones. Runs after the card's own handlers (bubble phase) and ignores taps they
    /// claimed (`preventDefault`) or that hit links, controls and Lapis' tappable areas.
    static let tapScript = """
    document.addEventListener('click', function (e) {
      if (e.defaultPrevented) return;
      if (e.target.closest && e.target.closest('a, button, input, select, textarea, label, summary, details, audio, video, [onclick], [role="button"], .tappable')) return;
      var handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.\(tapMessage);
      if (handler) handler.postMessage(e.clientX / Math.max(1, window.innerWidth));
    });
    """

    /// Content Security Policy: inline template CSS/JS keeps working (Anki decks rely
    /// on it), but nothing can reach the network — every subresource must come from
    /// the media scheme or be inline.
    public static let contentSecurityPolicy =
        "default-src 'none'; img-src mata-media: data:; media-src mata-media:; "
        + "font-src mata-media: data:; style-src 'unsafe-inline' mata-media:; "
        + "script-src 'unsafe-inline' mata-media:; connect-src 'none'; frame-src 'none'; form-action 'none'"

    /// Classes Anki's own reviewers put on `<html>`; notetype CSS keys layouts off them
    /// (e.g. Lapis' `html.mobile` and `.mobile .info` phone layouts).
    @MainActor public static var platformClasses: String {
        #if os(iOS)
        UIDevice.current.userInterfaceIdiom == .pad ? "mobile ipad ios" : "mobile iphone ios"
        #elseif os(macOS)
        "mac"
        #else
        ""
        #endif
    }

    public static func build(
        bodyHTML: String,
        css: String,
        ord: Int,
        nightMode: Bool,
        platformClasses: String
    ) -> String {
        let bodyClass = nightMode ? "card card\(ord + 1) nightMode night_mode" : "card card\(ord + 1)"
        return """
        <!doctype html>
        <html class="\(platformClasses)">
        <head>
        <meta charset="utf-8">
        <meta http-equiv="Content-Security-Policy" content="\(contentSecurityPolicy)">
        <meta name="viewport" content="width=device-width, initial-scale=1">
        <style>
        .mata-sound { display: inline-block; text-decoration: none; font-size: 1.1em; padding: 0 0.25em; }
        \(css)
        </style>
        </head>
        <body class="\(bodyClass)">
        <div id="qa">\(replacingSoundTags(bodyHTML))</div>
        <script>\(tapScript)</script>
        </body>
        </html>
        """
    }

    /// `[sound:x]` → a play link handled natively (WebKit cannot autoplay reliably
    /// and Anki's own players are not available here).
    public static func replacingSoundTags(_ html: String) -> String {
        var out = html
        for name in AnkiFieldText.soundFilenames(in: html) {
            let link: String
            if let encoded = name.addingPercentEncoding(withAllowedCharacters: MediaURL.pathComponentAllowed),
               MediaURL.isValidFilename(name) {
                link = "<a class=\"mata-sound\" href=\"\(soundScheme)://play/\(encoded)\" aria-label=\"Play audio\">▶︎</a>"
            } else {
                link = ""
            }
            out = out.replacingOccurrences(of: "[sound:\(name)]", with: link)
        }
        return out
    }

    /// Filename from a `mata-sound://play/<name>` link.
    public static func soundFilename(from url: URL) -> String? {
        guard url.scheme?.lowercased() == soundScheme, url.host?.lowercased() == "play" else { return nil }
        let rawPath = URLComponents(url: url, resolvingAgainstBaseURL: false)?.percentEncodedPath ?? ""
        guard rawPath.hasPrefix("/") else { return nil }
        let encoded = rawPath.dropFirst()
        guard !encoded.contains("/"), let name = String(encoded).removingPercentEncoding,
              MediaURL.isValidFilename(name) else { return nil }
        return name
    }
}
