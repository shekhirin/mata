import Foundation
import Observation

/// The tag manager: every tag with its note count, renamed, merged, or deleted in place.
@MainActor
@Observable
public final class TagManagerModel {
    public private(set) var tags: [TagUsage] = []
    public private(set) var lastError: String?
    /// What the last edit did, for the status line ("Renamed on 3 notes").
    public private(set) var lastResult: String?
    public var filter = ""
    private let client: any MaintenanceClient

    public init(client: any MaintenanceClient) {
        self.client = client
    }

    /// Tags whose name contains the filter, with their parents kept so the tree reads.
    public var shown: [TagUsage] {
        let needle = filter.trimmingCharacters(in: .whitespaces).lowercased()
        guard !needle.isEmpty else { return tags }
        return tags.filter { $0.name.lowercased().contains(needle) }
    }

    /// Whether renaming onto `newName` merges into a tag that already exists.
    public func merges(_ tag: TagUsage, into newName: String) -> Bool {
        let target = newName.trimmingCharacters(in: .whitespaces).lowercased()
        return target != tag.name.lowercased() && tags.contains { $0.name.lowercased() == target }
    }

    public func load() async {
        do {
            tags = try await client.tagUsage()
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    @discardableResult
    public func rename(_ tag: TagUsage, to newName: String) async -> Bool {
        await edit { try await Self.notes(client.renameTag(tag.name, to: newName), "Renamed on") }
    }

    @discardableResult
    public func delete(_ tags: [TagUsage]) async -> Bool {
        await edit { try await Self.notes(client.deleteTags(tags.map(\.name)), "Removed from") }
    }

    @discardableResult
    public func clearUnused() async -> Bool {
        await edit {
            let count = try await client.clearUnusedTags()
            return count == 1 ? "Cleared 1 unused tag" : "Cleared \(count) unused tags"
        }
    }

    private static func notes(_ count: Int, _ verb: String) -> String {
        count == 1 ? "\(verb) 1 note" : "\(verb) \(count) notes"
    }

    private func edit(_ body: () async throws -> String) async -> Bool {
        do {
            lastResult = try await body()
            lastError = nil
            await load()
            return true
        } catch {
            lastError = LayerText.describe(error)
            return false
        }
    }
}

/// Tools ▸ Empty Cards: cards whose template the note no longer fills, removed in one go.
@MainActor
@Observable
public final class EmptyCardsModel {
    public private(set) var notes: [EmptyCardsNote] = []
    public private(set) var loaded = false
    public private(set) var lastError: String?
    public private(set) var lastResult: String?
    /// Upstream's "Keep notes with no valid cards", on by default: such a note keeps its
    /// first card instead of being deleted.
    public var keepNotes = true
    private let client: any MaintenanceClient

    public init(client: any MaintenanceClient) {
        self.client = client
    }

    /// How many cards removing deletes with the current `keepNotes`.
    public var cardsToRemove: Int {
        notes.reduce(0) { $0 + $1.cardIDs.count - (keepNotes && $1.willDeleteNote ? 1 : 0) }
    }

    /// Notes removing deletes with them (none when keeping notes).
    public var notesToRemove: Int {
        keepNotes ? 0 : notes.filter(\.willDeleteNote).count
    }

    public func load() async {
        do {
            notes = try await client.emptyCards()
            loaded = true
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    @discardableResult
    public func remove() async -> Bool {
        do {
            let removal = try await client.removeEmptyCards(keepNotes: keepNotes)
            let cards = removal.removedCards == 1 ? "1 card" : "\(removal.removedCards) cards"
            lastResult = switch removal.removedNotes {
            case 0: "Removed \(cards)"
            case 1: "Removed \(cards) and 1 note"
            default: "Removed \(cards) and \(removal.removedNotes) notes"
            }
            lastError = nil
            await load()
            return true
        } catch {
            lastError = LayerText.describe(error)
            return false
        }
    }
}

/// A note in a duplicate group, with the compared fields as the list shows them.
public struct DuplicateNote: Hashable, Sendable, Identifiable {
    public var id: NoteID
    public var preview: String
    public var tags: [String]
}

/// Browse ▸ Find Duplicates: notes of one notetype whose chosen field is the same once
/// folded, tagged `duplicate` as upstream does, or resolved by keeping one per group.
@MainActor
@Observable
public final class DuplicatesModel {
    /// Upstream tags every note in every group with this (`browsing-duplicate`).
    public static let duplicateTag = "duplicate"

    public private(set) var notetypes: [Notetype] = []
    public var notetypeID: NotetypeID?
    public var fieldID: Int64?
    public private(set) var groups: [[DuplicateNote]] = []
    public private(set) var searched = false
    public private(set) var lastError: String?
    public private(set) var lastResult: String?
    private let client: any MaintenanceClient

    public init(client: any MaintenanceClient) {
        self.client = client
    }

    public var notetype: Notetype? { notetypes.first { $0.id == notetypeID } }

    /// Fields the search can compare: those with a stable id (older clients left some
    /// without one).
    public var fields: [(id: Int64, name: String)] {
        guard let notetype else { return [] }
        return zip(notetype.fieldIDs, notetype.fields).compactMap { id, name in id.map { ($0, name) } }
    }

    public var duplicateCount: Int { groups.reduce(0) { $0 + $1.count } }

    public func load() async {
        do {
            notetypes = try await client.notetypes()
            if notetype == nil { notetypeID = notetypes.first?.id }
            selectFirstField()
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    public func selectNotetype(_ id: NotetypeID?) {
        notetypeID = id
        fieldID = nil
        selectFirstField()
        groups = []
        searched = false
    }

    private func selectFirstField() {
        if !fields.contains(where: { $0.id == fieldID }) { fieldID = fields.first?.id }
    }

    public func search() async {
        guard let notetypeID, let fieldID, let ord = notetype?.fieldIDs.firstIndex(of: fieldID) else { return }
        do {
            var found: [[DuplicateNote]] = []
            for group in try await client.findDuplicates(notetypeID: notetypeID, fieldIDs: [fieldID]) {
                var notes: [DuplicateNote] = []
                for id in group {
                    let note = try await client.note(id: id)
                    let field = note.fields.indices.contains(ord) ? note.fields[ord] : ""
                    notes.append(DuplicateNote(id: id, preview: AnkiFieldText.plainText(field), tags: note.tags))
                }
                found.append(notes)
            }
            groups = found
            searched = true
            lastError = nil
        } catch {
            lastError = LayerText.describe(error)
        }
    }

    @discardableResult
    public func tagDuplicates() async -> Bool {
        let ids = groups.flatMap { $0.map(\.id) }
        guard !ids.isEmpty else { return false }
        return await edit("Tagged \(ids.count) notes \(Self.duplicateTag)") {
            try await client.addTags(noteIDs: ids, tags: [Self.duplicateTag])
        }
    }

    /// Deletes the group's other notes (they stay restorable in Recently Deleted).
    @discardableResult
    public func keep(_ note: DuplicateNote) async -> Bool {
        guard let group = groups.first(where: { $0.contains(note) }) else { return false }
        let others = group.map(\.id).filter { $0 != note.id }
        return await edit(others.count == 1 ? "Deleted 1 note" : "Deleted \(others.count) notes") {
            _ = try await client.deleteNotes(others)
        }
    }

    private func edit(_ result: String, _ body: () async throws -> Void) async -> Bool {
        do {
            try await body()
            lastResult = result
            lastError = nil
            await search()
            return true
        } catch {
            lastError = LayerText.describe(error)
            return false
        }
    }
}

