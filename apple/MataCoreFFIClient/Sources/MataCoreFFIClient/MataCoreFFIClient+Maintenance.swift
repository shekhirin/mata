import Foundation
import MataCore
import MataUI

extension MataCoreFFIClient: MaintenanceClient {
    public func tagUsage() async throws -> [TagUsage] {
        try await mapped { try await collection.tagUsage() }
            .map { TagUsage(name: $0.name, noteCount: Int($0.noteCount)) }
    }

    public func renameTag(_ name: String, to newName: String) async throws -> Int {
        Int(try await mapped { try await collection.renameTag(old: name, new: newName) })
    }

    public func deleteTags(_ names: [String]) async throws -> Int {
        Int(try await mapped { try await collection.deleteTags(tags: names) })
    }

    public func clearUnusedTags() async throws -> Int {
        Int(try await mapped { try await collection.clearUnusedTags() })
    }

    public func emptyCards() async throws -> [EmptyCardsNote] {
        try await mapped { try await collection.emptyCards() }.map {
            EmptyCardsNote(
                noteID: $0.noteId, notetypeName: $0.notetypeName, sortField: $0.sortField,
                cardIDs: $0.cardIds, cardNames: $0.cardNames, willDeleteNote: $0.willDeleteNote
            )
        }
    }

    public func removeEmptyCards(keepNotes: Bool) async throws -> EmptyCardsRemoval {
        let removal = try await mapped { try await collection.removeEmptyCards(keepNotes: keepNotes) }
        return EmptyCardsRemoval(removedCards: Int(removal.removedCards), removedNotes: Int(removal.removedNotes))
    }

    public func findDuplicates(notetypeID: NotetypeID, fieldIDs: [Int64]) async throws -> [[NoteID]] {
        try await mapped { try await collection.findDuplicates(notetypeId: notetypeID, fieldIds: fieldIDs) }
    }
}
