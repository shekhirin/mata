import Foundation

/// A built-in native layout for a notetype Mata recognises.
public struct LayoutPreset: Sendable, Hashable {
    public var name: String
    public var layout: TemplateLayout
}

/// Native layouts for Anki's stock Basic and Cloze notetypes. Vocab notetypes (Kaishi,
/// Lapis) are recognised by the core, which parses their notes; see `VocabBlocks`.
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
}
