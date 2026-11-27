import Foundation

/// One side of a natively rendered card, resolved from field values.
///
/// Renderers decide *what* a side shows by producing this tree; `CardBlockView` is
/// the only code that decides how each block looks. Keeping the tree plain data lets
/// tests pin a card's content without rendering SwiftUI.
public indirect enum CardBlock: Sendable, Hashable {
    /// Vertical stack. `fill` stretches it to the card width so its alignment is
    /// relative to the card rather than its widest child.
    case column(CardAlignment, spacing: CardSpacing, fill: Bool, [CardBlock])
    /// Horizontal stack, vertically centered.
    case row(spacing: CardSpacing, [CardBlock])
    /// Plain text (markup already stripped).
    case text(String, CardFont, CardTone, CardAlignment)
    /// Sentence or headword with ruby readings; `hideEmphasis` blanks the mined word.
    case furigana(String, CardFont, hideEmphasis: Bool)
    case pitch(PitchAccent)
    /// Sound filenames played in order by one button.
    case audio([String])
    case image(String, maxHeight: Double)
    /// Field HTML rendered through `RichHTML` (Yomitan glossaries, lists, tables).
    case rich(String, CardFont)
    case section(title: String, expanded: Bool, [CardBlock])
    /// Right-aligned frequency badge tucked above the headword.
    case frequency(LapisFrequency)
    /// Where the card was mined from, as a quiet footer.
    case source(String)
    case cloze([ClozeSpan])
    case divider
}

public enum CardAlignment: Sendable, Hashable {
    case leading
    case center
}

public enum CardSpacing: Sendable, Hashable {
    case s
    case m
    case l
}

public enum CardFont: Sendable, Hashable {
    case headword
    case title
    case body
    case sentence
    case caption
    case footnote
}

public enum CardTone: Sendable, Hashable {
    case primary
    case secondary
}

extension CardRenderer {
    /// The native block tree for `side`, or nil for the web renderer.
    func blocks(for card: StudyCard, side: CardSide) -> CardBlock? {
        switch self {
        case .kaishi(let fields):
            CardBlocks.kaishi(card, fields, side)
        case .lapis(let fields):
            CardBlocks.lapis(card, fields, side)
        case .basic(let front, let back):
            CardBlocks.basic(card, front: front, back: back, side)
        case .cloze(let text, let extra):
            CardBlocks.cloze(card, text: text, extra: extra, side)
        case .web:
            nil
        }
    }
}

enum CardBlocks {
    // MARK: Shared

    static func audio(_ field: String?) -> [CardBlock] {
        let names = field.map(AnkiFieldText.soundFilenames) ?? []
        return names.isEmpty ? [] : [.audio(names)]
    }

    static func images(_ card: StudyCard, _ index: Int?, maxHeight: Double) -> [CardBlock] {
        card.images(index).map { .image($0, maxHeight: maxHeight) }
    }

    static func pitch(_ card: StudyCard, pitch: Int?, reading: Int?) -> [CardBlock] {
        guard let field = card.value(pitch),
              let reading = card.value(reading).map(AnkiFieldText.plainText)
        else { return [] }
        return PitchAccent.downsteps(in: field).compactMap { downstep in
            PitchAccent(reading: reading, downstep: downstep).map(CardBlock.pitch)
        }
    }

    /// Readings stay hidden on the front: recognising the word is the test.
    static func headword(_ card: StudyCard, text: Int, furigana: Int?, _ side: CardSide) -> CardBlock {
        if side == .answer, let furigana = card.value(furigana) {
            return .furigana(furigana, .headword, hideEmphasis: false)
        }
        return .text(AnkiFieldText.plainText(card.fields[text]), .headword, .primary, .leading)
    }

    /// A simple field: text, its images, and an audio button.
    static func field(_ card: StudyCard, _ index: Int, font: CardFont) -> CardBlock {
        let value = card.fields[index]
        let text = AnkiFieldText.plainText(value)
        var children: [CardBlock] = text.isEmpty ? [] : [.text(text, font, .primary, .center)]
        children += images(card, index, maxHeight: 280)
        children += audio(value)
        return .column(.center, spacing: .m, fill: false, children)
    }

    // MARK: Kaishi 1.5k

    static func kaishi(_ card: StudyCard, _ fields: KaishiFields, _ side: CardSide) -> CardBlock {
        var head: [CardBlock] = [headword(card, text: fields.word, furigana: fields.furigana, side)]
        guard side == .answer else {
            return .column(.center, spacing: .l, fill: false, [.column(.center, spacing: .s, fill: false, head)])
        }
        if let reading = card.value(fields.reading), card.value(fields.furigana) == nil {
            head.append(.text(AnkiFieldText.plainText(reading), .body, .secondary, .leading))
        }
        head += pitch(card, pitch: fields.pitchAccent, reading: fields.reading)
        head += audio(card.value(fields.audio))

        var answer: [CardBlock] = [
            .column(.center, spacing: .s, fill: true, [
                .text(AnkiFieldText.plainText(card.fields[fields.meaning]), .title, .primary, .leading),
            ]),
        ]
        if let sentence = card.value(fields.sentenceFurigana) ?? card.value(fields.sentence) {
            var lines: [CardBlock] = [.furigana(sentence, .sentence, hideEmphasis: false)]
            if let meaning = card.value(fields.sentenceMeaning) {
                lines.append(.text(AnkiFieldText.plainText(meaning), .caption, .secondary, .leading))
            }
            lines += audio(card.value(fields.sentenceAudio))
            answer.append(.column(.center, spacing: .s, fill: true, lines))
        }
        answer += images(card, fields.picture, maxHeight: 240)
        if let notes = card.value(fields.notes) {
            answer.append(.section(title: "Notes", expanded: false, [.rich(notes, .caption)]))
        }
        return .column(.center, spacing: .l, fill: false, [
            .column(.center, spacing: .s, fill: false, head),
            .divider,
            .column(.leading, spacing: .m, fill: false, answer),
        ])
    }

    // MARK: Lapis

    static func lapis(_ card: StudyCard, _ fields: LapisFields, _ side: CardSide) -> CardBlock {
        let style = LapisCardStyle(fields: fields, values: card.fields)
        let sentence = card.value(fields.sentenceFurigana).flatMap { side == .answer ? $0 : nil }
            ?? card.value(fields.sentence)
        let expression = headword(card, text: fields.expression, furigana: fields.furigana, side)

        var blocks: [CardBlock] = []
        if let frequency = LapisFrequency(fields: fields, values: card.fields) {
            blocks.append(.frequency(frequency))
        }
        switch style {
        case .word:
            blocks.append(expression)
        case .sentence:
            blocks.append(sentence.map { .furigana($0, .sentence, hideEmphasis: false) } ?? expression)
        case .wordAndSentence:
            blocks.append(expression)
            if let sentence { blocks.append(.furigana(sentence, .sentence, hideEmphasis: false)) }
        case .click:
            // The mined word is blanked until the answer side.
            blocks.append(sentence.map { .furigana($0, .sentence, hideEmphasis: side == .question) } ?? expression)
        case .audio:
            // The answer side's header shows the expression, so only the prompt lives here.
            if side == .question {
                blocks += audio(card.value(fields.audio))
            }
        }
        if side == .question, let hint = card.value(fields.hint) {
            blocks.append(.text(AnkiFieldText.plainText(hint), .caption, .secondary, .leading))
        }
        guard side == .answer else {
            return .column(.center, spacing: .l, fill: false, blocks)
        }

        // Header: the word's pronunciation, then the sentence it was mined from — the
        // context comes before the dictionary, as in Lapis.
        var pronunciation: [CardBlock] = []
        // Styles whose front hid the headword reveal it here.
        if style == .sentence || style == .click || style == .audio {
            pronunciation.append(expression)
        }
        pronunciation += pitch(card, pitch: fields.pitchPosition, reading: fields.reading)
        pronunciation += audio(card.value(fields.audio))
        var header: [CardBlock] = [.row(spacing: .m, pronunciation)]
        if style == .word, let sentence {
            header.append(.furigana(sentence, .sentence, hideEmphasis: false))
        }
        header += audio(card.value(fields.sentenceAudio))
        blocks.append(.column(.center, spacing: .m, fill: true, header))
        blocks.append(.divider)

        // Yomitan writes structured glossaries (senses, tags, examples); they render
        // natively. The full glossary is secondary when a main definition exists.
        var definitions: [CardBlock] = []
        let main = card.value(fields.mainDefinition)
        if let main {
            definitions.append(.rich(main, .body))
        }
        if fields.definition != fields.mainDefinition, let glossary = card.value(fields.definition) {
            definitions.append(.section(
                title: main == nil ? "Definition" : "Glossary",
                expanded: main == nil,
                [.rich(glossary, .body)]
            ))
        }
        definitions += images(card, fields.definitionPicture, maxHeight: 200)
        definitions += images(card, fields.picture, maxHeight: 240)
        if let misc = card.value(fields.miscInfo) {
            definitions.append(.source(misc))
        }
        blocks.append(.column(.leading, spacing: .m, fill: false, definitions))
        return .column(.center, spacing: .l, fill: false, blocks)
    }

    // MARK: Basic & Cloze

    static func basic(_ card: StudyCard, front: Int, back: Int, _ side: CardSide) -> CardBlock {
        var blocks = [field(card, front, font: .headword)]
        if side == .answer {
            blocks += [.divider, field(card, back, font: .title)]
        }
        return .column(.center, spacing: .l, fill: false, blocks)
    }

    static func cloze(_ card: StudyCard, text: Int, extra: Int?, _ side: CardSide) -> CardBlock {
        var blocks: [CardBlock] = [.cloze(Cloze.render(card.fields[text], clozeNumber: card.ord + 1, side: side))]
        if side == .answer, let extra, card.value(extra) != nil {
            blocks += [.divider, field(card, extra, font: .body)]
        }
        return .column(.center, spacing: .l, fill: false, blocks)
    }
}
