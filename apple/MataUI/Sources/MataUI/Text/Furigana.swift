import Foundation

public enum FuriganaSegment: Sendable, Hashable {
    case text(String)
    case ruby(base: String, reading: String)
}

/// Anki bracket furigana (`読[どく]書[しょ]`, `毎朝 食[た]べる`).
///
/// Reproduces upstream Anki's `FURIGANA` regex `" ?([^ >]+?)\[(.+?)\]"`
/// (rslib/src/template_filters.rs) by hand so native cards split text exactly where
/// Anki's `{{furigana:}}` filter does: the base runs back to the previous space,
/// `>` or previous match, one leading space is swallowed as a separator, and
/// `[sound:…]` matches are left untouched.
public enum Furigana {
    public static func parse(_ input: String) -> [FuriganaSegment] {
        let chars = Array(input.replacingOccurrences(of: "&nbsp;", with: " "))
        var segments: [FuriganaSegment] = []
        var pending = ""
        var start = 0

        func flushPending() {
            if !pending.isEmpty {
                segments.append(.text(pending))
                pending = ""
            }
        }

        while start < chars.count {
            guard let match = matchAt(chars, start) else {
                pending.append(chars[start])
                start += 1
                continue
            }
            let reading = String(chars[match.readingRange])
            if reading.hasPrefix("sound:") {
                pending.append(contentsOf: String(chars[start..<match.end]))
            } else {
                flushPending()
                segments.append(.ruby(base: String(chars[match.baseRange]), reading: reading))
            }
            start = match.end
        }
        flushPending()
        return segments
    }

    /// `{{kana:}}`: readings replace their bases.
    public static func kana(_ input: String) -> String {
        parse(input).map {
            switch $0 {
            case .text(let text): text
            case .ruby(_, let reading): reading
            }
        }.joined()
    }

    /// `{{kanji:}}`: bases only.
    public static func kanji(_ input: String) -> String {
        parse(input).map {
            switch $0 {
            case .text(let text): text
            case .ruby(let base, _): base
            }
        }.joined()
    }

    private struct Match {
        var baseRange: Range<Int>
        var readingRange: Range<Int>
        var end: Int
    }

    private static func matchAt(_ chars: [Character], _ start: Int) -> Match? {
        var baseStart = start
        if chars[baseStart] == " " {
            baseStart += 1
        }
        // Lazy base: try each '[' in turn; the base may itself contain '['.
        var cursor = baseStart
        while cursor < chars.count {
            let c = chars[cursor]
            if c == " " || c == ">" {
                return nil
            }
            if c == "[", cursor > baseStart, let readingEnd = readingEnd(chars, from: cursor + 1) {
                return Match(
                    baseRange: baseStart..<cursor,
                    readingRange: (cursor + 1)..<readingEnd,
                    end: readingEnd + 1
                )
            }
            cursor += 1
        }
        return nil
    }

    /// `(.+?)\]`: at least one non-newline character, then the next `]`.
    private static func readingEnd(_ chars: [Character], from readingStart: Int) -> Int? {
        guard readingStart < chars.count, !chars[readingStart].isNewline else { return nil }
        var index = readingStart + 1
        while index < chars.count {
            if chars[index].isNewline { return nil }
            if chars[index] == "]" { return index }
            index += 1
        }
        return nil
    }
}
