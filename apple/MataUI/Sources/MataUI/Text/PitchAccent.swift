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

    public init?(reading: String, downstep: Int) {
        let morae = PitchAccent.morae(of: reading)
        guard !morae.isEmpty, downstep >= 0, downstep <= morae.count else { return nil }
        self.morae = morae
        self.downstep = downstep
        self.pattern = PitchAccent.pattern(moraCount: morae.count, downstep: downstep)
    }

    /// Downsteps in field content such as `2`, `[0]`, `<span>1</span>, <span>3</span>`.
    public static func downsteps(in field: String) -> [Int] {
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
