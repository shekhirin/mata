import Foundation

/// A built-in native layout for a notetype Mata recognises.
public struct LayoutPreset: Sendable, Hashable {
    public var name: String
    public var layout: TemplateLayout
}

/// Native layouts for Anki's stock Basic and Cloze notetypes and for Japanese grammar
/// notetypes. Vocab notetypes (Kaishi, Lapis) are recognised by the core, which parses
/// their notes; see `VocabBlocks`.
///
/// Matching is by field signature and template, so a reworked notetype keeps its HTML.
/// Field names are compared after normalization ("Back Extra" vs "BackExtra").
public enum LayoutPresets {
    public static func preset(for notetype: Notetype, templateIndex: Int) -> LayoutPreset? {
        guard notetype.templates.indices.contains(templateIndex) else { return nil }
        let roles = FieldRoles(notetype.fields)
        let ref = { (index: Int) in FieldRef(notetype, index) }

        if let text = roles["text"], isCloze(notetype) {
            return LayoutPreset(name: "Cloze", layout: clozeLayout(text: ref(text), extra: roles["backextra"].map(ref)))
        }
        if let (front, back) = basicSides(notetype, roles, templateIndex) {
            return LayoutPreset(name: "Basic", layout: basicLayout(front: ref(front), back: ref(back)))
        }
        if let grammar = GrammarFields(notetype, roles, templateIndex) {
            return LayoutPreset(name: "Grammar", layout: grammarLayout(grammar))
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

    // MARK: Grammar

    /// The pattern on the stage with a few examples for context; the answer adds what the
    /// pattern means, how it attaches, and every example.
    static func grammarLayout(_ fields: GrammarFields) -> TemplateLayout {
        func example(_ field: FieldRef) -> LayoutNode {
            LayoutNode(.quote(children: [LayoutNode(.rich(field: field, font: .sentence))]), condition: .anyFilled([field]))
        }
        var explanation = [LayoutNode]()
        if let level = fields.level {
            explanation.append(LayoutNode(.chips(field: level)))
        }
        explanation.append(LayoutNode(.rich(field: fields.meaning, font: .title)))
        explanation += [fields.connection, fields.notes].compactMap { $0 }.map { field in
            LayoutNode(.section(title: field.name, expanded: true, field: field, font: .body))
        }
        let prompt = fields.examples.prefix(GrammarFields.promptExamples)
        return TemplateLayout(base: NativeLayout([
            LayoutNode(.stage(children: [LayoutNode(.text(field: fields.pattern, font: .headword, tone: .primary, alignment: .center))])),
            LayoutNode(.column(alignment: .leading, spacing: .m, fill: true, children: prompt.map(example)), sides: .question),
            LayoutNode(.column(alignment: .leading, spacing: .m, fill: true, children: explanation), sides: .answer),
            LayoutNode(.divider, sides: .answer, condition: .anyFilled(fields.examples)),
            LayoutNode(.column(alignment: .leading, spacing: .m, fill: true, children: fields.examples.map(example)), sides: .answer),
        ]), markup: .rich)
    }
}

/// The fields of a grammar notetype shaped like the shared "文法" deck: a pattern (文型)
/// asked by the template, its meaning (意味), and numbered examples (例文1, 例文2, …), with
/// optional connection (接続), JLPT level and notes (備考).
struct GrammarFields {
    /// The deck's own template shows this many examples with the question.
    static let promptExamples = 3

    var pattern: FieldRef
    var meaning: FieldRef
    var examples: [FieldRef]
    var connection: FieldRef?
    var level: FieldRef?
    var notes: FieldRef?

    init?(_ notetype: Notetype, _ roles: FieldRoles, _ templateIndex: Int) {
        guard let pattern = roles["文型"], let meaning = roles["意味"],
              notetype.templates[templateIndex].qfmt.contains("{{\(notetype.fields[pattern])}}")
        else { return nil }
        let prefix = "例文"
        let numbered = notetype.fields.indices.compactMap { index -> (number: Int, index: Int)? in
            let name = FieldRoles.normalize(notetype.fields[index])
            guard name.hasPrefix(prefix), let number = Int(name.dropFirst(prefix.count)) else { return nil }
            return (number, index)
        }
        guard !numbered.isEmpty else { return nil }
        let ref = { (index: Int) in FieldRef(notetype, index) }
        self.pattern = ref(pattern)
        self.meaning = ref(meaning)
        self.examples = numbered.sorted { $0.number < $1.number }.map { ref($0.index) }
        self.connection = roles["接続"].map(ref)
        self.level = roles["jlptレベル"].map(ref)
        self.notes = roles["備考"].map(ref)
    }
}
