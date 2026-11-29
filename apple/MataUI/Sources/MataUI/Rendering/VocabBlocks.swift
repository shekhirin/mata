import Foundation

/// The one native layout of a vocab card. Opinionated by design: what each side shows is
/// fixed, and `VocabDisplayOptions` only hides parts.
enum VocabBlocks {
    static func blocks(_ note: VocabNote, side: CardSide, options: VocabDisplayOptions) -> CardBlock {
        let kind = options.cardStyles ? note.kind : .word
        var blocks: [CardBlock] = [.stage(stage(note, kind: kind, side: side))]
        if side == .answer {
            blocks += answer(note, kind: kind, options: options)
        }
        return .column(.leading, spacing: .l, fill: true, blocks)
    }

    // MARK: Stage

    /// The prompt, identical in layout on both sides: the answer only reveals readings and a
    /// click card's blanked word, which the question already reserves room for.
    private static func stage(_ note: VocabNote, kind: VocabCardKind, side: CardSide) -> [CardBlock] {
        let question = side == .question
        let word = headword(note.word, font: .display, hideReading: question)
        switch kind {
        case .word:
            return [word]
        case .wordAndSentence:
            guard let sentence = note.sentence else { return [word] }
            return [word, .ruby(sentence.text, .sentence, hideTarget: false, hideReadings: question)]
        case .sentence, .click:
            guard let sentence = note.sentence else { return [word] }
            // The answer names the word under the stage instead.
            return [.ruby(sentence.text, .sentence, hideTarget: kind == .click && question, hideReadings: question)]
        case .audio:
            let audio = CardBlocks.audio(names: note.word.audio)
            return audio.isEmpty ? [word] : audio
        }
    }

    /// Whether the stage shows the sentence, so the answer need not repeat it.
    private static func stagesSentence(_ note: VocabNote, kind: VocabCardKind) -> Bool {
        note.sentence != nil && (kind == .wordAndSentence || kind == .sentence || kind == .click)
    }

    /// The word as written, with furigana when the note has it.
    private static func headword(_ word: VocabWord, font: CardFont, hideReading: Bool) -> CardBlock {
        if word.furigana.contains(where: { $0.reading != nil }) {
            return .ruby(word.furigana, font, hideTarget: false, hideReadings: hideReading)
        }
        return .text(word.text, font, .primary, .center)
    }

    // MARK: Answer

    private static func answer(_ note: VocabNote, kind: VocabCardKind, options: VocabDisplayOptions) -> [CardBlock] {
        var out: [CardBlock] = []
        // Styles whose stage never shows the word name it here.
        let stageHidesWord = kind == .audio && !note.word.audio.isEmpty || (kind == .sentence || kind == .click) && note.sentence != nil
        if stageHidesWord {
            out.append(headword(note.word, font: .headword, hideReading: false))
        }

        var chips: [CardBlock] = []
        let pitch = options.pitch ? note.word.pitch.compactMap(pitch) : []
        // A reading only when neither furigana nor a pitch graph spells it out.
        if pitch.isEmpty, let reading = note.word.reading, !note.word.furigana.contains(where: { $0.reading != nil }), reading != note.word.text {
            chips.append(.text(reading, .body, .primary, .leading))
        }
        chips += pitch
        chips += CardBlocks.audio(names: note.word.audio)
        if options.frequency, let badge = frequency(note.frequency) {
            chips.append(.frequency(badge))
        }
        if !chips.isEmpty {
            out.append(.row(spacing: .s, chips))
        }
        if let summary = note.definitions.summary {
            out.append(.text(summary, .title, .primary, .leading))
        }
        if let sentence = note.sentence {
            var quote: [CardBlock] = []
            if !stagesSentence(note, kind: kind) {
                quote.append(.ruby(sentence.text, .sentence, hideTarget: false))
            }
            if let translation = sentence.translation {
                quote.append(.text(translation, .caption, .secondary, .leading))
            }
            quote += CardBlocks.audio(names: sentence.audio)
            if !quote.isEmpty {
                out.append(.quote(quote))
            }
        }
        if options.pictures {
            out += note.pictures.map { .image($0, maxHeight: 320) }
        }

        var body: [CardBlock] = []
        for entry in note.definitions.entries {
            body += definition(entry, full: options.fullDefinitions)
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
