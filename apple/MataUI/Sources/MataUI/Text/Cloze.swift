import Foundation

public enum ClozeSpan: Sendable, Hashable {
    case plain(String)
    /// The card's own cloze on the answer side.
    case revealed(String)
    /// The card's own cloze on the question side: `[...]` or `[hint]`.
    case hidden(placeholder: String)
}

/// Anki cloze deletions (`{{c1::answer::hint}}`, `{{c1,2::shared}}`, nested clozes).
///
/// Follows upstream rslib/src/cloze.rs: a cloze opens with `{{c` + ordinals + `::`,
/// closes with `}}`, may nest, and its hint is the text after `::` in its own body.
/// Ordinals are 1-based cloze numbers; a card's `ord` is the cloze number minus one.
public enum Cloze {
    public static func render(_ text: String, clozeNumber: Int, side: CardSide) -> [ClozeSpan] {
        var spans: [ClozeSpan] = []
        for node in parse(text) {
            emit(node, active: false, clozeNumber: clozeNumber, side: side, into: &spans)
        }
        return merge(spans)
    }

    /// Distinct cloze numbers present in `text`, ascending.
    public static func clozeNumbers(in text: String) -> [Int] {
        var numbers = Set<Int>()
        func visit(_ node: Node) {
            if case .cloze(let ords, let children) = node {
                numbers.formUnion(ords)
                children.forEach(visit)
            }
        }
        parse(text).forEach(visit)
        return numbers.sorted()
    }

    indirect enum Node: Hashable {
        case text(String)
        case cloze(ords: [Int], children: [Node])
    }

    static func parse(_ text: String) -> [Node] {
        // Stack of open clozes; index 0 is the root.
        var stack: [(ords: [Int], children: [Node])] = [([], [])]
        var buffer = ""
        var index = text.startIndex

        func flush() {
            if !buffer.isEmpty {
                stack[stack.count - 1].children.append(.text(buffer))
                buffer = ""
            }
        }

        while index < text.endIndex {
            let rest = text[index...]
            if rest.hasPrefix("{{c"), let (ords, after) = openCloze(rest) {
                flush()
                stack.append((ords, []))
                index = after
            } else if rest.hasPrefix("}}"), stack.count > 1 {
                flush()
                let closed = stack.removeLast()
                stack[stack.count - 1].children.append(.cloze(ords: closed.ords, children: closed.children))
                index = text.index(index, offsetBy: 2)
            } else {
                buffer.append(text[index])
                index = text.index(after: index)
            }
        }
        flush()
        // Unclosed clozes are literal text, as in Anki.
        while stack.count > 1 {
            let open = stack.removeLast()
            let opener = "{{c" + open.ords.map(String.init).joined(separator: ",") + "::"
            stack[stack.count - 1].children.append(.text(opener))
            stack[stack.count - 1].children.append(contentsOf: open.children)
        }
        return stack[0].children
    }

    private static func openCloze(_ rest: Substring) -> ([Int], String.Index)? {
        var index = rest.index(rest.startIndex, offsetBy: 3)
        var digits = ""
        while index < rest.endIndex, rest[index].isASCII, rest[index].isNumber || rest[index] == "," {
            digits.append(rest[index])
            index = rest.index(after: index)
        }
        guard !digits.isEmpty, rest[index...].hasPrefix("::") else { return nil }
        let ords = digits.split(separator: ",").compactMap { Int($0) }
        guard !ords.isEmpty else { return nil }
        return (ords, rest.index(index, offsetBy: 2))
    }

    /// Splits a cloze body into content and hint; the hint lives after `::` in the
    /// body's last direct text node.
    private static func splitHint(_ children: [Node]) -> (content: [Node], hint: String?) {
        guard case .text(let last)? = children.last, let range = last.range(of: "::") else {
            return (children, nil)
        }
        var content = Array(children.dropLast())
        let before = String(last[..<range.lowerBound])
        if !before.isEmpty {
            content.append(.text(before))
        }
        return (content, String(last[range.upperBound...]))
    }

    private static func emit(_ node: Node, active: Bool, clozeNumber: Int, side: CardSide, into spans: inout [ClozeSpan]) {
        switch node {
        case .text(let text):
            spans.append(active ? .revealed(text) : .plain(text))
        case .cloze(let ords, let children):
            let (content, hint) = splitHint(children)
            let isActive = active || ords.contains(clozeNumber)
            if isActive && !active && side == .question {
                spans.append(.hidden(placeholder: "[\(hint ?? "...")]"))
                return
            }
            for child in content {
                emit(child, active: isActive, clozeNumber: clozeNumber, side: side, into: &spans)
            }
        }
    }

    private static func merge(_ spans: [ClozeSpan]) -> [ClozeSpan] {
        var out: [ClozeSpan] = []
        for span in spans {
            switch (out.last, span) {
            case (.plain(let a)?, .plain(let b)):
                out[out.count - 1] = .plain(a + b)
            case (.revealed(let a)?, .revealed(let b)):
                out[out.count - 1] = .revealed(a + b)
            default:
                out.append(span)
            }
        }
        return out
    }
}

public enum CardSide: Sendable, Hashable {
    case question
    case answer
}
