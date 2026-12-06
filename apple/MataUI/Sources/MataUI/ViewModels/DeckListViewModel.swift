import Foundation
import Observation

public enum SyncState: Sendable, Hashable {
    case idle
    case running(SyncProgress)
    case done(SyncOutcome)
    case failed(String)
}

/// A deck in the indented tree shown by the deck list.
public struct DeckRow: Sendable, Hashable, Identifiable {
    public var deck: DeckSummary
    public var depth: Int
    public var title: String
    public var id: DeckID { deck.id }
}

@MainActor
@Observable
public final class DeckListViewModel {
    public private(set) var decks: [DeckSummary] = []
    public private(set) var rows: [DeckRow] = []
    /// Today's counts per scope, loaded by `loadOverview` for the pages on screen.
    public private(set) var overviews: [StudyScope: StudyOverview] = [:]
    /// Next study day's counts, loaded only for scopes with nothing left today.
    public private(set) var tomorrow: [StudyScope: StudyCounts] = [:]
    public private(set) var syncState: SyncState = .idle
    public var lastError: String?

    private let client: any MataCoreClient

    public init(client: any MataCoreClient) {
        self.client = client
    }

    public func load() async {
        do {
            decks = try await client.decks()
            rows = Self.tree(decks)
            // Counts change with any deck edit; scopes reload as their pages ask again.
            for scope in Array(overviews.keys) where !scopeExists(scope) {
                overviews[scope] = nil
                tomorrow[scope] = nil
            }
        } catch {
            lastError = String(describing: error)
        }
    }

    public func deck(_ id: DeckID) -> DeckSummary? {
        decks.first { $0.id == id }
    }

    private func scopeExists(_ scope: StudyScope) -> Bool {
        switch scope {
        case .collection: true
        case .deck(let id): deck(id) != nil
        }
    }

    public func loadOverview(_ scope: StudyScope) async {
        do {
            let overview = try await client.studyOverview(scope)
            overviews[scope] = overview
            tomorrow[scope] = overview.counts.total == 0 ? try await client.nextDayCounts(scope) : nil
        } catch {
            lastError = String(describing: error)
        }
    }

    public func setPaused(_ deck: DeckSummary, _ paused: Bool) async {
        await edit { try await client.setDeckPaused(deck.id, paused) }
    }

    public func setNewLimit(_ deck: DeckSummary, _ limit: Int) async {
        await edit { try await client.setDeckNewLimit(deck.id, limit) }
    }

    public func createDeck(named name: String) async {
        await edit { _ = try await client.createDeck(named: name) }
    }

    public func renameDeck(_ deck: DeckSummary, to name: String) async {
        await edit { try await client.renameDeck(deck.id, to: name) }
    }

    /// `nil` moves the deck to the top level.
    public func moveDeck(_ deck: DeckSummary, under parent: DeckSummary?) async {
        await edit { _ = try await client.moveDecks([deck.id], under: parent?.id) }
    }

    public func deleteDeck(_ deck: DeckSummary) async {
        await edit { _ = try await client.deleteDecks([deck.id]) }
    }

    private func edit(_ body: () async throws -> Void) async {
        do {
            try await body()
            await load()
        } catch {
            lastError = String(describing: error)
        }
    }

    public func sync() async {
        guard !isSyncing else { return }
        syncState = .running(.connecting)
        do {
            for try await progress in client.sync() {
                if case .finished(let outcome) = progress {
                    syncState = .done(outcome)
                } else {
                    syncState = .running(progress)
                }
            }
            await load()
        } catch {
            syncState = .failed(String(describing: error))
        }
    }

    public var isSyncing: Bool {
        if case .running = syncState { return true }
        return false
    }

    /// Anki deck names encode hierarchy with `::`; sorting by components keeps
    /// children directly under their parent.
    static func tree(_ decks: [DeckSummary]) -> [DeckRow] {
        decks
            .sorted { $0.pathComponents.lexicographicallyPrecedes($1.pathComponents) }
            .map { DeckRow(deck: $0, depth: $0.pathComponents.count - 1, title: $0.pathComponents.last ?? $0.name) }
    }
}

@MainActor
@Observable
public final class BrowserViewModel {
    /// Smart search (folded FTS5 for plain text, Anki syntax when operators are present).
    public var query = ""
    public var displayMode: BrowserDisplayMode = .cards
    public var sortField: BrowserSortField = .sortField
    public var sortOrder: BrowserSortOrder = .ascending

    public private(set) var rows: [BrowserRow] = []
    public private(set) var noteRows: [NoteBrowserRow] = []
    public private(set) var totalCount = 0
    public private(set) var isSearching = false
    public var lastError: String?

    public private(set) var decks: [DeckSummary] = []
    public private(set) var tags: [String] = []
    public private(set) var notetypes: [Notetype] = []
    public private(set) var savedSearches: [SavedSearch] = []

    public let client: any MataCoreClient
    private var debounceTask: Task<Void, Never>?

    public init(client: any MataCoreClient) {
        self.client = client
        self.savedSearches = SavedSearchesStore.load()
    }

    public var suggestions: [String] {
        BrowserQueryBuilder.suggestions(for: query, decks: decks, tags: tags, notetypes: notetypes)
    }

    public var allFieldNames: [String] {
        Array(Set(notetypes.flatMap(\.fields))).sorted()
    }

    public func loadMetadata() async {
        async let d = try? client.decks()
        async let t = try? client.tags()
        async let n = try? client.notetypes()
        decks = await d ?? []
        tags = await t ?? []
        notetypes = await n ?? []
        savedSearches = SavedSearchesStore.load()
    }

    public func scheduleSearch(debounceMs: UInt64 = 180) {
        debounceTask?.cancel()
        debounceTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: debounceMs * 1_000_000)
            guard !Task.isCancelled, let self else { return }
            await self.search()
        }
    }

    public func search() async {
        debounceTask?.cancel()
        isSearching = true
        defer { isSearching = false }
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        let effectiveSort: BrowserSortField =
            (sortField == .sortField && !trimmed.isEmpty && !trimmed.contains(":")) ? .relevance : sortField
        do {
            switch displayMode {
            case .cards:
                let page = try await client.browseCards(
                    query: query,
                    mode: .smart,
                    sort: effectiveSort,
                    order: sortOrder,
                    offset: 0,
                    limit: nil
                )
                rows = page.rows
                noteRows = []
                totalCount = page.totalCount
            case .notes:
                let page = try await client.browseNotes(
                    query: query,
                    mode: .smart,
                    sort: effectiveSort,
                    order: sortOrder,
                    offset: 0,
                    limit: nil
                )
                noteRows = page.rows
                rows = []
                totalCount = page.totalCount
            }
            lastError = nil
        } catch {
            rows = []
            noteRows = []
            totalCount = 0
            lastError = String(describing: error)
        }
    }

    public func applyFilter(term: String, negate: Bool = false, append: Bool = false) async {
        query = BrowserQueryBuilder.apply(term: term, to: query, negate: negate, append: append)
        await search()
    }

    public func saveCurrentSearch(named name: String) {
        let trimmedName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedQuery = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedName.isEmpty, !trimmedQuery.isEmpty else { return }
        savedSearches.append(SavedSearch(name: trimmedName, query: trimmedQuery))
        SavedSearchesStore.save(savedSearches)
    }

    public func deleteSavedSearch(_ id: UUID) {
        savedSearches.removeAll { $0.id == id }
        SavedSearchesStore.save(savedSearches)
    }

    /// Changes the cards' state, then re-runs the search, as a state can move a card out
    /// of it (is:suspended, flag:1).
    public func apply(_ action: CardStateAction, to cardIDs: [CardID]) async {
        do {
            _ = try await client.apply(action, to: cardIDs)
        } catch {
            lastError = String(describing: error)
            return
        }
        await search()
    }

    public func changeDeck(cardIDs: [CardID], to deckID: DeckID) async {
        do {
            _ = try await client.changeDeck(cardIDs: cardIDs, to: deckID)
        } catch {
            lastError = String(describing: error)
            return
        }
        await search()
    }

    public func forgetCards(_ cardIDs: [CardID]) async {
        do {
            _ = try await client.forgetCards(cardIDs, restoreOriginalPosition: false)
        } catch {
            lastError = String(describing: error)
            return
        }
        await search()
    }

    public func deleteNotes(_ noteIDs: [NoteID]) async {
        do {
            _ = try await client.deleteNotes(noteIDs)
        } catch {
            lastError = String(describing: error)
            return
        }
        await search()
    }
}
