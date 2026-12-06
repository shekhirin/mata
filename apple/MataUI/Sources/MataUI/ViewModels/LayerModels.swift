import Foundation
import Observation

/// How one field of a note differs between two versions, word by word, so a long field
/// with one changed word does not read as entirely replaced.
public struct FieldDiff: Sendable, Hashable, Identifiable {
    public enum Run: Sendable, Hashable {
        case same(String)
        case removed(String)
        case added(String)
    }

    public var id: Int { ord }
    public var ord: Int
    public var name: String
    /// From the older version to the current one.
    public var runs: [Run]

    public var changed: Bool { runs.contains { if case .same = $0 { false } else { true } } }

    /// Compares plain text: markup changes alone are not what a reader is looking for.
    public static func compare(ord: Int, name: String, old: String, new: String) -> FieldDiff {
        let before = words(AnkiFieldText.plainText(old))
        let after = words(AnkiFieldText.plainText(new))
        let difference = after.difference(from: before)
        var removed = Set<Int>()
        var inserted = Set<Int>()
        for change in difference {
            switch change {
            case .remove(let offset, _, _): removed.insert(offset)
            case .insert(let offset, _, _): inserted.insert(offset)
            }
        }
        // Walk both sequences: removals sit at their old offsets, insertions at their new
        // ones, and everything else is shared in order.
        var runs: [Run] = []
        var i = 0
        var j = 0
        while i < before.count || j < after.count {
            if i < before.count, removed.contains(i) {
                runs.append(.removed(before[i]))
                i += 1
            } else if j < after.count, inserted.contains(j) {
                runs.append(.added(after[j]))
                j += 1
            } else if i < before.count, j < after.count {
                runs.append(.same(after[j]))
                i += 1
                j += 1
            } else {
                break
            }
        }
        return FieldDiff(ord: ord, name: name, runs: merge(runs))
    }

    /// Splits keeping the whitespace with each word, so joined runs read as the text did.
    static func words(_ text: String) -> [String] {
        var result: [String] = []
        var current = ""
        for ch in text {
            if ch.isWhitespace, !current.isEmpty, !(current.last?.isWhitespace ?? false) {
                current.append(ch)
                continue
            }
            if !ch.isWhitespace, let last = current.last, last.isWhitespace {
                result.append(current)
                current = ""
            }
            current.append(ch)
        }
        if !current.isEmpty { result.append(current) }
        return result
    }

    private static func merge(_ runs: [Run]) -> [Run] {
        var merged: [Run] = []
        for run in runs {
            switch (merged.last, run) {
            case (.same(let a)?, .same(let b)): merged[merged.count - 1] = .same(a + b)
            case (.removed(let a)?, .removed(let b)): merged[merged.count - 1] = .removed(a + b)
            case (.added(let a)?, .added(let b)): merged[merged.count - 1] = .added(a + b)
            default: merged.append(run)
            }
        }
        return merged
    }
}

/// A note's earlier versions, newest first, each comparable with the note as it is now.
@MainActor
@Observable
public final class NoteHistoryModel {
    public let noteID: NoteID
    public private(set) var current: Note?
    public private(set) var fieldNames: [String] = []
    /// Newest first: the version just replaced is the one most often wanted back.
    public private(set) var revisions: [NoteRevision] = []
    public private(set) var isLoading = false
    public private(set) var lastError: String?
    private let client: any MataLayerClient

    public init(noteID: NoteID, client: any MataLayerClient) {
        self.noteID = noteID
        self.client = client
    }

    public func load() async {
        isLoading = true
        defer { isLoading = false }
        do {
            let note = try await client.note(id: noteID)
            current = note
            fieldNames = try await client.notetypes().first { $0.id == note.notetypeID }?.fields ?? []
            revisions = try await client.noteHistory(noteID).reversed()
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    /// Field by field, from `revision` to the current note; a revision of another
    /// notetype or field count pairs fields by position and names the extras by number.
    public func diff(_ revision: NoteRevision) -> [FieldDiff] {
        let now = current?.fields ?? []
        let count = max(now.count, revision.fields.count)
        return (0..<count).map { ord in
            let name = ord < fieldNames.count ? fieldNames[ord] : "Field \(ord + 1)"
            let old = ord < revision.fields.count ? revision.fields[ord] : ""
            let new = ord < now.count ? now[ord] : ""
            return FieldDiff.compare(ord: ord, name: name, old: old, new: new)
        }
    }

    /// Whether restoring would change anything.
    public func differs(_ revision: NoteRevision) -> Bool {
        revision.fields != current?.fields || revision.tags != current?.tags
    }

    /// Restores as a new edit, so the version it replaces joins the history.
    public func restore(_ revision: NoteRevision) async -> Bool {
        do {
            try await client.restoreRevision(revision.id)
            await load()
            return true
        } catch {
            lastError = LayerText.describe(error)
            return false
        }
    }
}

/// Notes deleted on this device or synced deletions, with their last content.
@MainActor
@Observable
public final class DeletedNotesModel {
    public private(set) var notes: [NoteRevision] = []
    public private(set) var decks: [DeckSummary] = []
    public private(set) var notetypes: [NotetypeID: Notetype] = [:]
    public private(set) var lastError: String?
    public private(set) var restoredCount = 0
    private let client: any MataLayerClient

    public init(client: any MataLayerClient) {
        self.client = client
    }

    public func load() async {
        do {
            notes = try await client.deletedNotes()
            decks = try await client.decks()
            notetypes = Dictionary(uniqueKeysWithValues: try await client.notetypes().map { ($0.id, $0) })
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    public func preview(_ note: NoteRevision) -> String {
        AnkiFieldText.plainText(note.fields.first ?? "")
    }

    public func notetypeName(_ note: NoteRevision) -> String {
        notetypes[note.notetypeID]?.name ?? "Deleted note type"
    }

    /// Undeleting needs the notetype; a note whose notetype went too cannot come back.
    public func canUndelete(_ note: NoteRevision) -> Bool { notetypes[note.notetypeID] != nil }

    public func undelete(_ note: NoteRevision, into deckID: DeckID) async -> NoteID? {
        do {
            let id = try await client.undeleteNote(note.id, into: deckID)
            restoredCount += 1
            await load()
            return id
        } catch {
            lastError = LayerText.describe(error)
            return nil
        }
    }
}

/// What syncs merged with a collision, and how many are waiting to be looked at.
@MainActor
@Observable
public final class SyncConflictsModel {
    public private(set) var conflicts: [SyncConflict] = []
    /// What each conflict's note is, as the list shows it.
    public private(set) var previews: [NoteID: String] = [:]
    public private(set) var fieldNames: [NoteID: [String]] = [:]
    public private(set) var lastError: String?

    public init() {}

    public var count: Int { conflicts.count }

    public func refresh(_ client: any MataLayerClient) async {
        do {
            conflicts = try await client.syncConflicts()
            let notetypes = Dictionary(uniqueKeysWithValues: try await client.notetypes().map { ($0.id, $0) })
            var previews: [NoteID: String] = [:]
            var names: [NoteID: [String]] = [:]
            for noteID in Set(conflicts.compactMap(\.noteID)) {
                guard let note = try? await client.note(id: noteID) else { continue }
                previews[noteID] = AnkiFieldText.plainText(note.fields.first ?? "")
                names[noteID] = notetypes[note.notetypeID]?.fields
            }
            self.previews = previews
            self.fieldNames = names
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    public func title(_ conflict: SyncConflict) -> String {
        switch conflict.subject {
        case .noteField(let ord):
            let name = conflict.noteID.flatMap { fieldNames[$0] }.flatMap { ord < $0.count ? $0[ord] : nil }
            return name ?? "Field \(ord + 1)"
        case .wholeNote: return "Note"
        case .cardSchedule: return "Schedule"
        case .cardDeck: return "Deck"
        case .cardVisibility: return "Suspended or buried"
        case .cardFlag: return "Flag"
        }
    }

    public func preview(_ conflict: SyncConflict) -> String {
        conflict.noteID.flatMap { previews[$0] } ?? "Deleted note"
    }

    public func takeLost(_ conflict: SyncConflict, client: any MataLayerClient) async {
        do {
            try await client.takeLostValue(conflict.id)
        } catch {
            lastError = LayerText.describe(error)
            return
        }
        await refresh(client)
    }

    public func dismiss(_ conflict: SyncConflict, client: any MataLayerClient) async {
        do {
            try await client.dismissConflict(conflict.id)
        } catch {
            lastError = LayerText.describe(error)
            return
        }
        await refresh(client)
    }
}

/// One notetype's fields as the field editor edits them.
@MainActor
@Observable
public final class NotetypeFieldsModel {
    public let notetypeID: NotetypeID
    public private(set) var fields: [NotetypeField] = []
    public private(set) var lastError: String?
    public private(set) var isWorking = false
    /// Bumped by each schema edit, so the app can reload what shows notetypes.
    public private(set) var edits = 0
    private let client: any MataLayerClient

    public init(notetypeID: NotetypeID, client: any MataLayerClient) {
        self.notetypeID = notetypeID
        self.client = client
    }

    public func load() async {
        await run(counts: false) { [client, notetypeID] in try await client.notetypeFields(notetypeID) }
    }

    public func add(_ name: String) async {
        let ord = fields.count
        await run { [client, notetypeID] in try await client.addField(named: name, at: ord, to: notetypeID) }
    }

    public func rename(_ field: NotetypeField, to name: String) async {
        guard name != field.name else { return }
        await run { [client, notetypeID] in try await client.renameField(field.id, to: name, in: notetypeID) }
    }

    /// `List.onMove` semantics: `destination` counts positions before the move.
    public func move(from source: IndexSet, to destination: Int) async {
        guard source.count == 1, let from = source.first else { return }
        let ord = destination > from ? destination - 1 : destination
        guard ord != from, fields.indices.contains(from) else { return }
        await move(fields[from], to: ord)
    }

    public func move(_ field: NotetypeField, to ord: Int) async {
        await run { [client, notetypeID] in try await client.moveField(field.id, to: ord, in: notetypeID) }
    }

    public func remove(_ field: NotetypeField) async {
        await run { [client, notetypeID] in try await client.removeField(field.id, from: notetypeID) }
    }

    public func setKind(_ kind: FieldKind, of field: NotetypeField) async {
        guard field.content != .single(kind) else { return }
        await run(counts: false) { [client, notetypeID] in try await client.setFieldKind(kind, of: field.id, in: notetypeID) }
    }

    private func run(counts: Bool = true, _ body: @escaping @Sendable () async throws -> [NotetypeField]) async {
        isWorking = true
        defer { isWorking = false }
        do {
            fields = try await body()
            lastError = nil
            if counts { edits += 1 }
        } catch {
            lastError = LayerText.describe(error)
        }
    }
}

/// One notetype's card types and styling, and the notetype itself: renamed, cloned, deleted.
/// Editors save as they go; a save that fails keeps the stored version and reports why.
@MainActor
@Observable
public final class NotetypeTemplatesModel {
    public let notetypeID: NotetypeID
    public private(set) var name = ""
    public private(set) var templates: [TemplateSpec] = []
    public private(set) var fields: [String] = []
    /// The stored styling; `saveCSS` replaces it.
    public private(set) var css = ""
    public private(set) var lastError: String?
    public private(set) var isWorking = false
    /// Set once the notetype is deleted, so its screen can close.
    public private(set) var deleted: DeleteNotesResult?
    /// Bumped by each schema edit, so the app can reload what shows notetypes.
    public private(set) var edits = 0
    private let client: any MataLayerClient

    public init(notetypeID: NotetypeID, client: any MataLayerClient) {
        self.notetypeID = notetypeID
        self.client = client
    }

    public func load() async {
        do {
            guard let notetype = try await client.notetypes().first(where: { $0.id == notetypeID }) else {
                throw MataCoreError.notFound("notetype \(notetypeID)")
            }
            show(notetype)
            css = try await client.notetypeCSS(notetypeID)
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    /// Saves a card type unless it is unchanged; true when it is stored.
    @discardableResult
    public func save(_ template: TemplateSpec, at ord: Int) async -> Bool {
        guard templates.indices.contains(ord), templates[ord] != template else { return true }
        return await edit { [client, notetypeID] in try await client.updateCardTemplate(template, at: ord, in: notetypeID) }
    }

    /// Adds a card type asking for one field and answering with another (Basic gets its
    /// reverse card); fronts must differ, so it takes the first field no front asks alone.
    @discardableResult
    public func addTemplate() async -> Bool {
        let fronts = Set(templates.map(\.qfmt))
        let order = fields.count > 1 ? [fields[1], fields[0]] + fields.dropFirst(2) : fields
        guard let field = order.first(where: { !fronts.contains("{{\($0)}}") }) else {
            lastError = "Every field already has a card type asking for it; edit one of them instead."
            return false
        }
        let answer = fields.first { $0 != field }.map { "\n\n<hr id=answer>\n\n{{\($0)}}" } ?? ""
        let names = Set(templates.map(\.name))
        var number = templates.count + 1
        while names.contains("Card \(number)") { number += 1 }
        let template = TemplateSpec(name: "Card \(number)", qfmt: "{{\(field)}}", afmt: "{{FrontSide}}" + answer)
        return await edit { [client, notetypeID] in try await client.addCardTemplate(template, to: notetypeID) }
    }

    @discardableResult
    public func removeTemplate(at ord: Int) async -> Bool {
        await edit { [client, notetypeID] in try await client.removeCardTemplate(at: ord, from: notetypeID) }
    }

    @discardableResult
    public func saveCSS(_ css: String) async -> Bool {
        guard css != self.css else { return true }
        isWorking = true
        defer { isWorking = false }
        do {
            try await client.setNotetypeCSS(css, of: notetypeID)
            self.css = css
            lastError = nil
            edits += 1
            return true
        } catch {
            lastError = LayerText.describe(error)
            return false
        }
    }

    @discardableResult
    public func rename(to name: String) async -> Bool {
        guard name != self.name else { return true }
        return await edit { [client, notetypeID] in try await client.renameNotetype(notetypeID, to: name) }
    }

    /// The copy, which the caller opens or lists; this model stays on the original.
    public func clone(named name: String) async -> Notetype? {
        do {
            let copy = try await client.cloneNotetype(notetypeID, named: name)
            lastError = nil
            edits += 1
            return copy
        } catch {
            lastError = LayerText.describe(error)
            return nil
        }
    }

    @discardableResult
    public func delete() async -> Bool {
        do {
            deleted = try await client.deleteNotetype(notetypeID)
            lastError = nil
            edits += 1
            return true
        } catch {
            lastError = LayerText.describe(error)
            return false
        }
    }

    private func show(_ notetype: Notetype) {
        name = notetype.name
        fields = notetype.fields
        templates = notetype.templates
    }

    private func edit(_ body: @escaping @Sendable () async throws -> Notetype) async -> Bool {
        isWorking = true
        defer { isWorking = false }
        do {
            show(try await body())
            lastError = nil
            edits += 1
            return true
        } catch {
            lastError = LayerText.describe(error)
            return false
        }
    }
}

/// A note's links, and finding the note to link next.
@MainActor
@Observable
public final class NoteLinksModel {
    public let noteID: NoteID
    public private(set) var links: [NoteLink] = []
    public private(set) var candidates: [(id: NoteID, preview: String)] = []
    public private(set) var lastError: String?
    public var query = ""
    private let client: any MataLayerClient

    public init(noteID: NoteID, client: any MataLayerClient) {
        self.noteID = noteID
        self.client = client
    }

    public func load() async {
        do {
            links = try await client.noteLinks(noteID)
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    /// Notes matching `query` (Anki search syntax), one row per note, this note excluded.
    public func search() async {
        do {
            let rows = try await client.browserRows(for: try await client.findCards(query: query))
            var seen: Set<NoteID> = [noteID]
            candidates = rows.compactMap { row in
                guard seen.insert(row.noteID).inserted else { return nil }
                return (row.noteID, row.sortField)
            }
            lastError = nil
        } catch {
            candidates = []
            lastError = LayerText.describe(error)
        }
    }

    public func link(to otherNoteID: NoteID, kind: NoteLinkKind) async {
        do {
            _ = try await client.linkNote(noteID, to: otherNoteID, kind: kind)
            await load()
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    public func remove(_ link: NoteLink) async {
        do {
            try await client.removeLink(link, of: noteID)
            await load()
        } catch {
            lastError = LayerText.describe(error)
        }
    }
}

/// The Mata layer's app-wide state: the history retention setting, applied on launch and
/// after each sync, and the sync conflicts that badge the app until looked at.
@MainActor
@Observable
public final class LayerModel {
    public let conflicts = SyncConflictsModel()
    public private(set) var retention: HistoryRetention = .forever
    public private(set) var lastPruned = 0
    public private(set) var problem: String?

    public init() {}

    /// On launch and after every sync: prunes what retention no longer keeps (a sync can
    /// bring old history from another device) and rereads the conflicts.
    public func refresh(_ client: any MataLayerClient) async {
        do {
            retention = try await client.historyRetention()
            lastPruned = try await client.applyHistoryRetention()
            problem = nil
        } catch {
            problem = LayerText.describe(error)
        }
        await conflicts.refresh(client)
    }

    public func setRetention(_ retention: HistoryRetention, client: any MataLayerClient) async {
        do {
            try await client.setHistoryRetention(retention)
            self.retention = retention
            lastPruned = try await client.applyHistoryRetention()
            problem = nil
        } catch {
            problem = LayerText.describe(error)
        }
    }
}

enum LayerText {
    static func describe(_ error: Error) -> String {
        switch error as? MataCoreError {
        case .sync(let message), .storage(let message), .notFound(let message), .invalidInput(let message):
            message
        default:
            String(describing: error)
        }
    }
}

/// Browse ▸ Change Note Type for a set of notes of one notetype: pick the new notetype,
/// then for each of its fields and card types the old one it takes.
@MainActor
@Observable
public final class ChangeNotetypeModel {
    public let noteIDs: [NoteID]
    public private(set) var old: Notetype?
    public private(set) var notetypes: [Notetype] = []
    public private(set) var target: Notetype?
    public private(set) var map: NotetypeChangeMap?
    public private(set) var result: ChangeNotetypeResult?
    public private(set) var lastError: String?
    public private(set) var isWorking = false
    private let client: any MataLayerClient

    public init(noteIDs: [NoteID], client: any MataLayerClient) {
        self.noteIDs = noteIDs
        self.client = client
    }

    public func load() async {
        do {
            var kinds = Set<NotetypeID>()
            for id in noteIDs {
                kinds.insert(try await client.note(id: id).notetypeID)
            }
            // Anki's dialog too takes notes of one notetype only: the maps name its fields.
            guard kinds.count == 1, let oldID = kinds.first else {
                throw MataCoreError.invalidInput(
                    kinds.isEmpty ? "No notes selected." : "Select notes of one note type."
                )
            }
            notetypes = try await client.notetypes()
            guard let old = notetypes.first(where: { $0.id == oldID }) else {
                throw MataCoreError.notFound("notetype \(oldID)")
            }
            self.old = old
            await choose(old.id)
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    /// Starts from upstream's default map for the new notetype.
    public func choose(_ notetypeID: NotetypeID) async {
        guard let old, let new = notetypes.first(where: { $0.id == notetypeID }) else { return }
        do {
            map = try await client.defaultNotetypeChange(from: old.id, to: new.id)
            target = new
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    public func setField(_ newOrd: Int, from oldOrd: Int?) {
        guard var map, map.fields.indices.contains(newOrd) else { return }
        map.fields[newOrd] = oldOrd
        self.map = map
    }

    /// One old card type's cards can become only one new card type's: choosing it again
    /// takes it from the card type that had it.
    public func setTemplate(_ newOrd: Int, from oldOrd: Int?) {
        guard var map, var templates = map.templates, templates.indices.contains(newOrd) else { return }
        if let oldOrd {
            for i in templates.indices where templates[i] == oldOrd {
                templates[i] = nil
            }
        }
        templates[newOrd] = oldOrd
        map.templates = templates
        self.map = map
    }

    /// Old fields no new field takes: their content is lost.
    public var droppedFields: [String] {
        guard let old, let map else { return [] }
        return old.fields.indices.filter { !map.fields.contains($0) }.map { old.fields[$0] }
    }

    /// Old card types no new card type takes: their cards are deleted.
    public var droppedTemplates: [String] {
        guard let old, let templates = map?.templates else { return [] }
        return old.templates.indices.filter { !templates.contains($0) }.map { old.templates[$0].name }
    }

    @discardableResult
    public func apply() async -> Bool {
        guard let old, let target, let map else { return false }
        isWorking = true
        defer { isWorking = false }
        do {
            result = try await client.changeNotetype(of: noteIDs, from: old.id, to: target.id, map: map)
            lastError = nil
            return true
        } catch {
            lastError = LayerText.describe(error)
            return false
        }
    }
}
