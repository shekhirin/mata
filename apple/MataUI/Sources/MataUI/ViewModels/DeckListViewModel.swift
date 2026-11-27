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
    public private(set) var rows: [DeckRow] = []
    public private(set) var syncState: SyncState = .idle
    public var lastError: String?

    private let client: any MataCoreClient

    public init(client: any MataCoreClient) {
        self.client = client
    }

    public func load() async {
        do {
            rows = Self.tree(try await client.decks())
        } catch {
            lastError = String(describing: error)
        }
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
    /// Anki search syntax, passed through to `Collection::find_cards`.
    public var query = ""
    public private(set) var rows: [BrowserRow] = []
    public private(set) var isSearching = false
    public var lastError: String?

    private let client: any MataCoreClient

    public init(client: any MataCoreClient) {
        self.client = client
    }

    public func search() async {
        isSearching = true
        defer { isSearching = false }
        do {
            let ids = try await client.findCards(query: query)
            rows = try await client.browserRows(for: ids)
            lastError = nil
        } catch {
            rows = []
            lastError = String(describing: error)
        }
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
}
