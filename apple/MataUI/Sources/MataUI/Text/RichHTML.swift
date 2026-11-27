import Foundation

// MARK: - DOM

/// A tolerant HTML tree for the field markup mining tools write (Yomitan structured
/// content, Lapis/Kaishi sentences). Not a general HTML parser: unknown tags keep their
/// children, stray end tags are ignored, and unclosed elements close at their parent.
public indirect enum HTMLNode: Sendable, Hashable {
    case text(String)
    case element(tag: String, attributes: [String: String], children: [HTMLNode])

    var tag: String? {
        if case .element(let tag, _, _) = self { tag } else { nil }
    }

    var attributes: [String: String] {
        if case .element(_, let attributes, _) = self { attributes } else { [:] }
    }

    var children: [HTMLNode] {
        if case .element(_, _, let children) = self { children } else { [] }
    }

    /// Plain text content, ruby readings excluded.
    var textContent: String {
        switch self {
        case .text(let text): text
        case .element(let tag, _, let children):
            tag == "rt" || tag == "rp" ? "" : children.map(\.textContent).joined()
        }
    }

    func descendants(where predicate: (HTMLNode) -> Bool) -> [HTMLNode] {
        var found: [HTMLNode] = []
        for child in children {
            if predicate(child) { found.append(child) }
            found += child.descendants(where: predicate)
        }
        return found
    }
}

public enum HTMLParser {
    static let voidTags: Set<String> = ["br", "img", "hr", "meta", "link", "input", "source", "wbr"]
    /// Content dropped with its element: styling and code never show as text.
    static let rawTextTags: Set<String> = ["style", "script"]

    public static func parse(_ html: String) -> [HTMLNode] {
        var stack: [(tag: String, attributes: [String: String], children: [HTMLNode])] = [("#root", [:], [])]
        var text = ""
        let chars = Array(html)
        var i = 0

        func flushText() {
            guard !text.isEmpty else { return }
            stack[stack.count - 1].children.append(.text(decodeEntities(text)))
            text = ""
        }
        func close(at index: Int) {
            while stack.count - 1 >= index, stack.count > 1 {
                let top = stack.removeLast()
                stack[stack.count - 1].children.append(.element(tag: top.tag, attributes: top.attributes, children: top.children))
            }
        }

        while i < chars.count {
            let c = chars[i]
            guard c == "<", i + 1 < chars.count else {
                text.append(c)
                i += 1
                continue
            }
            // Comments.
            if chars[i + 1] == "!" {
                flushText()
                let rest = String(chars[i...])
                if rest.hasPrefix("<!--"), let end = rest.range(of: "-->") {
                    i += rest.distance(from: rest.startIndex, to: end.upperBound)
                } else if let end = chars[i...].firstIndex(of: ">") {
                    i = end + 1
                } else {
                    i = chars.count
                }
                continue
            }
            let isEnd = chars[i + 1] == "/"
            let nameStart = i + (isEnd ? 2 : 1)
            guard nameStart < chars.count, chars[nameStart].isLetter,
                  let tagClose = tagEnd(chars, from: nameStart)
            else {
                // A lone "<" (e.g. "a < b") is text.
                text.append(c)
                i += 1
                continue
            }
            flushText()
            let inner = String(chars[nameStart..<tagClose])
            let (name, attributes, selfClosing) = parseTag(inner)
            i = tagClose + 1
            if isEnd {
                if let index = stack.lastIndex(where: { $0.tag == name }), index > 0 {
                    close(at: index)
                }
                continue
            }
            if rawTextTags.contains(name) {
                // Skip to the matching end tag without parsing the contents.
                let rest = String(chars[i...])
                if let end = rest.range(of: "</\(name)", options: .caseInsensitive),
                   let gt = rest[end.upperBound...].firstIndex(of: ">") {
                    i += rest.distance(from: rest.startIndex, to: gt) + 1
                } else {
                    i = chars.count
                }
                stack[stack.count - 1].children.append(.element(tag: name, attributes: attributes, children: []))
                continue
            }
            if voidTags.contains(name) || selfClosing {
                stack[stack.count - 1].children.append(.element(tag: name, attributes: attributes, children: []))
            } else {
                stack.append((name, attributes, []))
            }
        }
        flushText()
        close(at: 1)
        return stack[0].children
    }

    /// Index of the `>` ending a tag, skipping quoted attribute values.
    private static func tagEnd(_ chars: [Character], from start: Int) -> Int? {
        var quote: Character?
        var j = start
        while j < chars.count {
            let c = chars[j]
            if let q = quote {
                if c == q { quote = nil }
            } else if c == "\"" || c == "'" {
                quote = c
            } else if c == ">" {
                return j
            }
            j += 1
        }
        return nil
    }

    private static func parseTag(_ inner: String) -> (String, [String: String], Bool) {
        var s = Substring(inner.trimmingCharacters(in: .whitespacesAndNewlines))
        let selfClosing = s.hasSuffix("/")
        if selfClosing { s = s.dropLast() }
        let name = s.prefix { !$0.isWhitespace && $0 != "/" }.lowercased()
        s = s.dropFirst(name.count)
        var attributes: [String: String] = [:]
        while true {
            s = s.drop { $0.isWhitespace || $0 == "/" }
            guard !s.isEmpty else { break }
            let key = s.prefix { !$0.isWhitespace && $0 != "=" }.lowercased()
            s = s.dropFirst(key.count).drop { $0.isWhitespace }
            var value = ""
            if s.first == "=" {
                s = s.dropFirst().drop { $0.isWhitespace }
                if let q = s.first, q == "\"" || q == "'" {
                    s = s.dropFirst()
                    value = String(s.prefix { $0 != q })
                    s = s.dropFirst(value.count + 1)
                } else {
                    value = String(s.prefix { !$0.isWhitespace })
                    s = s.dropFirst(value.count)
                }
            }
            if !key.isEmpty { attributes[key] = decodeEntities(value) }
        }
        return (name, attributes, selfClosing)
    }

    static func decodeEntities(_ s: String) -> String {
        guard s.contains("&") else { return s }
        var out = ""
        var rest = s[...]
        while let amp = rest.firstIndex(of: "&") {
            out += rest[..<amp]
            let after = rest[rest.index(after: amp)...]
            guard let semi = after.prefix(12).firstIndex(of: ";") else {
                out.append("&")
                rest = after
                continue
            }
            let name = String(after[..<semi])
            if let decoded = decodeEntity(name) {
                out += decoded
                rest = after[after.index(after: semi)...]
            } else {
                out.append("&")
                rest = after
            }
        }
        return out + rest
    }

    private static func decodeEntity(_ name: String) -> String? {
        switch name {
        case "amp": return "&"
        case "lt": return "<"
        case "gt": return ">"
        case "quot": return "\""
        case "apos", "#39": return "'"
        case "nbsp": return " "
        case "ensp", "emsp", "thinsp": return " "
        case "mdash": return "—"
        case "ndash": return "–"
        case "hellip": return "…"
        case "middot": return "·"
        default:
            if name.hasPrefix("#x") || name.hasPrefix("#X"), let v = UInt32(name.dropFirst(2), radix: 16) {
                return Unicode.Scalar(v).map { String(Character($0)) }
            }
            if name.hasPrefix("#"), let v = UInt32(name.dropFirst()) {
                return Unicode.Scalar(v).map { String(Character($0)) }
            }
            return nil
        }
    }
}

// MARK: - Native model

public struct RichStyle: OptionSet, Sendable, Hashable {
    public let rawValue: Int
    public init(rawValue: Int) { self.rawValue = rawValue }
    public static let bold = RichStyle(rawValue: 1 << 0)
    public static let italic = RichStyle(rawValue: 1 << 1)
    /// The mined word in a sentence or an example's keyword: drawn in the accent colour.
    public static let emphasis = RichStyle(rawValue: 1 << 2)
    public static let secondary = RichStyle(rawValue: 1 << 3)
}

public enum RichInline: Sendable, Hashable {
    case text(String, RichStyle)
    case ruby(base: String, reading: String, RichStyle)
    case link(String, url: URL?)
    /// A dictionary tag such as "5-dan" or "transitive".
    case chip(String)
    /// A marker glyph with its meaning, e.g. Jitendex's "△" for "high priority form".
    case symbol(String, label: String)
    case lineBreak

    var hasRuby: Bool {
        if case .ruby = self { true } else { false }
    }
}

public struct RichTableCell: Sendable, Hashable {
    public var content: [RichInline]
    public var isHeader: Bool
}

public enum RichBlock: Sendable, Hashable {
    case paragraph([RichInline])
    /// Senses or plain lists; `markers` are the bullets/numbers to show.
    case list(markers: [String], items: [[RichBlock]])
    /// Glosses of one sense, shown inline separated like Yomitan's Lapis styling.
    case glosses([[RichInline]])
    case example(sentence: [RichInline], translation: [RichInline])
    case table([[RichTableCell]])
    case attribution([RichInline])
    /// A labelled group, e.g. "forms" or a dictionary title.
    case section(title: [RichInline], blocks: [RichBlock])
    case image(String)
    /// Secondary metadata such as a dictionary's "(★, Jitendex.org [date])" label.
    case note([RichInline])
}

/// Converts mining-field HTML into blocks the native card views draw.
public enum RichHTML {
    /// Elements the native renderer cannot reproduce; their presence sends a card to the
    /// notetype's own web template.
    static let unsupportedTags: Set<String> = [
        "script", "iframe", "video", "audio", "object", "embed", "canvas", "form", "input",
        "button", "select", "textarea", "svg", "math", "details", "summary",
    ]

    // SwiftUI rebuilds card views (and so these conversions) on every state change; a
    // long Yomitan glossary re-parsed each time made opening a card visibly slow.
    private static let representableCache = ConversionCache<Bool>(limit: 2048)
    private static let blockCache = ConversionCache<[RichBlock]>(limit: 256)
    private static let inlineCache = ConversionCache<[RichInline]>(limit: 1024)

    /// Whether `html` renders natively without losing content.
    public static func isRepresentable(_ html: String) -> Bool {
        guard html.contains("<") else { return true }
        return representableCache.value(html) {
            !HTMLParser.parse(html).contains { node in
                unsupportedTags.contains(node.tag ?? "")
                    || !node.descendants(where: { unsupportedTags.contains($0.tag ?? "") }).isEmpty
            }
        }
    }

    /// Block content of a field such as a Yomitan glossary.
    public static func blocks(_ html: String, bracketFurigana: Bool = false) -> [RichBlock] {
        blockCache.value((bracketFurigana ? "1|" : "0|") + html) {
            var converter = Converter(bracketFurigana: bracketFurigana)
            return converter.blocks(HTMLParser.parse(html))
        }
    }

    /// Inline content of a one-line field such as a sentence: `<b>`/`.term` become
    /// emphasis, HTML ruby and (optionally) Anki bracket furigana become ruby.
    public static func inlines(_ html: String, bracketFurigana: Bool = true) -> [RichInline] {
        inlineCache.value((bracketFurigana ? "1|" : "0|") + html) {
            var converter = Converter(bracketFurigana: bracketFurigana)
            return Converter.trim(converter.inlines(HTMLParser.parse(html), style: []))
        }
    }

    /// List items of a field such as Lapis' "Frequency" (`<ul><li>JPDB: 1234</li>…`),
    /// or its lines when it is not a list.
    public static func listItems(_ html: String) -> [String] {
        let nodes = HTMLParser.parse(html)
        let items = nodes.flatMap { ($0.tag == "li" ? [$0] : []) + $0.descendants(where: { $0.tag == "li" }) }
        let texts = items.isEmpty
            ? html.replacingOccurrences(of: "<br>", with: "\n").components(separatedBy: "\n").map(plainText)
            : items.map(\.textContent)
        return texts
            .map { $0.split(whereSeparator: \.isWhitespace).joined(separator: " ") }
            .filter { !$0.isEmpty }
    }

    /// Plain text of a field, readings dropped.
    public static func plainText(_ html: String) -> String {
        HTMLParser.parse(html).map(\.textContent).joined()
            .split(whereSeparator: \.isWhitespace).joined(separator: " ")
    }
}

private struct Converter {
    var bracketFurigana: Bool

    static let blockTags: Set<String> = [
        "div", "p", "ul", "ol", "li", "table", "tr", "section", "header", "footer",
        "blockquote", "h1", "h2", "h3", "h4", "h5", "h6", "main", "article", "dl", "dt", "dd",
    ]

    static func isHidden(_ node: HTMLNode) -> Bool {
        let style = (node.attributes["style"] ?? "").replacingOccurrences(of: " ", with: "").lowercased()
        // Tatoeba's "[1]" footnotes point at an attribution list Mata does not show.
        return style.contains("display:none") || node.tag == "style" || node.tag == "script"
            || node.tag == "rp" || content(node) == "attribution-footnote"
    }

    static func content(_ node: HTMLNode) -> String { node.attributes["data-sc-content"] ?? "" }

    /// Text a reader sees: hidden elements (`display:none`) and ruby readings excluded.
    static func visibleText(_ node: HTMLNode) -> String {
        if isHidden(node) { return "" }
        switch node {
        case .text(let text): return text
        case .element(let tag, _, let children):
            return tag == "rt" ? "" : children.map(visibleText).joined()
        }
    }

    static func isChip(_ node: HTMLNode) -> Bool {
        guard node.tag == "span" || node.tag == "div" || node.tag == "code" else { return false }
        let content = content(node)
        if content.hasSuffix("-info"), node.attributes["data-sc-code"] != nil { return true }
        if content == "tag" || node.attributes["data-sc-class"] == "tag"
            || (node.attributes["class"] ?? "").split(separator: " ").contains("tag") {
            return true
        }
        // Older Jitendex: a titled span with a filled background.
        let style = (node.attributes["style"] ?? "").lowercased()
        return node.attributes["title"] != nil && style.contains("background-color")
    }

    static func containsBlock(_ nodes: [HTMLNode]) -> Bool {
        nodes.contains { node in
            guard let tag = node.tag, !isHidden(node) else { return false }
            if tag == "img" || blockTags.contains(tag) { return true }
            if tag == "ruby" || isChip(node) { return false }
            return containsBlock(node.children)
        }
    }

    // MARK: Blocks

    mutating func blocks(_ nodes: [HTMLNode]) -> [RichBlock] {
        var out: [RichBlock] = []
        var pending: [RichInline] = []

        func flush() {
            let trimmed = Converter.trim(pending)
            if !trimmed.isEmpty { out.append(.paragraph(trimmed)) }
            pending = []
        }

        for node in nodes where !Converter.isHidden(node) {
            guard let tag = node.tag else {
                pending += inlineText(node.textContent, style: [])
                continue
            }
            if tag == "br" {
                flush()
                continue
            }
            if tag == "img" {
                flush()
                if let src = node.attributes["src"], !src.isEmpty { out.append(.image(src)) }
                continue
            }
            let isBlock = Converter.blockTags.contains(tag) || Converter.containsBlock(node.children)
            if !isBlock {
                pending += inlines([node], style: [])
                continue
            }
            flush()
            out += block(node)
        }
        flush()
        return out
    }

    mutating func block(_ node: HTMLNode) -> [RichBlock] {
        let tag = node.tag ?? ""
        let content = Converter.content(node)

        if content == "attribution" {
            let parts = inlines(node.children, style: []).filter { inline in
                if case .link(let label, _) = inline { return !Converter.isFootnoteLabel(label) }
                return true
            }
            return [.attribution(Converter.trim(Converter.dropDanglingSeparators(parts)))]
        }
        if content == "example-sentence" || hasExampleParts(node) {
            if let example = example(node) { return [example] }
        }
        if content == "glossary", tag == "ul" || tag == "ol" {
            let glosses = node.children
                .filter { $0.tag == "li" && !Converter.isHidden($0) }
                .map { Converter.trim(inlines($0.children, style: [])) }
                .filter { !$0.isEmpty }
            return glosses.isEmpty ? [] : [.glosses(glosses)]
        }
        if content == "forms" {
            // "forms" label + table.
            var title: [RichInline] = []
            var inner: [RichBlock] = []
            for child in node.children where !Converter.isHidden(child) {
                if child.tag == "table" || Converter.containsBlock([child]) {
                    inner += blocks([child])
                } else {
                    title += inlines([child], style: [])
                }
            }
            return [.section(title: Converter.trim(title), blocks: inner)]
        }
        switch tag {
        case "ul", "ol":
            let items = node.children.filter { $0.tag == "li" && !Converter.isHidden($0) }
            guard !items.isEmpty else { return blocks(node.children) }
            // Dictionary entries are groups, not numbered senses.
            if items.allSatisfy({ $0.attributes["data-dictionary"] != nil }) {
                return items.flatMap { dictionaryEntry($0) }
            }
            // Yomitan wraps sense groups and "forms" in a bulletless structural <ul>;
            // bullets only make sense for lists of short items.
            if tag == "ul", items.allSatisfy({ Converter.containsBlock($0.children) }) {
                return items.flatMap { blocks($0.children) }
            }
            let ordered = tag == "ol"
            let markers = items.enumerated().map { index, item in
                Converter.marker(of: item) ?? (ordered ? "\(index + 1)." : "•")
            }
            return [.list(markers: markers, items: items.map { blocks($0.children) })]
        case "table":
            var rows = node.descendants(where: { $0.tag == "tr" }).map { row in
                row.children.filter { $0.tag == "td" || $0.tag == "th" }.map { cell in
                    RichTableCell(content: tableCell(cell), isHeader: cell.tag == "th")
                }
            }.filter { !$0.isEmpty }
            rows = Converter.droppingEmpty(rows)
            return rows.isEmpty ? [] : [.table(rows)]
        default:
            return blocks(node.children)
        }
    }

    /// One dictionary's entry: its leading `<i>(★, Dict [date])</i>` becomes a note.
    mutating func dictionaryEntry(_ item: HTMLNode) -> [RichBlock] {
        var children = item.children[...]
        while let first = children.first, first.tag == nil, first.textContent.allSatisfy(\.isWhitespace) {
            children = children.dropFirst()
        }
        guard let first = children.first, first.tag == "i" else { return blocks(item.children) }
        let label = Converter.trim(inlines(first.children, style: []))
        return (label.isEmpty ? [] : [.note(label)]) + blocks(Array(children.dropFirst()))
    }

    /// `list-style-type:"①"` markers Jitendex sets per sense.
    static func marker(of item: HTMLNode) -> String? {
        let style = item.attributes["style"] ?? ""
        guard let range = style.range(of: "list-style-type:") else { return nil }
        let value = style[range.upperBound...].prefix { $0 != ";" }.trimmingCharacters(in: .whitespaces)
        guard value.count >= 3, value.first == "\"" || value.first == "'" else { return nil }
        return String(value.dropFirst().dropLast())
    }

    func hasExampleParts(_ node: HTMLNode) -> Bool {
        node.children.contains { Converter.content($0) == "example-sentence-a" }
    }

    mutating func example(_ node: HTMLNode) -> RichBlock? {
        let a = node.descendants(where: { Converter.content($0) == "example-sentence-a" }).first
        let b = node.descendants(where: { Converter.content($0) == "example-sentence-b" }).first
        guard let a else { return nil }
        return .example(
            sentence: Converter.trim(inlines(a.children, style: [])),
            translation: b.map { Converter.trim(inlines($0.children, style: [])) } ?? []
        )
    }

    /// A table cell's content. Jitendex marks each spelling/reading combination in its
    /// "forms" table with a titled glyph (older exports) or an empty titled span styled by
    /// `data-sc-class` (newer ones); both become a symbol with its meaning.
    mutating func tableCell(_ cell: HTMLNode) -> [RichInline] {
        if let marker = FormMarker(cell: cell) {
            return [.symbol(marker.glyph, label: marker.title)]
        }
        return Converter.trim(inlines(cell.children, style: []))
    }

    static func isFootnoteLabel(_ label: String) -> Bool {
        let t = label.trimmingCharacters(in: .whitespaces)
        return t.count >= 3 && t.first == "[" && t.last == "]" && t.dropFirst().dropLast().allSatisfy(\.isNumber)
    }

    /// "JMdict | Tatoeba [1][2]" loses its footnote links; a separator left with nothing
    /// after it goes too.
    static func dropDanglingSeparators(_ inlines: [RichInline]) -> [RichInline] {
        var out = inlines
        while let last = out.last, case .text(let text, let style) = last {
            let trimmed = text.trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty || trimmed == "|" {
                out.removeLast()
            } else if trimmed.hasSuffix("|") {
                out[out.count - 1] = .text(String(trimmed.dropLast()), style)
                break
            } else {
                break
            }
        }
        return out
    }

    /// Removes rows and columns with no content at all (Yomitan pads tables).
    static func droppingEmpty(_ rows: [[RichTableCell]]) -> [[RichTableCell]] {
        let nonEmptyRows = rows.filter { $0.contains { !$0.content.isEmpty } }
        let width = nonEmptyRows.map(\.count).max() ?? 0
        let keep = (0..<width).filter { column in
            nonEmptyRows.contains { column < $0.count && !$0[column].content.isEmpty }
        }
        // The header row's empty corner cell is part of the grid, not padding.
        guard keep.count < width else { return nonEmptyRows }
        return nonEmptyRows.map { row in keep.compactMap { $0 < row.count ? row[$0] : nil } }
    }

    // MARK: Inlines

    mutating func inlines(_ nodes: [HTMLNode], style: RichStyle) -> [RichInline] {
        var out: [RichInline] = []
        for node in nodes where !Converter.isHidden(node) {
            guard let tag = node.tag else {
                out += inlineText(node.textContent, style: style)
                continue
            }
            if Converter.isChip(node) {
                let label = Converter.visibleText(node).split(whereSeparator: \.isWhitespace).joined(separator: " ")
                if !label.isEmpty { out.append(.chip(label)) }
                continue
            }
            switch tag {
            case "br":
                out.append(.lineBreak)
            case "ruby":
                out += ruby(node, style: style)
            case "rt", "rp", "img":
                continue
            case "a":
                let label = Converter.visibleText(node).split(whereSeparator: \.isWhitespace).joined(separator: " ")
                if !label.isEmpty {
                    let url = node.attributes["href"].flatMap(URL.init(string:))
                    out.append(.link(label, url: url?.scheme?.hasPrefix("http") == true ? url : nil))
                }
            case "b", "strong":
                out += inlines(node.children, style: style.union(.emphasis))
            case "i", "em":
                out += inlines(node.children, style: style.union(.italic))
            default:
                var next = style
                let content = Converter.content(node)
                let classes = (node.attributes["class"] ?? "").split(separator: " ")
                if content == "example-keyword" || classes.contains("term") {
                    next.insert(.emphasis)
                }
                if node.attributes["style"]?.replacingOccurrences(of: " ", with: "").contains("font-weight:bold") == true {
                    next.insert(.bold)
                }
                if Converter.blockTags.contains(tag), !out.isEmpty, out.last != .lineBreak {
                    out.append(.lineBreak)
                }
                out += inlines(node.children, style: next)
            }
        }
        return out
    }

    func ruby(_ node: HTMLNode, style: RichStyle) -> [RichInline] {
        // <ruby>漢<rt>かん</rt>字<rt>じ</rt></ruby>: pair each base run with its reading.
        var out: [RichInline] = []
        var base = ""
        for child in node.children {
            if child.tag == "rt" {
                let reading = child.children.map(\.textContent).joined().trimmingCharacters(in: .whitespaces)
                if !base.isEmpty {
                    out.append(reading.isEmpty ? .text(base, style) : .ruby(base: base, reading: reading, style))
                    base = ""
                }
            } else if child.tag != "rp" {
                base += child.textContent
            }
        }
        if !base.isEmpty { out.append(.text(base, style)) }
        return out
    }

    func inlineText(_ raw: String, style: RichStyle) -> [RichInline] {
        let text = raw.replacingOccurrences(of: "\n", with: " ")
        guard !text.isEmpty else { return [] }
        guard bracketFurigana, text.contains("[") else { return [.text(text, style)] }
        return Furigana.parse(text).map {
            switch $0 {
            case .text(let t): .text(t, style)
            case .ruby(let base, let reading): .ruby(base: base, reading: reading, style)
            }
        }
    }

    /// Collapses whitespace runs and drops leading/trailing space and breaks.
    static func trim(_ inlines: [RichInline]) -> [RichInline] {
        var out: [RichInline] = []
        var lastWasSpace = true
        for item in inlines {
            switch item {
            case .text(let text, let style):
                var collapsed = ""
                for c in text {
                    if c.isWhitespace {
                        if !lastWasSpace { collapsed.append(" ") }
                        lastWasSpace = true
                    } else {
                        collapsed.append(c)
                        lastWasSpace = false
                    }
                }
                if !collapsed.isEmpty {
                    if case .text(let prev, let prevStyle)? = out.last, prevStyle == style {
                        out[out.count - 1] = .text(prev + collapsed, style)
                    } else {
                        out.append(.text(collapsed, style))
                    }
                }
            case .lineBreak:
                if !out.isEmpty, out.last != .lineBreak { out.append(.lineBreak) }
                lastWasSpace = true
            default:
                out.append(item)
                lastWasSpace = false
            }
        }
        while let last = out.last {
            if last == .lineBreak {
                out.removeLast()
            } else if case .text(let text, let style) = last, text.hasSuffix(" ") {
                let t = String(text.dropLast())
                out.removeLast()
                if !t.isEmpty { out.append(.text(t, style)) }
            } else {
                break
            }
        }
        return out
    }
}

/// Jitendex's "forms" table markers.
struct FormMarker: Equatable {
    var glyph: String
    var title: String

    /// Glyphs Jitendex shows for each marker (its stylesheet draws the same ones for the
    /// newer empty-span export).
    static let byTitle: [String: String] = [
        "high priority form": "△",
        "valid form/reading combination": "◇",
        "rarely used form": "▽",
        "irregular form": "✕",
        "archaic or obsolete reading": "古",
        "old kanji form (kyūjitai)": "旧",
        "search-only form": "⌕",
    ]
    static let byClass: [String: String] = [
        "form-pri": "high priority form",
        "form-valid": "valid form/reading combination",
        "form-rare": "rarely used form",
        "form-irr": "irregular form",
        "form-out": "archaic or obsolete reading",
        "form-old": "old kanji form (kyūjitai)",
        "form-search": "search-only form",
    ]

    init?(cell: HTMLNode) {
        let titled = ([cell] + cell.descendants(where: { $0.attributes["title"] != nil }))
            .first { $0.attributes["title"] != nil }
        let title = titled?.attributes["title"]
            ?? cell.attributes["data-sc-class"].flatMap { FormMarker.byClass[$0] }
        guard let title, FormMarker.byTitle[title] != nil || cell.attributes["data-sc-class"]?.hasPrefix("form-") == true
        else { return nil }
        let shown = cell.textContent.trimmingCharacters(in: .whitespacesAndNewlines)
        guard shown.count <= 2 else { return nil }
        self.glyph = shown.isEmpty ? (FormMarker.byTitle[title] ?? "•") : shown
        self.title = title
    }
}

/// Thread-safe memo of conversions keyed by the field HTML.
final class ConversionCache<Value>: @unchecked Sendable {
    private final class Box {
        let value: Value
        init(_ value: Value) { self.value = value }
    }
    private let cache = NSCache<NSString, Box>()

    init(limit: Int) {
        cache.countLimit = limit
    }

    func value(_ key: String, _ make: () -> Value) -> Value {
        if let box = cache.object(forKey: key as NSString) { return box.value }
        let value = make()
        cache.setObject(Box(value), forKey: key as NSString)
        return value
    }
}
