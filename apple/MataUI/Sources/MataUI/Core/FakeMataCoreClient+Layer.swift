import Foundation

/// The fake's Mata layer: plain arrays standing in for `collection.mata`.
struct FakeLayerState {
    /// What "now" is for history written and pruned by the fake.
    var now = Date(timeIntervalSince1970: 1_700_000_000)
    var revisions: [NoteRevision] = []
    var conflicts: [SyncConflict] = []
    var kinds: [Int64: FieldContent] = [:]
    var links: [(id: String, src: NoteID, dst: NoteID, kind: NoteLinkKind)] = []
    var retention = HistoryRetention.forever
    var nextID: Int64 = 1
    /// Word audio (`FakeMataCoreClient+Audio.swift`).
    var audio = FakeAudioState()
    /// What Empty Cards reports (`FakeMataCoreClient+Maintenance.swift`); tests set it.
    var emptyCards: [EmptyCardsNote] = []

    mutating func allocate() -> Int64 {
        defer { nextID += 1 }
        return nextID
    }

    mutating func record(_ note: Note, deleted: Bool = false) {
        revisions.append(NoteRevision(
            id: allocate(), noteID: note.id, notetypeID: note.notetypeID, modified: now,
            fields: note.fields, tags: note.tags, deleted: deleted
        ))
    }
}

extension FakeMataCoreClient: MataLayerClient {
    // MARK: Test setup

    public func setConflicts(_ conflicts: [SyncConflict]) { layer.conflicts = conflicts }
    public func setNow(_ now: Date) { layer.now = now }
    public func setFieldContent(_ content: FieldContent, of fieldID: Int64) { layer.kinds[fieldID] = content }

    /// Deletes a note the way the core does: its last content becomes a deleted revision.
    public func deleteNote(_ noteID: NoteID) throws {
        guard let note = notes.removeValue(forKey: noteID) else { throw MataCoreError.notFound("note \(noteID)") }
        layer.record(note, deleted: true)
    }

    // MARK: History

    public func noteHistory(_ noteID: NoteID) async throws -> [NoteRevision] {
        layer.revisions.filter { $0.noteID == noteID && !$0.deleted }
    }

    public func deletedNotes() async throws -> [NoteRevision] {
        layer.revisions.filter(\.deleted).reversed()
    }

    public func restoreRevision(_ revisionID: Int64) async throws {
        guard let revision = layer.revisions.first(where: { $0.id == revisionID && !$0.deleted }) else {
            throw MataCoreError.notFound("revision \(revisionID)")
        }
        guard let current = notes[revision.noteID] else { throw MataCoreError.notFound("note \(revision.noteID)") }
        let restored = Note(id: current.id, notetypeID: current.notetypeID, fields: revision.fields, tags: revision.tags)
        guard restored != current else { return }
        layer.record(current)
        notes[current.id] = restored
    }

    public func undeleteNote(_ revisionID: Int64, into deckID: DeckID) async throws -> NoteID {
        guard let index = layer.revisions.firstIndex(where: { $0.id == revisionID && $0.deleted }) else {
            throw MataCoreError.notFound("deleted note \(revisionID)")
        }
        guard deckList.contains(where: { $0.id == deckID }) else { throw MataCoreError.notFound("deck \(deckID)") }
        let revision = layer.revisions.remove(at: index)
        let id = (notes.keys.max() ?? 0) + 1
        notes[id] = Note(id: id, notetypeID: revision.notetypeID, fields: revision.fields, tags: revision.tags)
        return id
    }

    // MARK: Conflicts

    public func syncConflicts() async throws -> [SyncConflict] { layer.conflicts }

    public func takeLostValue(_ conflictID: Int64) async throws {
        guard let conflict = layer.conflicts.first(where: { $0.id == conflictID }) else {
            throw MataCoreError.notFound("sync conflict \(conflictID)")
        }
        guard conflict.restorable else { throw MataCoreError.invalidInput("a lost schedule cannot be taken back") }
        if let noteID = conflict.noteID, var note = notes[noteID] {
            switch (conflict.subject, conflict.lost) {
            case (.noteField(let ord), .field(let value)) where ord < note.fields.count:
                note.fields[ord] = value
            case (.wholeNote, .note(let fields, let tags)):
                note.fields = fields
                note.tags = tags
            default:
                break
            }
            if let previous = notes[noteID], previous != note { layer.record(previous) }
            notes[noteID] = note
        }
        layer.conflicts.removeAll { $0.id == conflictID }
    }

    public func dismissConflict(_ conflictID: Int64) async throws {
        guard layer.conflicts.contains(where: { $0.id == conflictID }) else {
            throw MataCoreError.notFound("sync conflict \(conflictID)")
        }
        layer.conflicts.removeAll { $0.id == conflictID }
    }

    // MARK: Fields

    private func notetypeIndex(_ id: NotetypeID) throws -> Int {
        guard let index = notetypeList.firstIndex(where: { $0.id == id }) else {
            throw MataCoreError.notFound("notetype \(id)")
        }
        // The core gives every field an id; fixtures may not.
        if notetypeList[index].fieldIDs.contains(nil) {
            notetypeList[index].fieldIDs = notetypeList[index].fieldIDs.map { $0 ?? layer.allocate() }
        }
        return index
    }

    private func fields(at index: Int) -> [NotetypeField] {
        let notetype = notetypeList[index]
        return zip(notetype.fields, notetype.fieldIDs).enumerated().map { ord, pair in
            let id = pair.1 ?? 0
            return NotetypeField(id: id, ord: ord, name: pair.0, content: layer.kinds[id] ?? .single(.html))
        }
    }

    private func fieldOrd(_ fieldID: Int64, at index: Int) throws -> Int {
        guard let ord = notetypeList[index].fieldIDs.firstIndex(of: fieldID) else {
            throw MataCoreError.notFound("field \(fieldID)")
        }
        return ord
    }

    private func checkName(_ name: String, at index: Int) throws -> String {
        let trimmed = name.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty else { throw MataCoreError.invalidInput("field name cannot be empty") }
        guard !notetypeList[index].fields.contains(trimmed) else {
            throw MataCoreError.invalidInput("field \(trimmed) already exists")
        }
        return trimmed
    }

    private func updateNotes(of notetypeID: NotetypeID, _ change: (inout [String]) -> Void) {
        for (id, note) in notes where note.notetypeID == notetypeID {
            var fields = note.fields
            change(&fields)
            notes[id]?.fields = fields
        }
    }

    public func notetypeFields(_ notetypeID: NotetypeID) async throws -> [NotetypeField] {
        fields(at: try notetypeIndex(notetypeID))
    }

    public func addField(named name: String, at ord: Int, to notetypeID: NotetypeID) async throws -> [NotetypeField] {
        let index = try notetypeIndex(notetypeID)
        let name = try checkName(name, at: index)
        guard (0...notetypeList[index].fields.count).contains(ord) else {
            throw MataCoreError.invalidInput("field position \(ord)")
        }
        notetypeList[index].fields.insert(name, at: ord)
        notetypeList[index].fieldIDs.insert(layer.allocate(), at: ord)
        updateNotes(of: notetypeID) { $0.insert("", at: min(ord, $0.count)) }
        return fields(at: index)
    }

    public func renameField(_ fieldID: Int64, to name: String, in notetypeID: NotetypeID) async throws -> [NotetypeField] {
        let index = try notetypeIndex(notetypeID)
        let ord = try fieldOrd(fieldID, at: index)
        guard notetypeList[index].fields[ord] != name else { return fields(at: index) }
        notetypeList[index].fields[ord] = try checkName(name, at: index)
        return fields(at: index)
    }

    public func moveField(_ fieldID: Int64, to ord: Int, in notetypeID: NotetypeID) async throws -> [NotetypeField] {
        let index = try notetypeIndex(notetypeID)
        let from = try fieldOrd(fieldID, at: index)
        guard notetypeList[index].fields.indices.contains(ord) else {
            throw MataCoreError.invalidInput("field position \(ord)")
        }
        let name = notetypeList[index].fields.remove(at: from)
        notetypeList[index].fields.insert(name, at: ord)
        let id = notetypeList[index].fieldIDs.remove(at: from)
        notetypeList[index].fieldIDs.insert(id, at: ord)
        updateNotes(of: notetypeID) { fields in
            guard fields.indices.contains(from), fields.indices.contains(ord) else { return }
            fields.insert(fields.remove(at: from), at: ord)
        }
        return fields(at: index)
    }

    public func removeField(_ fieldID: Int64, from notetypeID: NotetypeID) async throws -> [NotetypeField] {
        let index = try notetypeIndex(notetypeID)
        let ord = try fieldOrd(fieldID, at: index)
        let name = notetypeList[index].fields[ord]
        let used = notetypeList[index].templates.contains { $0.qfmt.contains("{{\(name)}}") || $0.afmt.contains("{{\(name)}}") }
        guard !used else { throw MataCoreError.invalidInput("a card template uses field \(name)") }
        notetypeList[index].fields.remove(at: ord)
        notetypeList[index].fieldIDs.remove(at: ord)
        updateNotes(of: notetypeID) { if $0.indices.contains(ord) { $0.remove(at: ord) } }
        return fields(at: index)
    }

    public func setFieldKind(_ kind: FieldKind, of fieldID: Int64, in notetypeID: NotetypeID) async throws -> [NotetypeField] {
        let index = try notetypeIndex(notetypeID)
        _ = try fieldOrd(fieldID, at: index)
        layer.kinds[fieldID] = kind == .html ? nil : .single(kind)
        return fields(at: index)
    }

    // MARK: Card types

    public func notetypeCSS(_ notetypeID: NotetypeID) async throws -> String {
        notetypeList[try notetypeIndex(notetypeID)].css
    }

    public func setNotetypeCSS(_ css: String, of notetypeID: NotetypeID) async throws {
        notetypeList[try notetypeIndex(notetypeID)].css = css
    }

    private func checkTemplate(_ template: TemplateSpec, at index: Int, replacing ord: Int?) throws -> TemplateSpec {
        let name = template.name.trimmingCharacters(in: .whitespaces)
        guard !name.isEmpty else { throw MataCoreError.invalidInput("card type name cannot be empty") }
        let others = notetypeList[index].templates.enumerated().filter { $0.offset != ord }
        guard !others.contains(where: { $0.element.name == name }) else {
            throw MataCoreError.invalidInput("card type name \(name) already used")
        }
        guard template.qfmt.contains("{{") else {
            throw MataCoreError.invalidInput("the front of card type \(name) uses no field")
        }
        return TemplateSpec(name: name, qfmt: template.qfmt, afmt: template.afmt)
    }

    public func updateCardTemplate(_ template: TemplateSpec, at ord: Int, in notetypeID: NotetypeID) async throws -> Notetype {
        let index = try notetypeIndex(notetypeID)
        guard notetypeList[index].templates.indices.contains(ord) else {
            throw MataCoreError.invalidInput("card type position \(ord)")
        }
        notetypeList[index].templates[ord] = try checkTemplate(template, at: index, replacing: ord)
        return notetypeList[index]
    }

    public func addCardTemplate(_ template: TemplateSpec, to notetypeID: NotetypeID) async throws -> Notetype {
        let index = try notetypeIndex(notetypeID)
        notetypeList[index].templates.append(try checkTemplate(template, at: index, replacing: nil))
        return notetypeList[index]
    }

    public func removeCardTemplate(at ord: Int, from notetypeID: NotetypeID) async throws -> Notetype {
        let index = try notetypeIndex(notetypeID)
        guard notetypeList[index].templates.indices.contains(ord) else {
            throw MataCoreError.invalidInput("card type position \(ord)")
        }
        guard notetypeList[index].templates.count > 1 else {
            throw MataCoreError.invalidInput("a notetype needs at least one card type")
        }
        notetypeList[index].templates.remove(at: ord)
        return notetypeList[index]
    }

    private func checkNotetypeName(_ name: String, except id: NotetypeID?) throws -> String {
        let name = name.trimmingCharacters(in: .whitespaces)
        guard !name.isEmpty else { throw MataCoreError.invalidInput("notetype name cannot be empty") }
        guard !notetypeList.contains(where: { $0.name == name && $0.id != id }) else {
            throw MataCoreError.invalidInput("notetype name \(name) already used")
        }
        return name
    }

    public func renameNotetype(_ notetypeID: NotetypeID, to name: String) async throws -> Notetype {
        let index = try notetypeIndex(notetypeID)
        notetypeList[index].name = try checkNotetypeName(name, except: notetypeID)
        return notetypeList[index]
    }

    public func cloneNotetype(_ notetypeID: NotetypeID, named name: String) async throws -> Notetype {
        let index = try notetypeIndex(notetypeID)
        var copy = notetypeList[index]
        copy.name = try checkNotetypeName(name, except: nil)
        copy.id = (notetypeList.map(\.id).max() ?? 0) + 1
        copy.fieldIDs = copy.fields.map { _ in layer.allocate() }
        notetypeList.append(copy)
        return copy
    }

    public func deleteNotetype(_ notetypeID: NotetypeID) async throws -> DeleteNotesResult {
        let index = try notetypeIndex(notetypeID)
        guard notetypeList.count > 1 else { throw MataCoreError.invalidInput("the last notetype cannot be deleted") }
        let doomed = notes.values.filter { $0.notetypeID == notetypeID }.map(\.id)
        let result = try await deleteNotes(doomed)
        notetypeList.remove(at: index)
        return result
    }

    private static func isCloze(_ notetype: Notetype) -> Bool {
        notetype.templates.first?.qfmt.contains("{{cloze:") ?? false
    }

    /// Upstream `default_map`: same name first, then the unclaimed old entries in order.
    private static func defaultMap(_ old: [String], _ new: [String]) -> [Int?] {
        var claimed = Set<Int>()
        var out: [Int?] = new.map { name in
            guard let at = old.firstIndex(of: name), claimed.insert(at).inserted else { return nil }
            return at
        }
        var unclaimed = old.indices.filter { !claimed.contains($0) }.makeIterator()
        for i in out.indices where out[i] == nil {
            out[i] = unclaimed.next()
        }
        return out
    }

    public func defaultNotetypeChange(from oldID: NotetypeID, to newID: NotetypeID) async throws -> NotetypeChangeMap {
        let old = notetypeList[try notetypeIndex(oldID)]
        let new = notetypeList[try notetypeIndex(newID)]
        let standard = !Self.isCloze(old) && !Self.isCloze(new)
        return NotetypeChangeMap(
            fields: Self.defaultMap(old.fields, new.fields),
            templates: standard ? Self.defaultMap(old.templates.map(\.name), new.templates.map(\.name)) : nil
        )
    }

    /// Moves the notes and their fields; the fake keeps no card ordinals to remap.
    public func changeNotetype(
        of noteIDs: [NoteID], from oldID: NotetypeID, to newID: NotetypeID, map: NotetypeChangeMap
    ) async throws -> ChangeNotetypeResult {
        let old = notetypeList[try notetypeIndex(oldID)]
        let new = notetypeList[try notetypeIndex(newID)]
        guard map.fields.count == new.fields.count,
              map.fields.allSatisfy({ $0.map(old.fields.indices.contains) ?? true }) else {
            throw MataCoreError.invalidInput("field map does not fit \(new.name)")
        }
        guard (map.templates == nil) == (Self.isCloze(old) || Self.isCloze(new)) else {
            throw MataCoreError.invalidInput("card type map does not fit \(new.name)")
        }
        let ids = Set(noteIDs)
        for id in ids {
            guard let note = notes[id] else { throw MataCoreError.notFound("note \(id)") }
            guard note.notetypeID == oldID else {
                throw MataCoreError.invalidInput("note \(id) is not of notetype \(old.name)")
            }
        }
        for id in ids {
            guard var note = notes[id] else { continue }
            layer.record(note)
            note.fields = map.fields.map { $0.map { note.fields[$0] } ?? "" }
            note.notetypeID = newID
            notes[id] = note
        }
        return ChangeNotetypeResult(changedNotes: ids.count, removedCards: 0, addedCards: 0)
    }

    // MARK: Links

    private func preview(_ noteID: NoteID) -> String {
        AnkiFieldText.plainText(notes[noteID]?.fields.first ?? "")
    }

    public func noteLinks(_ noteID: NoteID) async throws -> [NoteLink] {
        layer.links
            .filter { ($0.src == noteID || $0.dst == noteID) && notes[$0.src] != nil && notes[$0.dst] != nil }
            .map { link in
                let outgoing = link.src == noteID
                let other = outgoing ? link.dst : link.src
                return NoteLink(id: link.id, kind: link.kind, otherNoteID: other, outgoing: outgoing, otherPreview: preview(other))
            }
    }

    public func linkNote(_ noteID: NoteID, to otherNoteID: NoteID, kind: NoteLinkKind) async throws -> NoteLink {
        guard noteID != otherNoteID else { throw MataCoreError.invalidInput("a note cannot link to itself") }
        guard notes[noteID] != nil, notes[otherNoteID] != nil else { throw MataCoreError.notFound("note") }
        let existing = layer.links.first { link in
            link.kind == kind && ((link.src == noteID && link.dst == otherNoteID)
                || (kind.isSymmetric && link.src == otherNoteID && link.dst == noteID))
        }
        let id: String
        if let existing {
            id = existing.id
        } else {
            id = "link-\(layer.allocate())"
            layer.links.append((id, noteID, otherNoteID, kind))
        }
        let outgoing = existing.map { $0.src == noteID } ?? true
        return NoteLink(id: id, kind: kind, otherNoteID: otherNoteID, outgoing: outgoing, otherPreview: preview(otherNoteID))
    }

    public func removeLink(_ link: NoteLink, of noteID: NoteID) async throws {
        layer.links.removeAll { $0.id == link.id }
    }

    // MARK: Retention

    public func historyRetention() async throws -> HistoryRetention { layer.retention }

    public func setHistoryRetention(_ retention: HistoryRetention) async throws {
        if case .days(let days) = retention, days < 1 {
            throw MataCoreError.invalidInput("history must be kept for at least one day")
        }
        layer.retention = retention
    }

    public func applyHistoryRetention() async throws -> Int {
        guard case .days(let days) = layer.retention else { return 0 }
        let cutoff = layer.now.addingTimeInterval(-Double(days) * 86_400)
        let before = layer.revisions.count
        layer.revisions.removeAll { $0.modified < cutoff }
        return before - layer.revisions.count
    }
}
