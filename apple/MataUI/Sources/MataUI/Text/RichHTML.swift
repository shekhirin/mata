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

    /// Whether `html` renders natively without losing content.
    public static func isRepresentable(_ html: String) -> Bool {
        guard html.contains("<") else { return true }
        let nodes = HTMLParser.parse(html)
        return !nodes.contains { node in
            unsupportedTags.contains(node.tag ?? "")
                || !node.descendants(where: { unsupportedTags.contains($0.tag ?? "") }).isEmpty
        }
    }

    /// Block content of a field such as a Yomitan glossary.
    public static func blocks(_ html: String, bracketFurigana: Bool = false) -> [RichBlock] {
        var converter = Converter(bracketFurigana: bracketFurigana)
        return converter.blocks(HTMLParser.parse(html))
    }

    /// Inline content of a one-line field such as a sentence: `<b>`/`.term` become
    /// emphasis, HTML ruby and (optionally) Anki bracket furigana become ruby.
    public static func inlines(_ html: String, bracketFurigana: Bool = true) -> [RichInline] {
        var converter = Converter(bracketFurigana: bracketFurigana)
        return Converter.trim(converter.inlines(HTMLParser.parse(html), style: []))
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
        return style.contains("display:none") || node.tag == "style" || node.tag == "script"
            || node.tag == "rp"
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
        if content == "tag" || (node.attributes["class"] ?? "").split(separator: " ").contains("tag") {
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
            return [.attribution(Converter.trim(inlines(node.children, style: [])))]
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
            let rows = node.descendants(where: { $0.tag == "tr" }).map { row in
                row.children.filter { $0.tag == "td" || $0.tag == "th" }.map { cell in
                    RichTableCell(content: Converter.trim(inlines(cell.children, style: [])), isHeader: cell.tag == "th")
                }
            }.filter { !$0.isEmpty }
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
