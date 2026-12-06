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
