import Foundation

/// Whether the browser lists individual cards or groups them by note.
public enum BrowserDisplayMode: String, Sendable, Hashable, CaseIterable, Identifiable {
    case cards = "Cards"
    case notes = "Notes"

    public var id: String { rawValue }
}

/// A named browser search query persisted across sessions.
public struct SavedSearch: Codable, Sendable, Hashable, Identifiable {
    public var id: UUID
    public var name: String
    public var query: String

    public init(id: UUID = UUID(), name: String, query: String) {
        self.id = id
        self.name = name
        self.query = query
    }
}

/// Persists user-saved browser searches in `UserDefaults`.
@MainActor
public enum SavedSearchesStore {
    public static let key = "mata.browser.savedSearches"

    public static func load(from defaults: UserDefaults = .standard) -> [SavedSearch] {
        guard let data = defaults.data(forKey: key),
              let decoded = try? JSONDecoder().decode([SavedSearch].self, from: data)
        else { return [] }
        return decoded
    }

    public static func save(_ searches: [SavedSearch], to defaults: UserDefaults = .standard) {
        if let data = try? JSONEncoder().encode(searches) {
            defaults.set(data, forKey: key)
        }
    }
}

/// Helpers for composing Anki search clauses from sidebar/chip taps and suggesting
/// operator/deck/tag completions while typing.
public enum BrowserQueryBuilder {
    public static let stateFilters: [(label: String, icon: String, term: String)] = [
        ("Due", "clock", "is:due"),
        ("New", "sparkles", "is:new"),
        ("Learning", "flame", "is:learn"),
        ("Review", "checkmark.circle", "is:review"),
        ("Suspended", "pause.circle", "is:suspended"),
        ("Buried", "eye.slash", "is:buried"),
    ]

    public static func quoted(_ value: String) -> String {
        if value.contains(where: { $0.isWhitespace || $0 == "\"" }) {
            let escaped = value.replacingOccurrences(of: "\"", with: "\\\"")
            return "\"\(escaped)\""
        }
        return value
    }

    public static func deckTerm(_ deckName: String) -> String {
        "deck:\(quoted(deckName))"
    }

    public static func notetypeTerm(_ notetypeName: String) -> String {
        "note:\(quoted(notetypeName))"
    }

    public static func tagTerm(_ tag: String) -> String {
        "tag:\(quoted(tag))"
    }

    public static func flagTerm(_ flag: CardFlag) -> String {
        "flag:\(flag.rawValue)"
    }

    /// Applies `term` to `current`: replaces by default, appends with `append: true`,
    /// and prefixes `-` when `negate: true`.
    public static func apply(
        term: String,
        to current: String,
        negate: Bool = false,
        append: Bool = false
    ) -> String {
        let clause = negate ? "-\(term)" : term
        let trimmed = current.trimmingCharacters(in: .whitespacesAndNewlines)
        guard append, !trimmed.isEmpty else { return clause }
        if trimmed.split(whereSeparator: \.isWhitespace).contains(where: { String($0) == clause }) {
            return trimmed
        }
        return "\(trimmed) \(clause)"
    }

    /// Returns query completion suggestions for the trailing token of `query`.
    public static func suggestions(
        for query: String,
        decks: [DeckSummary],
        tags: [String],
        notetypes: [Notetype],
        limit: Int = 8
    ) -> [String] {
        let trimmed = query.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty, !query.hasSuffix(" ") else { return [] }
        let parts = trimmed.split(whereSeparator: \.isWhitespace).map(String.init)
        guard let last = parts.last else { return [] }
        let prefix = parts.dropLast().joined(separator: " ")
        let join: (String) -> String = { token in
            prefix.isEmpty ? token : "\(prefix) \(token)"
        }
        let negated = last.hasPrefix("-")
        let raw = negated ? String(last.dropFirst()) : last
        let sign = negated ? "-" : ""

        let lower = raw.lowercased()
        var matches: [String] = []

        if lower.hasPrefix("deck:") {
            let needle = String(lower.dropFirst(5)).trimmingCharacters(in: CharacterSet(charactersIn: "\""))
            matches = decks
                .filter { needle.isEmpty || $0.name.lowercased().contains(needle) }
                .prefix(limit)
                .map { join("\(sign)\(deckTerm($0.name))") }
        } else if lower.hasPrefix("tag:") {
            let needle = String(lower.dropFirst(4)).trimmingCharacters(in: CharacterSet(charactersIn: "\""))
            matches = tags
                .filter { needle.isEmpty || $0.lowercased().contains(needle) }
                .prefix(limit)
                .map { join("\(sign)\(tagTerm($0))") }
        } else if lower.hasPrefix("note:") {
            let needle = String(lower.dropFirst(5)).trimmingCharacters(in: CharacterSet(charactersIn: "\""))
            matches = notetypes
                .filter { needle.isEmpty || $0.name.lowercased().contains(needle) }
                .prefix(limit)
                .map { join("\(sign)\(notetypeTerm($0.name))") }
        } else if lower.hasPrefix("is:") {
            let needle = String(lower.dropFirst(3))
            let states = ["due", "new", "learn", "review", "suspended", "buried", "buried-manually", "buried-sibling"]
            matches = states
                .filter { needle.isEmpty || $0.hasPrefix(needle) }
                .prefix(limit)
                .map { join("\(sign)is:\($0)") }
        } else if lower.hasPrefix("prop:") {
            let properties = ["prop:ivl>=", "prop:due=", "prop:reps>", "prop:lapses>", "prop:ease<", "prop:pos<=", "prop:rated>-7", "prop:resched>-7"]
            matches = properties
                .filter { $0.hasPrefix(lower) }
                .prefix(limit)
                .map { join("\(sign)\($0)") }
        } else if lower.hasPrefix("flag:") {
            matches = CardFlag.flags
                .prefix(limit)
                .map { join("\(sign)flag:\($0.rawValue)") }
        } else if !lower.contains(":") {
            let operators = ["deck:", "tag:", "note:", "is:due", "is:new", "is:suspended", "flag:1", "prop:", "added:7", "rated:7"]
            matches = operators
                .filter { $0.hasPrefix(lower) }
                .prefix(limit)
                .map { join("\(sign)\($0)") }
        }

        return matches.filter { $0 != trimmed }
    }
}
