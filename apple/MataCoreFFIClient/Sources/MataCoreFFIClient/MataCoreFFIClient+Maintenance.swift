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
}
