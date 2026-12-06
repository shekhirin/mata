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
}
