import Foundation
import MataCore
import MataUI

extension MataCoreFFIClient: MataLayerClient {
    // MARK: History

    static func revision(_ info: NoteRevisionInfo) -> NoteRevision {
        NoteRevision(
            id: info.id, noteID: info.noteId, notetypeID: info.notetypeId,
            modified: Date(timeIntervalSince1970: TimeInterval(info.modifiedSecs)),
            fields: info.fields, tags: info.tags, deleted: info.deleted, synced: info.synced
        )
    }

    public func noteHistory(_ noteID: NoteID) async throws -> [NoteRevision] {
        try await mapped { try await collection.noteHistory(noteId: noteID) }.map(Self.revision)
    }

    public func deletedNotes() async throws -> [NoteRevision] {
        try await mapped { try await collection.deletedNotes() }.map(Self.revision)
    }

    public func restoreRevision(_ revisionID: Int64) async throws {
        _ = try await mapped { try await collection.restoreNoteRevision(revisionId: revisionID) }
    }

    public func undeleteNote(_ revisionID: Int64, into deckID: DeckID) async throws -> NoteID {
        try await mapped { try await collection.undeleteNote(revisionId: revisionID, deckId: deckID) }.id
    }

    // MARK: Conflicts

    static func flag(_ flag: MataCore.CardFlag) -> MataUI.CardFlag {
        switch flag {
        case .none: .none
        case .red: .red
        case .orange: .orange
        case .green: .green
        case .blue: .blue
        case .pink: .pink
        case .turquoise: .turquoise
        case .purple: .purple
        }
    }

    static func value(_ value: MataCore.ConflictValue) -> MataUI.ConflictValue {
        switch value {
        case .field(let text): .field(text)
        case .note(let fields, let tags): .note(fields: fields, tags: tags)
        case .schedule(let due, let interval, let reps, let lapses):
            .schedule(due: due, intervalDays: interval, reps: reps, lapses: lapses)
        case .deck(let id, let name): .deck(id: id, name: name)
        case .hidden(.shown): .visibility(.active)
        case .hidden(.suspended): .visibility(.suspended)
        case .hidden(.buried): .visibility(.buried)
        case .flag(let flag): .flag(Self.flag(flag))
        case .gone: .gone
        }
    }

    static func conflict(_ info: SyncConflictInfo) -> SyncConflict {
        let subject: MataUI.ConflictSubject = switch info.subject {
        case .noteField(let ord): .noteField(ord: Int(ord))
        case .wholeNote: .wholeNote
        case .cardSchedule: .cardSchedule
        case .cardDeck: .cardDeck
        case .cardHidden: .cardVisibility
        case .cardFlag: .cardFlag
        }
        return SyncConflict(
            id: info.id, subject: subject, noteID: info.noteId, cardID: info.cardId, keptLocal: info.keptLocal,
            current: value(info.current), lost: value(info.lost),
            modified: Date(timeIntervalSince1970: TimeInterval(info.modifiedSecs)), restorable: info.restorable
        )
    }

    public func syncConflicts() async throws -> [SyncConflict] {
        try await mapped { try await collection.syncConflicts() }.map(Self.conflict)
    }

    public func takeLostValue(_ conflictID: Int64) async throws {
        try await mapped { try await collection.takeLostValue(conflictId: conflictID) }
    }

    public func dismissConflict(_ conflictID: Int64) async throws {
        try await mapped { try await collection.dismissSyncConflict(conflictId: conflictID) }
    }

    // MARK: Fields

    static func kind(_ kind: ScalarKindInfo) -> FieldKind {
        switch kind {
        case .text: .text
        case .html: .html
        case .audio: .audio
        case .image: .image
        case .furigana: .furigana
        case .list(let separator): .list(separator: separator)
        }
    }

    static func field(_ info: NotetypeFieldInfo) -> NotetypeField {
        let content: FieldContent = switch info.kind {
        case .text: .single(.text)
        case .html: .single(.html)
        case .audio: .single(.audio)
        case .image: .single(.image)
        case .furigana: .single(.furigana)
        case .list(let separator): .single(.list(separator: separator))
        case .repeatableGroup(let fields): .group(fields: fields.map(\.name))
        }
        return NotetypeField(id: info.fieldId, ord: Int(info.ord), name: info.name, content: content)
    }

    static func ffiKind(_ kind: FieldKind) -> FieldKindInfo {
        switch kind {
        case .text: .text
        case .html: .html
        case .audio: .audio
        case .image: .image
        case .furigana: .furigana
        case .list(let separator): .list(separator: separator)
        }
    }

    static func ord(_ ord: Int) throws -> UInt32 {
        guard let value = UInt32(exactly: ord) else { throw MataCoreError.invalidInput("field position \(ord)") }
        return value
    }

    /// Field edits change the notetype's field list and templates, which the cache holds.
    private func editFields(_ body: () async throws -> [NotetypeFieldInfo]) async throws -> [NotetypeField] {
        let fields = try await mapped(body)
        notetypeCache = [:]
        return fields.map(Self.field)
    }

    public func notetypeFields(_ notetypeID: NotetypeID) async throws -> [NotetypeField] {
        try await mapped { try await collection.notetypeFields(notetypeId: notetypeID) }.map(Self.field)
    }

    public func addField(named name: String, at ord: Int, to notetypeID: NotetypeID) async throws -> [NotetypeField] {
        let ord = try Self.ord(ord)
        return try await editFields { try await collection.addField(notetypeId: notetypeID, name: name, ord: ord) }
    }

    public func renameField(_ fieldID: Int64, to name: String, in notetypeID: NotetypeID) async throws -> [NotetypeField] {
        try await editFields { try await collection.renameField(notetypeId: notetypeID, fieldId: fieldID, name: name) }
    }

    public func moveField(_ fieldID: Int64, to ord: Int, in notetypeID: NotetypeID) async throws -> [NotetypeField] {
        let ord = try Self.ord(ord)
        return try await editFields { try await collection.moveField(notetypeId: notetypeID, fieldId: fieldID, ord: ord) }
    }

    public func removeField(_ fieldID: Int64, from notetypeID: NotetypeID) async throws -> [NotetypeField] {
        try await editFields { try await collection.removeField(notetypeId: notetypeID, fieldId: fieldID) }
    }

    public func setFieldKind(_ kind: FieldKind, of fieldID: Int64, in notetypeID: NotetypeID) async throws -> [NotetypeField] {
        let kind = Self.ffiKind(kind)
        return try await mapped {
            try await collection.setFieldKind(notetypeId: notetypeID, fieldId: fieldID, kind: kind)
        }.map(Self.field)
    }

    // MARK: Card types

    static func template(_ spec: TemplateSpec) -> CardTemplateInfo {
        CardTemplateInfo(name: spec.name, questionFormat: spec.qfmt, answerFormat: spec.afmt)
    }

    /// Card-type edits change templates and styling, which the cache and render styles hold.
    private func editNotetype(_ body: () async throws -> NotetypeInfo) async throws -> Notetype {
        let info = try await mapped(body)
        notetypeCache = [:]
        return Notetype(info: info, css: try await notetypeCSS(info.id))
    }

    public func notetypeCSS(_ notetypeID: NotetypeID) async throws -> String {
        try await mapped { try await collection.notetypeCss(notetypeId: notetypeID) }
    }

    public func setNotetypeCSS(_ css: String, of notetypeID: NotetypeID) async throws {
        try await mapped { try await collection.setNotetypeCss(notetypeId: notetypeID, css: css) }
        notetypeCache = [:]
    }

    public func updateCardTemplate(_ template: TemplateSpec, at ord: Int, in notetypeID: NotetypeID) async throws -> Notetype {
        let ord = try Self.ord(ord)
        let template = Self.template(template)
        return try await editNotetype {
            try await collection.updateCardTemplate(notetypeId: notetypeID, ord: ord, template: template)
        }
    }

    public func addCardTemplate(_ template: TemplateSpec, to notetypeID: NotetypeID) async throws -> Notetype {
        let template = Self.template(template)
        return try await editNotetype { try await collection.addCardTemplate(notetypeId: notetypeID, template: template) }
    }

    public func removeCardTemplate(at ord: Int, from notetypeID: NotetypeID) async throws -> Notetype {
        let ord = try Self.ord(ord)
        return try await editNotetype { try await collection.removeCardTemplate(notetypeId: notetypeID, ord: ord) }
    }

    public func renameNotetype(_ notetypeID: NotetypeID, to name: String) async throws -> Notetype {
        try await editNotetype { try await collection.renameNotetype(notetypeId: notetypeID, name: name) }
    }

    public func cloneNotetype(_ notetypeID: NotetypeID, named name: String) async throws -> Notetype {
        try await editNotetype { try await collection.cloneNotetype(notetypeId: notetypeID, name: name) }
    }

    public func deleteNotetype(_ notetypeID: NotetypeID) async throws -> DeleteNotesResult {
        let summary = try await mapped { try await collection.deleteNotetype(notetypeId: notetypeID) }
        notetypeCache = [:]
        return DeleteNotesResult(deletedNotes: Int(summary.deletedNotes), deletedCards: Int(summary.deletedCards))
    }

    public func defaultNotetypeChange(from oldID: NotetypeID, to newID: NotetypeID) async throws -> NotetypeChangeMap {
        let info = try await mapped {
            try await collection.defaultNotetypeChange(oldNotetypeId: oldID, newNotetypeId: newID)
        }
        return NotetypeChangeMap(
            fields: info.fields.map { $0.map(Int.init) },
            templates: info.templates.map { $0.map { $0.map(Int.init) } }
        )
    }

    public func changeNotetype(
        of noteIDs: [NoteID], from oldID: NotetypeID, to newID: NotetypeID, map: NotetypeChangeMap
    ) async throws -> ChangeNotetypeResult {
        let slots = { (slots: [Int?]) throws -> [UInt32?] in try slots.map { try $0.map(Self.ord) } }
        let info = NotetypeChangeMapInfo(fields: try slots(map.fields), templates: try map.templates.map(slots))
        let summary = try await mapped {
            try await collection.changeNotetype(noteIds: noteIDs, oldNotetypeId: oldID, newNotetypeId: newID, map: info)
        }
        notetypeCache = [:]
        return ChangeNotetypeResult(
            changedNotes: Int(summary.changedNotes),
            removedCards: Int(summary.removedCards),
            addedCards: Int(summary.addedCards)
        )
    }

    // MARK: Links

    static func linkKind(_ kind: MataUI.NoteLinkKind) -> MataCore.NoteLinkKind {
        switch kind {
        case .reference: .reference
        case .sibling: .sibling
        case .prerequisite: .prerequisite
        }
    }

    static func link(_ info: NoteLinkInfo) -> NoteLink {
        let kind: MataUI.NoteLinkKind = switch info.kind {
        case .reference: .reference
        case .sibling: .sibling
        case .prerequisite: .prerequisite
        }
        return NoteLink(
            id: info.id, kind: kind, otherNoteID: info.otherNoteId, outgoing: info.outgoing,
            otherPreview: info.otherPreview
        )
    }

    public func noteLinks(_ noteID: NoteID) async throws -> [NoteLink] {
        try await mapped { try await collection.noteLinks(noteId: noteID) }.map(Self.link)
    }

    public func linkNote(_ noteID: NoteID, to otherNoteID: NoteID, kind: MataUI.NoteLinkKind) async throws -> NoteLink {
        let kind = Self.linkKind(kind)
        return Self.link(try await mapped {
            try await collection.linkNotes(noteId: noteID, otherNoteId: otherNoteID, kind: kind)
        })
    }

    public func removeLink(_ link: NoteLink, of noteID: NoteID) async throws {
        let (src, dst) = link.outgoing ? (noteID, link.otherNoteID) : (link.otherNoteID, noteID)
        let kind = Self.linkKind(link.kind)
        _ = try await mapped { try await collection.unlinkNotes(srcNoteId: src, dstNoteId: dst, kind: kind) }
    }

    // MARK: Retention

    public func historyRetention() async throws -> HistoryRetention {
        let days = try await mapped { try await collection.historyRetentionDays() }
        return days.map { .days(Int($0)) } ?? .forever
    }

    public func setHistoryRetention(_ retention: HistoryRetention) async throws {
        let days: UInt32?
        switch retention {
        case .forever:
            days = nil
        case .days(let n):
            guard let value = UInt32(exactly: n) else { throw MataCoreError.invalidInput("keep history for \(n) days") }
            days = value
        }
        try await mapped { try await collection.setHistoryRetentionDays(days: days) }
    }

    public func applyHistoryRetention() async throws -> Int {
        Int(try await mapped { try await collection.applyHistoryRetention() })
    }
}
