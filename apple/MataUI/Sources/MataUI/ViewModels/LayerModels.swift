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
