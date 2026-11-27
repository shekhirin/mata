import Foundation

/// Tokyo-dialect pitch pattern for one reading and downstep position.
///
/// Mining notetypes store the downstep as a mora index (`0` heiban, `1`
/// atamadaka, `n` = pitch drops after mora `n`), often several per word and
/// wrapped in HTML, so parsing extracts every integer.
public struct PitchAccent: Sendable, Hashable {
    public var morae: [String]
    public var downstep: Int
    /// High (`true`) / low per mora, followed by one entry for a trailing particle.
    public var pattern: [Bool]

    init(morae: [String], downstep: Int, pattern: [Bool]) {
        self.morae = morae
        self.downstep = downstep
        self.pattern = pattern
    }

    public init?(reading: String, downstep: Int) {
        let morae = PitchAccent.morae(of: reading)
        guard !morae.isEmpty, downstep >= 0, downstep <= morae.count else { return nil }
        self.morae = morae
        self.downstep = downstep
        self.pattern = PitchAccent.pattern(moraCount: morae.count, downstep: downstep)
    }

    /// Downsteps in field content such as `2`, `[0]`, `<span>1</span>, <span>3</span>`,
    /// or a drawn pitch graph (Kaishi's per-mora spans with overline/drop borders).
    public static func downsteps(in field: String) -> [Int] {
        let numbers = numericDownsteps(in: field)
        return numbers.isEmpty ? graphDownsteps(in: field) : numbers
    }

    /// Kaishi/Yomitan pitch graphs: each mora is a span; high morae carry an overline
    /// (`border-top`) and the mora before the drop a right border (`border-right`).
    /// Several readings are separated by line breaks or `・`.
    static func graphDownsteps(in field: String) -> [Int] {
        guard field.contains("border-top") else { return [] }
        var values: [Int] = []
        var reading = ""
        var sawHigh = false
        var drop: Int?

        func finish() {
            if !reading.isEmpty, sawHigh {
                let value = drop ?? 0
                if !values.contains(value) { values.append(value) }
            }
            reading = ""
            sawHigh = false
            drop = nil
        }

        for node in HTMLParser.parse(field) {
            if node.tag == "br" {
                finish()
                continue
            }
            let text = node.textContent.trimmingCharacters(in: .whitespaces)
            if text == "・" || text == "," || text == "、" {
                finish()
                continue
            }
            guard !text.isEmpty else { continue }
            let styles = ([node] + node.descendants(where: { _ in true })).compactMap { $0.attributes["style"] }
            reading += text
            if styles.contains(where: { $0.contains("border-top-style") }) { sawHigh = true }
            if drop == nil, styles.contains(where: { $0.contains("border-right-style") }) {
                drop = morae(of: reading).count
            }
        }
        finish()
        return values
    }

    static func numericDownsteps(in field: String) -> [Int] {
        var values: [Int] = []
        var digits = ""
        for c in AnkiFieldText.stripTags(field) + " " {
            if c.isASCII, c.isNumber {
                digits.append(c)
            } else if !digits.isEmpty {
                if let value = Int(digits), !values.contains(value) {
                    values.append(value)
                }
                digits = ""
            }
        }
        return values
    }

    /// Small kana fuse with the preceding mora; ー and っ are morae of their own.
    public static func morae(of reading: String) -> [String] {
        let small: Set<Character> = ["ゃ", "ゅ", "ょ", "ぁ", "ぃ", "ぅ", "ぇ", "ぉ", "ゎ", "ャ", "ュ", "ョ", "ァ", "ィ", "ゥ", "ェ", "ォ", "ヮ"]
        var morae: [String] = []
        for c in reading where !c.isWhitespace {
            if small.contains(c), let last = morae.popLast() {
                morae.append(last + String(c))
            } else {
                morae.append(String(c))
            }
        }
        return morae
    }

    static func pattern(moraCount: Int, downstep: Int) -> [Bool] {
        (0...moraCount).map { index in
            switch downstep {
            case 0: index > 0
            case 1: index == 0
            default: index > 0 && index < downstep
            }
        }
    }
}
