import Foundation

/// Helpers for turning Anki field HTML into what native renderers need.
public enum AnkiFieldText {
    /// `[sound:x]` and `<img src="x">` references, in document order.
    public static func mediaReferences(in field: String) -> [MediaReference] {
        var refs: [(String.Index, MediaReference)] = []
        for name in soundFilenames(in: field) {
            if let range = field.range(of: "[sound:\(name)]") {
                refs.append((range.lowerBound, .sound(name)))
            }
        }
        var searchStart = field.startIndex
        while let tagRange = field.range(of: "<img", options: .caseInsensitive, range: searchStart..<field.endIndex) {
            let tagEnd = field.range(of: ">", range: tagRange.upperBound..<field.endIndex)?.lowerBound ?? field.endIndex
            if let src = attribute("src", in: field[tagRange.upperBound..<tagEnd]) {
                refs.append((tagRange.lowerBound, .image(src)))
            }
            searchStart = tagEnd
        }
        return refs.sorted { $0.0 < $1.0 }.map(\.1)
    }

    public static func soundFilenames(in field: String) -> [String] {
        var names: [String] = []
        var rest = field[...]
        while let open = rest.range(of: "[sound:") {
            guard let close = rest.range(of: "]", range: open.upperBound..<rest.endIndex) else { break }
            let name = String(rest[open.upperBound..<close.lowerBound])
            if !name.isEmpty {
                names.append(name)
            }
            rest = rest[close.upperBound...]
        }
        return names
    }

    /// Visible text: sound tags removed, block/line breaks kept, tags stripped,
    /// common entities decoded. List items become bullet lines so Yomitan
    /// glossaries stay readable without a web view.
    public static func plainText(_ html: String) -> String {
        var text = removingSoundTags(html)
        for (pattern, replacement) in [
            ("<br>", "\n"), ("<br/>", "\n"), ("<br />", "\n"),
            ("</div>", "\n"), ("</p>", "\n"), ("</li>", "\n"), ("<li>", "• "),
        ] {
            text = text.replacingOccurrences(of: pattern, with: replacement, options: .caseInsensitive)
        }
        text = stripTags(text)
        text = decodeEntities(text)
        let lines = text.components(separatedBy: "\n").map { $0.trimmingCharacters(in: .whitespaces) }
        return lines.filter { !$0.isEmpty }.joined(separator: "\n")
    }

    public static func removingSoundTags(_ html: String) -> String {
        var out = html
        for name in soundFilenames(in: html) {
            out = out.replacingOccurrences(of: "[sound:\(name)]", with: "")
        }
        return out
    }

    /// Tags whose meaning survives conversion to native text. Fields using
    /// anything else (tables, scripts, styled layouts) go to the web renderer so
    /// nothing the user authored is silently dropped.
    /// Tags the native renderers reproduce faithfully. HTML `<ruby>` is deliberately
    /// absent: native views only understand Anki's bracket furigana (`漢字[かんじ]`) and
    /// would flatten `<ruby>彼<rt>かれ</rt></ruby>` to "彼かれ".
    static let simpleTags: Set<String> = ["br", "b", "i", "u", "em", "strong", "span", "div", "p", "img", "font"]

    public static func isSimpleHTML(_ html: String) -> Bool {
        var rest = html[...]
        while let open = rest.firstIndex(of: "<") {
            let afterOpen = rest.index(after: open)
            guard let close = rest[afterOpen...].firstIndex(of: ">") else { return true }
            let name = rest[afterOpen..<close]
                .trimmingCharacters(in: CharacterSet(charactersIn: "/ "))
                .prefix { $0.isLetter }
                .lowercased()
            if !name.isEmpty, !simpleTags.contains(name) {
                return false
            }
            rest = rest[rest.index(after: close)...]
        }
        return true
    }

    static func stripTags(_ html: String) -> String {
        var out = ""
        var inTag = false
        for c in html {
            if c == "<" {
                inTag = true
            } else if c == ">", inTag {
                inTag = false
            } else if !inTag {
                out.append(c)
            }
        }
        return out
    }

    static func decodeEntities(_ text: String) -> String {
        var out = text
        for (entity, value) in [("&nbsp;", " "), ("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#39;", "'"), ("&amp;", "&")] {
            out = out.replacingOccurrences(of: entity, with: value)
        }
        return out
    }

    static func attribute(_ name: String, in tag: Substring) -> String? {
        guard let nameRange = tag.range(of: "\(name)=", options: .caseInsensitive) else { return nil }
        var rest = tag[nameRange.upperBound...]
        guard let quote = rest.first else { return nil }
        if quote == "\"" || quote == "'" {
            rest = rest.dropFirst()
            guard let end = rest.firstIndex(of: quote) else { return nil }
            return decodeEntities(String(rest[..<end]))
        }
        let end = rest.firstIndex { $0 == " " || $0 == "/" } ?? rest.endIndex
        return decodeEntities(String(rest[..<end]))
    }
}
