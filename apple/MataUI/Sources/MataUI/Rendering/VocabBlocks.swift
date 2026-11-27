import Foundation

/// The one native layout of a vocab card. Opinionated by design: what each side shows is
/// fixed, and `VocabDisplayOptions` only hides parts.
enum VocabBlocks {
    static func blocks(_ note: VocabNote, side: CardSide, options: VocabDisplayOptions) -> CardBlock {
        let kind = options.cardStyles ? note.kind : .word
        var blocks: [CardBlock] = []
        if options.frequency, let badge = frequency(note.frequency) {
            blocks.append(.frequency(badge))
        }
        blocks += front(note, kind: kind, side: side)
        if side == .answer {
            blocks += answer(note, kind: kind, options: options)
        }
        return .column(.center, spacing: .l, fill: false, blocks)
    }

    // MARK: Front

    /// The prompt. Readings stay hidden on the question: recognising the word is the test.
    private static func front(_ note: VocabNote, kind: VocabCardKind, side: CardSide) -> [CardBlock] {
        let question = side == .question
        let sentence = note.sentence.map { question ? plain($0.text) : $0.text }
        switch kind {
        case .word:
            return [headword(note.word, withReading: !question)]
        case .wordAndSentence:
            var out = [headword(note.word, withReading: !question)]
            if question, let sentence {
                out.append(.ruby(sentence, .sentence, hideTarget: false))
            }
            return out
        case .sentence, .click:
            guard let sentence else { return [headword(note.word, withReading: !question)] }
            // The answer reveals the word in the header instead.
            return question ? [.ruby(sentence, .sentence, hideTarget: kind == .click)] : []
        case .audio:
            return question ? CardBlocks.audio(names: note.word.audio) : []
        }
    }

    /// The word as written, with furigana on the answer when the note has it.
    private static func headword(_ word: VocabWord, withReading: Bool) -> CardBlock {
        if withReading, !word.furigana.isEmpty, word.furigana.contains(where: { $0.reading != nil }) {
            return .ruby(word.furigana, .headword, hideTarget: false)
        }
        return .text(word.text, .headword, .primary, .leading)
    }

    // MARK: Answer

    private static func answer(_ note: VocabNote, kind: VocabCardKind, options: VocabDisplayOptions) -> [CardBlock] {
        var header: [CardBlock] = []
        // Styles whose front hid the word reveal it here.
        if kind == .audio || (kind == .sentence || kind == .click) && note.sentence != nil {
            header.append(headword(note.word, withReading: true))
        }
        // A reading line only when furigana cannot show it.
        if let reading = note.word.reading, !note.word.furigana.contains(where: { $0.reading != nil }), reading != note.word.text {
            header.append(.text(reading, .body, .secondary, .center))
        }
        var pronunciation: [CardBlock] = []
        if options.pitch {
            pronunciation += note.word.pitch.compactMap(pitch)
        }
        pronunciation += CardBlocks.audio(names: note.word.audio)
        if !pronunciation.isEmpty {
            header.append(.row(spacing: .m, pronunciation))
        }
        if let sentence = note.sentence {
            header.append(.ruby(sentence.text, .sentence, hideTarget: false))
            if let translation = sentence.translation {
                header.append(.text(translation, .caption, .secondary, .center))
            }
            header += CardBlocks.audio(names: sentence.audio)
        }

        var body: [CardBlock] = []
        if let summary = note.definitions.summary {
            body.append(.column(.center, spacing: .s, fill: true, [.text(summary, .title, .primary, .center)]))
        }
        for entry in note.definitions.entries {
            body += definition(entry, full: options.fullDefinitions)
        }
        if options.pictures {
            body += note.pictures.map { .image($0, maxHeight: 240) }
        }
        var notes: [String] = []
        if let text = note.notes { notes.append(text) }
        if options.pitch, let text = note.word.pitchNotes { notes.append(text) }
        if !notes.isEmpty {
            body.append(.section(title: "Notes", expanded: false, notes.map { .text($0, .caption, .primary, .leading) }))
        }
        if options.source, let source = note.source {
            body.append(.source(source.label))
        }

        var out: [CardBlock] = [.column(.center, spacing: .m, fill: true, header)]
        if !body.isEmpty {
            out += [.divider, .column(.leading, spacing: .m, fill: false, body)]
        }
        return out
    }

    /// One dictionary's entry: part-of-speech chips per group, then numbered senses.
    private static func definition(_ entry: VocabDictionaryEntry, full: Bool) -> [CardBlock] {
        var out: [CardBlock] = []
        var number = 0
        for group in entry.groups {
            let chips = group.partsOfSpeech.map(\.label) + group.restrictions.map { "\($0) only" }
            if !chips.isEmpty {
                out.append(.chips(chips))
            }
            for sense in group.senses where !sense.glosses.isEmpty {
                number += 1
                out.append(.column(.leading, spacing: .s, fill: false, senseBlocks(sense, number: number, full: full)))
            }
        }
        if full, !entry.forms.isEmpty {
            let forms = entry.forms.map { "\($0.text)【\($0.reading)】 \($0.status)" }.joined(separator: "\n")
            out.append(.text(forms, .footnote, .secondary, .leading))
        }
        return out
    }

    private static func senseBlocks(_ sense: VocabSense, number: Int, full: Bool) -> [CardBlock] {
        var out: [CardBlock] = []
        let tags = sense.tags.map(\.label) + sense.restrictions.map { "\($0) only" }
        if !tags.isEmpty {
            out.append(.chips(tags))
        }
        out.append(.text("\(circled(number)) \(sense.glosses.joined(separator: "; "))", .body, .primary, .leading))
        guard full else { return out }
        for info in sense.info {
            let line = info.label.isEmpty ? info.text : "\(info.label): \(info.text)"
            out.append(.text(line, .caption, .secondary, .leading))
        }
        for reference in sense.references {
            let arrow = reference.kind == .antonym ? "⇔" : "→"
            let line = [arrow, reference.word, reference.gloss].compactMap { $0 }.joined(separator: " ")
            out.append(.text(line, .caption, .secondary, .leading))
        }
        for example in sense.examples {
            out.append(.ruby(example.japanese, .caption, hideTarget: false))
            if !example.translation.isEmpty {
                out.append(.text(example.translation, .caption, .secondary, .leading))
            }
        }
        return out
    }

    /// ①–⑳, then plain numbers.
    static func circled(_ n: Int) -> String {
        (1...20).contains(n) ? String(UnicodeScalar(0x2460 + n - 1).map(Character.init) ?? "•") : "\(n)."
    }

    private static func plain(_ runs: [VocabRuby]) -> [VocabRuby] {
        runs.map { VocabRuby(base: $0.base, reading: nil, target: $0.target) }
    }

    private static func frequency(_ frequency: VocabFrequency?) -> LapisFrequency? {
        guard let frequency else { return nil }
        let entries = frequency.entries.map { "\($0.dictionary): \($0.value)" }
        guard let rank = frequency.rank.map(String.init) ?? frequency.entries.first?.value else { return nil }
        return LapisFrequency(rank: rank, list: entries)
    }

    private static func pitch(_ contour: VocabPitch) -> CardBlock? {
        guard !contour.morae.isEmpty, contour.morae.count == contour.high.count else { return nil }
        return .pitch(PitchAccent(contour: contour))
    }
}

extension PitchAccent {
    /// A contour the core decoded. The trailing particle is high only when the last mora
    /// is high and pitch does not fall after it (heiban).
    init(contour: VocabPitch) {
        let last = UInt32(contour.morae.count)
        let particleHigh = (contour.high.last ?? false) && !contour.drops.contains(last)
        self.init(morae: contour.morae, downstep: Int(contour.drops.first ?? 0), pattern: contour.high + [particleHigh])
    }
}
