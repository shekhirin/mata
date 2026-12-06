import Foundation

/// A tag as the tag manager lists it: every tag in use or registered, and the parents
/// they imply.
public struct TagUsage: Hashable, Sendable, Identifiable {
    public var name: String
    /// Notes with the tag or a tag nested under it (what `tag:NAME` finds).
    public var noteCount: Int

    public var id: String { name }
    /// How deeply the tag nests under its `::` parents.
    public var depth: Int { name.components(separatedBy: "::").count - 1 }
    /// The last `::` component, as a tree row shows it.
    public var leaf: String { name.components(separatedBy: "::").last ?? name }

    public init(name: String, noteCount: Int) {
        self.name = name
        self.noteCount = noteCount
    }
}

/// A note's cards its fields no longer fill, as Tools ▸ Empty Cards lists them.
public struct EmptyCardsNote: Hashable, Sendable, Identifiable {
    public var noteID: NoteID
    public var notetypeName: String
    public var sortField: String
    public var cardIDs: [CardID]
    /// "Card 2", or "Cloze 3", parallel to `cardIDs`.
    public var cardNames: [String]
    /// Every card of the note is empty: removing them all removes the note.
    public var willDeleteNote: Bool

    public var id: NoteID { noteID }

    public init(noteID: NoteID, notetypeName: String, sortField: String, cardIDs: [CardID], cardNames: [String], willDeleteNote: Bool) {
        self.noteID = noteID
        self.notetypeName = notetypeName
        self.sortField = sortField
        self.cardIDs = cardIDs
        self.cardNames = cardNames
        self.willDeleteNote = willDeleteNote
    }
}

public struct EmptyCardsRemoval: Hashable, Sendable {
    public var removedCards: Int
    public var removedNotes: Int

    public init(removedCards: Int, removedNotes: Int) {
        self.removedCards = removedCards
        self.removedNotes = removedNotes
    }
}

/// Collection-wide maintenance, as Anki's tag manager and Check tools. Only Mata's own
/// clients implement it; screens that need it take `any MaintenanceClient`.
public protocol MaintenanceClient: MataCoreClient {
    // Tags (`Collection::tag_usage`, `rename_tag`, `delete_tags`, `clear_unused_tags`).
    // Each edit covers the tags nested under the named one, as in Anki.
    func tagUsage() async throws -> [TagUsage]
    /// Renaming onto an existing tag merges the two. Returns how many notes changed.
    func renameTag(_ name: String, to newName: String) async throws -> Int
    /// Removes the tags from every note and the tag list; returns how many notes changed.
    func deleteTags(_ names: [String]) async throws -> Int
    /// Drops tags no note uses from the tag list; returns how many.
    func clearUnusedTags() async throws -> Int

    // Empty cards (`Collection::empty_cards`, `remove_empty_cards`).
    func emptyCards() async throws -> [EmptyCardsNote]
    /// With `keepNotes`, a note whose cards are all empty keeps its first one.
    func removeEmptyCards(keepNotes: Bool) async throws -> EmptyCardsRemoval

    /// Groups of notes of the notetype whose fields (by `Notetype.fieldIDs`) are equal
    /// once folded (`Collection::find_duplicates`), each ascending by id.
    func findDuplicates(notetypeID: NotetypeID, fieldIDs: [Int64]) async throws -> [[NoteID]]
}
