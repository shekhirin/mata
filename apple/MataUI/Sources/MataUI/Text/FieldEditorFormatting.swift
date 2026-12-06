import Foundation

/// Lightweight HTML & Cloze formatting actions for the native note editor.
public enum FieldFormatAction: Sendable, Hashable {
    case bold
    case italic
    case underline
    case strikethrough
    case code
    case clozeNext
    case clozeSame
    case clearFormatting
}

/// Pure-Swift HTML/Cloze formatting and media markup helpers for note fields.
public enum FieldEditorFormatting {
    private static let audioExtensions: Set<String> = [
        "mp3", "m4a", "wav", "ogg", "opus", "aac", "flac", "webm",
    ]

    /// Highest `cN` cloze index present in `text`, or `0` if none.
    public static func maxClozeIndex(in text: String) -> Int {
        guard let regex = try? NSRegularExpression(pattern: #"\{\{c([1-9][0-9]*)::"#) else {
            return 0
        }
        let ns = text as NSString
        let matches = regex.matches(in: text, range: NSRange(location: 0, length: ns.length))
        var maxIdx = 0
        for match in matches where match.numberOfRanges > 1 {
            let numStr = ns.substring(with: match.range(at: 1))
            if let value = Int(numStr) {
                maxIdx = max(maxIdx, value)
            }
        }
        return maxIdx
    }

    /// Next cloze number to insert (`maxClozeIndex + 1`, starting at 1).
    public static func nextClozeIndex(in text: String) -> Int {
        maxClozeIndex(in: text) + 1
    }

    /// Applies `action` to `text` (over `range` when non-empty, or the full text / appended
    /// snippet when `range` is `nil` or empty).
    public static func apply(
        _ action: FieldFormatAction,
        to text: String,
        range: Range<String.Index>? = nil
    ) -> String {
        if action == .clearFormatting {
            return stripInlineFormatting(text)
        }

        let (prefix, suffix): (String, String) = switch action {
        case .bold: ("<b>", "</b>")
        case .italic: ("<i>", "</i>")
        case .underline: ("<u>", "</u>")
        case .strikethrough: ("<s>", "</s>")
        case .code: ("<code>", "</code>")
        case .clozeNext: ("{{c\(nextClozeIndex(in: text))::", "}}")
        case .clozeSame: ("{{c\(max(1, maxClozeIndex(in: text)))::", "}}")
        case .clearFormatting: ("", "")
        }

        if let range, !range.isEmpty {
            var copy = text
            let selected = String(copy[range])
            copy.replaceSubrange(range, with: "\(prefix)\(selected)\(suffix)")
            return copy
        }

        if text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return "\(prefix)\(suffix)"
        }
        return "\(prefix)\(text)\(suffix)"
    }

    /// Strips inline styling tags (`b`, `strong`, `i`, `em`, `u`, `s`, `strike`, `del`,
    /// `code`, `span`, `font`, `mark`) while preserving text, `<br>`, `<img>`, and `[sound:…]`.
    public static func stripInlineFormatting(_ html: String) -> String {
        guard let regex = try? NSRegularExpression(
            pattern: #"</?(?:b|strong|i|em|u|s|strike|del|code|span|font|mark)(?:\s[^>]*)?>"#,
            options: [.caseInsensitive]
        ) else {
            return html
        }
        let range = NSRange(location: 0, length: (html as NSString).length)
        return regex.stringByReplacingMatches(in: html, range: range, withTemplate: "")
    }

    /// Produces a safe Anki media filename (no path separators or forbidden characters).
    public static func sanitizedMediaFilename(from url: URL) -> String {
        let raw = url.lastPathComponent
        let forbidden = CharacterSet(charactersIn: "/\\:*?\"<>|\u{0000}\u{001f}")
        let cleaned = raw.components(separatedBy: forbidden).joined(separator: "_")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return cleaned.isEmpty ? "attachment.bin" : cleaned
    }

    /// Anki field markup for an attached media file (`[sound:…]` for audio, `<img src="…">` otherwise).
    public static func mediaMarkup(for filename: String) -> String {
        let ext = (filename as NSString).pathExtension.lowercased()
        if audioExtensions.contains(ext) {
            return "[sound:\(filename)]"
        }
        let escaped = filename.replacingOccurrences(of: "\"", with: "&quot;")
        return "<img src=\"\(escaped)\">"
    }

    /// Returns `true` when `value` contains HTML tags that benefit from a rendered preview.
    public static func containsHTML(_ value: String) -> Bool {
        value.contains("<") && value.contains(">")
    }
}
