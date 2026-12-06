import Foundation

/// The fake keeps tags on notes only, so it has no unused tags to clear.
extension FakeMataCoreClient: MaintenanceClient {
    private static func isUnder(_ tag: String, _ prefix: String) -> Bool {
        let (tag, prefix) = (tag.lowercased(), prefix.lowercased())
        return tag == prefix || tag.hasPrefix(prefix + "::")
    }

    public func tagUsage() async throws -> [TagUsage] {
        var names: [String: String] = [:]
        for tag in notes.values.flatMap(\.tags) {
            var parts = tag.components(separatedBy: "::")
            while !parts.isEmpty {
                let name = parts.joined(separator: "::")
                if names[name.lowercased()] == nil { names[name.lowercased()] = name }
                parts.removeLast()
            }
        }
        return names.values
            .sorted { $0.lowercased() < $1.lowercased() }
            .map { name in
                TagUsage(name: name, noteCount: notes.values.filter { $0.tags.contains { Self.isUnder($0, name) } }.count)
            }
    }

    public func renameTag(_ name: String, to newName: String) async throws -> Int {
        let newName = newName.trimmingCharacters(in: .whitespaces)
        guard !newName.isEmpty, !newName.contains(" ") else {
            throw MataCoreError.invalidInput("replacement name can not contain a space")
        }
        var changed = 0
        for (id, var note) in notes where note.tags.contains(where: { Self.isUnder($0, name) }) {
            note.tags = note.tags.map { Self.isUnder($0, name) ? newName + $0.dropFirst(name.count) : $0 }
            notes[id] = note
            changed += 1
        }
        return changed
    }

    public func deleteTags(_ names: [String]) async throws -> Int {
        var changed = 0
        for (id, var note) in notes where note.tags.contains(where: { tag in names.contains { Self.isUnder(tag, $0) } }) {
            note.tags.removeAll { tag in names.contains { Self.isUnder(tag, $0) } }
            notes[id] = note
            changed += 1
        }
        return changed
    }

    public func clearUnusedTags() async throws -> Int { 0 }
}
