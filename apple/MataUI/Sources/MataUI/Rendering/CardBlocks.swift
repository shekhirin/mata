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
    /// Japanese text already split into ruby runs; `hideTarget` blanks the target word.
    /// `hideReadings` lays readings out invisibly, so revealing them later moves nothing.
    case ruby([VocabRuby], CardFont, hideTarget: Bool, hideReadings: Bool = false)
    /// The prompt, centred at the top of the card. Both sides draw the same stage with the
    /// same blocks, so the question holds still when the answer appears.
    case stage([CardBlock])
    /// A quiet centred line of small facts under the stage (pitch, audio, frequency).
    case byline([CardBlock])
    /// One numbered dictionary sense; `lead` sets the first sense as the answer itself when
    /// the note has no summary to do that.
    case sense(number: Int, String, lead: Bool)
    /// Supporting text set off by a rule on its leading edge (an example sentence and its
    /// translation).
    case quote([CardBlock])
    /// Small tags in a wrapping row (parts of speech, usage).
    case chips([String])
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

public enum CardAlignment: String, Sendable, Hashable, Codable, CaseIterable {
    case leading
    case center
}

public enum CardSpacing: String, Sendable, Hashable, Codable, CaseIterable {
    case s
    case m
    case l
}

public enum CardFont: String, Sendable, Hashable, Codable, CaseIterable {
    /// The word on the stage: the largest type on screen.
    case display
    case headword
    case title
    case body
    case sentence
    case caption
    case footnote
}

public enum CardTone: String, Sendable, Hashable, Codable, CaseIterable {
    case primary
    case secondary
}

extension CardRenderer {
    /// The native block tree for `side`, or nil when the card uses its HTML.
    func blocks(for card: StudyCard, side: CardSide, options: VocabDisplayOptions = VocabDisplayOptions()) -> CardBlock? {
        switch self {
        case .vocab(let note): VocabBlocks.blocks(note, side: side, options: options)
        case .native(let layout, _): CardBlocks.layout(layout, card, side)
        case .web: nil
        }
    }
}

enum CardBlocks {
    // MARK: Shared

    static func audio(_ field: String?) -> [CardBlock] {
        let names = field.map(AnkiFieldText.soundFilenames) ?? []
        return names.isEmpty ? [] : [.audio(names)]
    }

    static func audio(names: [String]) -> [CardBlock] {
        names.isEmpty ? [] : [.audio(names)]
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

    /// The furigana form when given and filled, else the plain word.
    static func headword(_ card: StudyCard, text: Int, furigana: Int?) -> CardBlock {
        if let furigana = card.value(furigana) {
            return .furigana(furigana, .headword, hideEmphasis: false)
        }
        return .text(AnkiFieldText.plainText(card.fields[text]), .headword, .primary, .leading)
    }
}

// MARK: - Layouts

extension CardBlocks {
    /// The block tree a native layout draws for `side` of `card`.
    ///
    /// Every field the layout references must resolve in the card's notetype; the
    /// registry checks that before choosing a layout, so a field that vanished here is a
    /// programming error, not user data.
    static func layout(_ layout: TemplateLayout, _ card: StudyCard, _ side: CardSide) -> CardBlock {
        let resolver = LayoutResolver(card: card, side: side)
        let active = layout.variants.first { resolver.value($0.when) != nil }?.layout ?? layout.base
        return .column(.center, spacing: .l, fill: false, resolver.blocks(active.nodes))
    }
}

private struct LayoutResolver {
    var card: StudyCard
    var side: CardSide

    func index(_ ref: FieldRef) -> Int {
        guard let index = ref.index(in: card.notetype) else {
            preconditionFailure("layout field \(ref.name) is not in notetype \(card.notetype.name)")
        }
        return index
    }

    func value(_ ref: FieldRef?) -> String? {
        ref.flatMap { card.value(index($0)) }
    }

    func isShown(_ node: LayoutNode) -> Bool {
        guard node.sides.includes(side) else { return false }
        switch node.condition {
        case nil: return true
        case .anyFilled(let refs): return refs.contains { value($0) != nil }
        case .allEmpty(let refs): return refs.allSatisfy { value($0) == nil }
        }
    }

    func blocks(_ nodes: [LayoutNode]) -> [CardBlock] {
        nodes.filter(isShown).flatMap { blocks($0.element) }
    }

    func blocks(_ element: LayoutElement) -> [CardBlock] {
        switch element {
        case .column(let alignment, let spacing, let fill, let children):
            return [.column(alignment, spacing: spacing, fill: fill, blocks(children))]
        case .row(let spacing, let children):
            return [.row(spacing: spacing, blocks(children))]
        case .stage(let children):
            let inner = blocks(children)
            return inner.isEmpty ? [] : [.stage(inner)]
        case .quote(let children):
            let inner = blocks(children)
            return inner.isEmpty ? [] : [.quote(inner)]
        case .headword(let text, let furigana, let furiganaOn):
            return [CardBlocks.headword(card, text: index(text), furigana: furiganaOn.includes(side) ? furigana.map(index) : nil)]
        case .sentence(let text, let furigana, let furiganaOn, let hideTarget):
            let source = (furiganaOn.includes(side) ? value(furigana) : nil) ?? value(text)
            return source.map { [.furigana($0, .sentence, hideEmphasis: hideTarget && side == .question)] } ?? []
        case .text(let field, let font, let tone, let alignment):
            guard let value = value(field) else { return [] }
            let text = AnkiFieldText.plainText(value)
            return text.isEmpty ? [] : [.text(text, font, tone, alignment)]
        case .rich(let field, let font):
            return value(field).map { [.rich($0, font)] } ?? []
        case .section(let title, let expanded, let field, let font):
            return value(field).map { [.section(title: title, expanded: expanded, [.rich($0, font)])] } ?? []
        case .pitch(let pitch, let reading):
            return CardBlocks.pitch(card, pitch: index(pitch), reading: index(reading))
        case .audio(let field):
            return CardBlocks.audio(value(field))
        case .images(let field, let maxHeight):
            return CardBlocks.images(card, index(field), maxHeight: maxHeight)
        case .frequency(let rank, let entries):
            return LapisFrequency(rank: value(rank), entries: value(entries)).map { [.frequency($0)] } ?? []
        case .source(let field):
            return value(field).map { [.source($0)] } ?? []
        case .chips(let field):
            let labels = value(field).map(RichHTML.listItems) ?? []
            return labels.isEmpty ? [] : [.chips(labels)]
        case .cloze(let field):
            return [.cloze(Cloze.render(card.fields[index(field)], clozeNumber: card.ord + 1, side: side))]
        case .divider:
            return [.divider]
        }
    }
}
