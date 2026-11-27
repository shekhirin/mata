import Foundation

/// A built-in native layout for a notetype Mata recognises.
public struct LayoutPreset: Sendable, Hashable {
    public var name: String
    public var layout: TemplateLayout
}

/// Recognises notetypes and builds their native layouts.
///
/// Matching is by notetype name plus a field signature, never name alone, so a user's
/// renamed or modified notetype falls back to its HTML rather than a native layout that
/// would drop fields. Field names are compared after normalization because published
/// versions of these notetypes differ in spacing ("Word Reading" vs "WordReading").
public enum LayoutPresets {
    public static func preset(for notetype: Notetype, templateIndex: Int) -> LayoutPreset? {
        guard notetype.templates.indices.contains(templateIndex) else { return nil }
        let roles = FieldRoles(notetype.fields)
        let name = notetype.name.lowercased()
        let ref = { (index: Int) in FieldRef(notetype, index) }

        if let kaishi = roles.kaishi(), name.contains("kaishi") {
            return LayoutPreset(name: "Kaishi 1.5k", layout: kaishiLayout(kaishi, ref))
        }
        if let lapis = roles.lapis(), name.contains("lapis") {
            return LayoutPreset(name: "Lapis", layout: lapisLayout(lapis, ref))
        }
        if let text = roles["text"], isCloze(notetype) {
            return LayoutPreset(name: "Cloze", layout: clozeLayout(text: ref(text), extra: roles["backextra"].map(ref)))
        }
        if let (front, back) = basicSides(notetype, roles, templateIndex) {
            return LayoutPreset(name: "Basic", layout: basicLayout(front: ref(front), back: ref(back)))
        }
        return nil
    }

    private static func isCloze(_ notetype: Notetype) -> Bool {
        notetype.templates.count == 1
            && notetype.templates[0].qfmt.trimmingCharacters(in: .whitespacesAndNewlines) == "{{cloze:Text}}"
    }

    /// Two-field Front/Back notetypes whose template asks one field and answers the other,
    /// as stock "Basic" and both cards of "Basic (and reversed card)" do. Conditional
    /// templates ("optional reversed") have their own logic and keep their HTML.
    private static func basicSides(_ notetype: Notetype, _ roles: FieldRoles, _ templateIndex: Int) -> (Int, Int)? {
        guard notetype.fields.count == 2, let front = roles["front"], let back = roles["back"] else { return nil }
        switch notetype.templates[templateIndex].qfmt.trimmingCharacters(in: .whitespacesAndNewlines) {
        case "{{\(notetype.fields[front])}}": return (front, back)
        case "{{\(notetype.fields[back])}}": return (back, front)
        default: return nil
        }
    }

    // MARK: Basic & Cloze

    /// A field's text, then its images and audio.
    static func fieldStack(_ field: FieldRef, font: CardFont, sides: SideFilter = .both,
                           condition: LayoutCondition? = nil) -> LayoutNode {
        LayoutNode(.column(alignment: .center, spacing: .m, fill: false, children: [
            LayoutNode(.text(field: field, font: font, tone: .primary, alignment: .center)),
            LayoutNode(.images(field: field, maxHeight: 280)),
            LayoutNode(.audio(field: field)),
        ]), sides: sides, condition: condition)
    }

    static func basicLayout(front: FieldRef, back: FieldRef) -> TemplateLayout {
        TemplateLayout(base: NativeLayout([
            fieldStack(front, font: .headword),
            LayoutNode(.divider, sides: .answer),
            fieldStack(back, font: .title, sides: .answer),
        ]), markup: .simple)
    }

    static func clozeLayout(text: FieldRef, extra: FieldRef?) -> TemplateLayout {
        var nodes = [LayoutNode(.cloze(field: text))]
        if let extra {
            nodes += [
                LayoutNode(.divider, sides: .answer, condition: .anyFilled([extra])),
                fieldStack(extra, font: .body, sides: .answer, condition: .anyFilled([extra])),
            ]
        }
        return TemplateLayout(base: NativeLayout(nodes), markup: .simple)
    }

    // MARK: Kaishi 1.5k

    static func kaishiLayout(_ fields: KaishiFields, _ ref: (Int) -> FieldRef) -> TemplateLayout {
        let word = ref(fields.word)
        let furigana = fields.furigana.map(ref)
        let reading = fields.reading.map(ref)

        // Readings stay hidden on the front: recognising the word is the test.
        var head = [LayoutNode(.headword(text: word, furigana: furigana, furiganaOn: .answer))]
        if let reading {
            head.append(LayoutNode(.text(field: reading, font: .body, tone: .secondary, alignment: .leading),
                                   sides: .answer, condition: furigana.map { .allEmpty([$0]) }))
        }
        if let pitch = fields.pitchAccent.map(ref), let reading {
            head.append(LayoutNode(.pitch(pitch: pitch, reading: reading), sides: .answer))
        }
        if let audio = fields.audio.map(ref) {
            head.append(LayoutNode(.audio(field: audio), sides: .answer))
        }

        var answer = [LayoutNode(.column(alignment: .center, spacing: .s, fill: true, children: [
            LayoutNode(.text(field: ref(fields.meaning), font: .title, tone: .primary, alignment: .leading)),
        ]))]
        let sentenceFurigana = fields.sentenceFurigana.map(ref)
        if let sentence = fields.sentence.map(ref) ?? sentenceFurigana {
            var lines = [LayoutNode(.sentence(text: sentence, furigana: sentenceFurigana, furiganaOn: .both, hideTarget: false))]
            if let meaning = fields.sentenceMeaning.map(ref) {
                lines.append(LayoutNode(.text(field: meaning, font: .caption, tone: .secondary, alignment: .leading)))
            }
            if let audio = fields.sentenceAudio.map(ref) {
                lines.append(LayoutNode(.audio(field: audio)))
            }
            answer.append(LayoutNode(.column(alignment: .center, spacing: .s, fill: true, children: lines),
                                     condition: .anyFilled([sentenceFurigana, sentence].compactMap { $0 })))
        }
        if let picture = fields.picture.map(ref) {
            answer.append(LayoutNode(.images(field: picture, maxHeight: 240)))
        }
        if let notes = fields.notes.map(ref) {
            answer.append(LayoutNode(.section(title: "Notes", expanded: false, field: notes, font: .caption)))
        }

        return TemplateLayout(base: NativeLayout([
            LayoutNode(.column(alignment: .center, spacing: .s, fill: false, children: head)),
            LayoutNode(.divider, sides: .answer),
            LayoutNode(.column(alignment: .leading, spacing: .m, fill: false, children: answer), sides: .answer),
        ]), markup: .rich)
    }

    // MARK: Lapis

    /// Lapis card styles, chosen by its flag fields; listed by precedence.
    enum LapisStyle: CaseIterable {
        case audio, sentence, click, wordAndSentence, word

        var name: String {
            switch self {
            case .audio: "Audio card"
            case .sentence: "Sentence card"
            case .click: "Click card"
            case .wordAndSentence: "Word and sentence card"
            case .word: "Word card"
            }
        }

        func flag(_ fields: LapisFields) -> Int? {
            switch self {
            case .audio: fields.isAudioCard
            case .sentence: fields.isSentenceCard
            case .click: fields.isClickCard
            case .wordAndSentence: fields.isWordAndSentenceCard
            case .word: nil
            }
        }
    }

    static func lapisLayout(_ fields: LapisFields, _ ref: (Int) -> FieldRef) -> TemplateLayout {
        let variants = LapisStyle.allCases.compactMap { style -> LayoutVariant? in
            guard let flag = style.flag(fields) else { return nil }
            return LayoutVariant(name: style.name, when: ref(flag), layout: lapisSide(style, fields, ref))
        }
        return TemplateLayout(base: lapisSide(.word, fields, ref), variants: variants, markup: .rich)
    }

    private static func lapisSide(_ style: LapisStyle, _ fields: LapisFields, _ ref: (Int) -> FieldRef) -> NativeLayout {
        let expression = LayoutNode(.headword(text: ref(fields.expression), furigana: fields.furigana.map(ref), furiganaOn: .answer))
        let sentenceField = fields.sentence.map(ref)
        let sentenceFurigana = fields.sentenceFurigana.map(ref)
        func sentence(hideTarget: Bool = false, sides: SideFilter = .both) -> LayoutNode? {
            guard let text = sentenceField else { return nil }
            return LayoutNode(.sentence(text: text, furigana: sentenceFurigana, furiganaOn: .answer, hideTarget: hideTarget),
                              sides: sides)
        }
        /// The sentence when there is one, else the headword in its place.
        /// The answer reads the furigana sentence first, so each side tests its own source.
        func sentenceOrExpression(hideTarget: Bool) -> [LayoutNode] {
            guard let text = sentenceField else { return [expression] }
            let sources: [(SideFilter, [FieldRef])] = [
                (.question, [text]),
                (.answer, [sentenceFurigana, text].compactMap { $0 }),
            ]
            return sources.flatMap { sides, fields -> [LayoutNode] in
                guard var line = sentence(hideTarget: hideTarget, sides: sides) else { return [] }
                line.condition = .anyFilled(fields)
                var fallback = expression
                fallback.sides = sides
                fallback.condition = .allEmpty(fields)
                return [line, fallback]
            }
        }
        let audio = fields.audio.map(ref)

        var nodes: [LayoutNode] = []
        if fields.frequency != nil || fields.frequencySort != nil {
            nodes.append(LayoutNode(.frequency(rank: fields.frequencySort.map(ref), entries: fields.frequency.map(ref))))
        }
        switch style {
        case .word:
            nodes.append(expression)
        case .sentence:
            nodes += sentenceOrExpression(hideTarget: false)
        case .wordAndSentence:
            nodes.append(expression)
            nodes += sentence().map { [$0] } ?? []
        case .click:
            // The mined word is blanked until the answer side.
            nodes += sentenceOrExpression(hideTarget: true)
        case .audio:
            // The answer side's header shows the expression, so only the prompt lives here.
            if let audio {
                nodes.append(LayoutNode(.audio(field: audio), sides: .question))
            }
        }
        if let hint = fields.hint.map(ref) {
            nodes.append(LayoutNode(.text(field: hint, font: .caption, tone: .secondary, alignment: .leading), sides: .question))
        }

        // Header: the word's pronunciation, then the sentence it was mined from — the
        // context comes before the dictionary, as in Lapis.
        var pronunciation: [LayoutNode] = []
        // Styles whose front hid the headword reveal it here.
        if style == .sentence || style == .click || style == .audio {
            pronunciation.append(expression)
        }
        if let pitch = fields.pitchPosition.map(ref), let reading = fields.reading.map(ref) {
            pronunciation.append(LayoutNode(.pitch(pitch: pitch, reading: reading)))
        }
        if let audio {
            pronunciation.append(LayoutNode(.audio(field: audio)))
        }
        var header = [LayoutNode(.row(spacing: .m, children: pronunciation))]
        if style == .word, let line = sentence() {
            header.append(line)
        }
        if let sentenceAudio = fields.sentenceAudio.map(ref) {
            header.append(LayoutNode(.audio(field: sentenceAudio)))
        }
        nodes.append(LayoutNode(.column(alignment: .center, spacing: .m, fill: true, children: header), sides: .answer))
        nodes.append(LayoutNode(.divider, sides: .answer))

        // Yomitan writes structured glossaries (senses, tags, examples); they render
        // natively. The full glossary is secondary when a main definition exists.
        var definitions: [LayoutNode] = []
        let main = fields.mainDefinition.map(ref)
        if let main {
            definitions.append(LayoutNode(.rich(field: main, font: .body)))
        }
        if fields.definition != fields.mainDefinition {
            let glossary = ref(fields.definition)
            if let main {
                definitions.append(LayoutNode(.section(title: "Glossary", expanded: false, field: glossary, font: .body),
                                              condition: .anyFilled([main])))
                definitions.append(LayoutNode(.section(title: "Definition", expanded: true, field: glossary, font: .body),
                                              condition: .allEmpty([main])))
            } else {
                definitions.append(LayoutNode(.section(title: "Definition", expanded: true, field: glossary, font: .body)))
            }
        }
        if let picture = fields.definitionPicture.map(ref) {
            definitions.append(LayoutNode(.images(field: picture, maxHeight: 200)))
        }
        if let picture = fields.picture.map(ref) {
            definitions.append(LayoutNode(.images(field: picture, maxHeight: 240)))
        }
        if let misc = fields.miscInfo.map(ref) {
            definitions.append(LayoutNode(.source(field: misc)))
        }
        nodes.append(LayoutNode(.column(alignment: .leading, spacing: .m, fill: false, children: definitions), sides: .answer))
        return NativeLayout(nodes)
    }
}
