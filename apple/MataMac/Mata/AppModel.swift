import Foundation
import MataCore
import MataCoreFFIClient
import MataUI
import os

private let log = Logger(subsystem: "dev.mata.mac", category: "app")

/// Sync as the app shows it. `needsFullSync` is a question for the user, as in Anki:
/// schemas diverged and only an explicit upload or download can reconcile them.
enum SyncPhase: Sendable, Hashable {
    case idle
    case running(MataUI.SyncProgress?)
    case needsFullSync
    case finished(SyncOutcome, Date)
    case failed(String)

    var isRunning: Bool {
        if case .running = self { return true }
        return false
    }
}

/// A window the app wants opened. Views own `openWindow`, so the model publishes requests
/// and a long-lived view (the menu bar label) performs them.
struct WindowRequest: Identifiable, Equatable {
    enum Target: String { case main, browser, addNote = "add-note" }
    let id = UUID()
    let target: Target
}

/// App-wide state: the open collection, AnkiConnect, sync, and navigation requests.
@MainActor
@Observable
final class AppModel {
    enum LaunchState {
        case loading
        case ready
        case failed(String)
    }

    let preferences: Preferences
    private let keychain: KeychainStore
    /// AnkiWeb's sync entry point, upstream Anki's default. AnkiWeb then redirects each
    /// account to its own sync host, which `adoptMovedSyncEndpoint` persists.
    nonisolated static let ankiWebSyncEndpoint = "https://sync.ankiweb.net/"
    private(set) var launchState: LaunchState = .loading
    private(set) var client: MataCoreFFIClient?
    /// Per-card-type rendering choices; set once the collection is open.
    private(set) var rendering: RenderingSettings?
    private(set) var collection: MataCollection?
    private var environment: AppEnvironment?
    private var ankiConnectService: AnkiConnectService?

    // Collection state.
    private(set) var decks: [DeckSummary] = []
    private(set) var notetypes: [Notetype] = []
    var selectedDeckID: DeckID?
    /// Deck being studied in the main window, or `nil` for the overview.
    var studyingDeckID: DeckID?
    private(set) var statusMessage: String?

    // Services.
    private(set) var ankiConnectStatus: AnkiConnectStatus = .disabled
    private(set) var syncPhase: SyncPhase = .idle
    private(set) var isLoggedIn = false
    private(set) var modelStatus: String = "No model loaded"

    // Navigation requested by AnkiConnect or menus.
    private(set) var windowRequest: WindowRequest?
    var browserQuery = ""
    /// Bumped to make an open browser re-run `browserQuery`.
    private(set) var browserSearchGeneration = 0
    /// Note whose fields seed the Add window (`guiAddCards` with a note id).
    var addNoteTemplateID: NoteID?

    init(preferences: Preferences = Preferences(), keychain: KeychainStore = KeychainStore()) {
        self.preferences = preferences
        self.keychain = keychain
    }

    // MARK: Launch

    func launch() async {
        guard case .loading = launchState, client == nil else { return }
        do {
            let environment = try AppEnvironment.current()
            self.environment = environment
            // Opening runs SQLite setup synchronously; keep it off the main actor.
            let directory = environment.collectionDirectory
            let collection = try await Task.detached { try MataCollection.open(directory: directory) }.value
            let client = MataCoreFFIClient(collection: collection)
            try await client.setTimeZone(.current)
            self.collection = collection
            self.client = client
            let rendering = RenderingSettings(client: client)
            self.rendering = rendering
            await rendering.load()

            if let seed = environment.seedPackage {
                try await importPackage(data: seed, named: "uitest-seed.apkg")
            }
            if !environment.isUITest {
                restoreSyncLogin()
                ankiConnectService = AnkiConnectService(collection: collection) { [weak self] request in
                    Task { @MainActor in self?.handle(request) }
                }
                await applyAnkiConnect()
            }
            // UI tests pin FSRS for this run only; the saved preference is left alone.
            await applyScheduler(environment.isUITest ? .fsrs : preferences.scheduler)
            log.notice("ready (scheduler: \(self.modelStatus, privacy: .public))")
            launchState = .ready
            await refresh()
        } catch {
            log.error("launch failed: \(String(describing: error), privacy: .public)")
            launchState = .failed(String(describing: error))
        }
    }

    func shutdown() async {
        await ankiConnectService?.stop()
    }

    // MARK: Collection

    func refresh() async {
        guard let client else { return }
        do {
            decks = try await client.decks()
            notetypes = try await client.notetypes()
            if selectedDeckID == nil || !decks.contains(where: { $0.id == selectedDeckID }) {
                selectedDeckID = decks.first(where: { $0.dueCount > 0 })?.id ?? decks.first?.id
            }
            // Parse new and edited vocab notes ahead of study. Cards parse on demand anyway,
            // so a failure here only costs that work later.
            Task.detached(priority: .utility) { try? await client.refreshVocabModels() }
        } catch {
            statusMessage = String(describing: error)
        }
    }

    /// Cards due today across the collection. Deck counts already include subdecks, so
    /// only top-level decks are summed.
    var dueCount: Int { Self.dueCount(of: decks) }

    nonisolated static func dueCount(of decks: [DeckSummary]) -> Int {
        decks.filter { $0.pathComponents.count == 1 }.reduce(0) { $0 + $1.dueCount }
    }

    var selectedDeck: DeckSummary? {
        decks.first { $0.id == selectedDeckID }
    }

    func createDeck(named name: String) async {
        guard let client, !name.trimmingCharacters(in: .whitespaces).isEmpty else { return }
        do {
            let deck = try await client.createDeck(named: name)
            await refresh()
            selectedDeckID = deck.id
        } catch {
            statusMessage = String(describing: error)
        }
    }

    /// Imports an `.apkg`/`.colpkg` the user picked or dropped (security-scoped in the sandbox).
    func importPackage(at url: URL) async {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        do {
            try await importPackage(path: url.path(percentEncoded: false), displayName: url.lastPathComponent)
        } catch {
            log.error("import failed: \(String(describing: error), privacy: .public)")
            statusMessage = "Import failed: \(error)"
        }
    }

    private func importPackage(data: Data, named name: String) async throws {
        let temporary = FileManager.default.temporaryDirectory.appending(path: name)
        try data.write(to: temporary)
        defer { try? FileManager.default.removeItem(at: temporary) }
        try await importPackage(path: temporary.path(percentEncoded: false), displayName: name)
    }

    private func importPackage(path: String, displayName: String) async throws {
        guard let collection else { return }
        let summary = try await collection.importPackage(path: path)
        statusMessage = "Imported \(displayName): \(summary.notes) notes, \(summary.cards) cards, \(summary.mediaFiles) media files."
        log.notice("\(self.statusMessage ?? "", privacy: .public)")
        await refresh()
    }

    func addNote(deckID: DeckID, notetypeID: NotetypeID, fields: [String], tags: [String]) async throws {
        guard let collection else { return }
        _ = try await collection.addNote(input: NewNoteInput(
            deckId: deckID, notetypeId: notetypeID, fields: fields, tags: tags, allowDuplicate: false
        ))
        await refresh()
    }

    // MARK: Scheduler

    func setScheduler(_ mode: SchedulingMode) async {
        preferences.scheduler = mode
        await applyScheduler(mode)
        await refresh()
    }

    private func applyScheduler(_ mode: SchedulingMode) async {
        guard let client else { return }
        guard let name = ModelCatalog.modelName(for: mode) else {
            await client.setScheduler(.fsrs)
            modelStatus = "FSRS-5"
            return
        }
        guard let bundle = environment?.modelsDirectory?.appending(path: name, directoryHint: .isDirectory),
              FileManager.default.fileExists(atPath: bundle.path(percentEncoded: false))
        else {
            // Never fall back silently: the user chose RWKV, so say why FSRS is running.
            await client.setScheduler(.fsrs)
            modelStatus = "Model \(name) is not bundled; using FSRS-5"
            return
        }
        do {
            let info = try await client.loadModel(bundle: bundle)
            await client.setScheduler(mode == .rwkvCurve ? .rwkvCurve : .rwkvInstant)
            modelStatus = "\(info.label) on \(info.backend)"
        } catch {
            await client.setScheduler(.fsrs)
            modelStatus = "Could not load \(name) (\(error)); using FSRS-5"
        }
    }

    // MARK: AnkiConnect

    func applyAnkiConnect() async {
        guard let service = ankiConnectService else { return }
        ankiConnectStatus = await service.apply(preferences.ankiConnect)
    }

    func handle(_ request: AnkiConnectGuiRequest) {
        switch request {
        case .browse(let query, _):
            browserQuery = query
            browserSearchGeneration += 1
            windowRequest = WindowRequest(target: .browser)
        case .addCards(let noteID):
            addNoteTemplateID = noteID
            windowRequest = WindowRequest(target: .addNote)
        }
    }

    func requestWindow(_ target: WindowRequest.Target) {
        windowRequest = WindowRequest(target: target)
    }

    func browse(query: String) {
        browserQuery = query
        browserSearchGeneration += 1
        requestWindow(.browser)
    }

    // MARK: Sync

    var syncAccount: String { preferences.syncUsername }

    private func restoreSyncLogin() {
        guard let client,
              let endpoint = URL(string: preferences.syncEndpoint),
              !preferences.syncUsername.isEmpty,
              let key = try? keychain.hostKey(for: preferences.syncUsername)
        else { return }
        let media = preferences.syncMedia
        Task { await client.configureSync(endpoint: endpoint, hostKey: key, syncMedia: media) }
        isLoggedIn = true
    }

    func logIn(endpoint: String, username: String, password: String) async throws {
        guard let client else { return }
        guard let url = URL(string: endpoint), url.scheme == "https" || url.scheme == "http" else {
            throw MataCoreError.invalidInput("“\(endpoint)” is not an http(s) URL")
        }
        try await client.login(endpoint: url, username: username, password: password, syncMedia: preferences.syncMedia)
        guard let key = await client.hostKey else { return }
        try keychain.setHostKey(key, for: username)
        preferences.syncEndpoint = endpoint
        preferences.syncUsername = username
        isLoggedIn = true
    }

    func logOut() {
        try? keychain.removeHostKey(for: preferences.syncUsername)
        isLoggedIn = false
    }

    func sync() async {
        guard let client, !syncPhase.isRunning else { return }
        await run(client.sync())
    }

    func fullSync(_ direction: MataUI.FullSyncDirection) async {
        guard let client, !syncPhase.isRunning else { return }
        await run(client.fullSync(direction))
    }

    func dismissSyncResult() {
        if !syncPhase.isRunning { syncPhase = .idle }
    }

    private func run(_ stream: AsyncThrowingStream<MataUI.SyncProgress, Error>) async {
        syncPhase = .running(nil)
        do {
            for try await progress in stream {
                switch progress {
                case .finished(.fullSyncRequired):
                    syncPhase = .needsFullSync
                case .finished(let outcome):
                    syncPhase = .finished(outcome, Date())
                default:
                    syncPhase = .running(progress)
                }
            }
        } catch {
            syncPhase = .failed(Self.describe(error))
        }
        await adoptMovedSyncEndpoint()
        await refresh()
    }

    /// AnkiWeb moves an account to its sync host by redirecting `meta`; the core follows it
    /// and reports the new endpoint. Keep using it (the host key is keyed by username, so it
    /// stays where it is).
    func adoptMovedSyncEndpoint() async {
        guard let client, let moved = await client.syncEndpoint,
              moved.absoluteString != preferences.syncEndpoint
        else { return }
        preferences.syncEndpoint = moved.absoluteString
    }

    /// A user-facing sentence for a failed operation (no enum dumps).
    static func describe(_ error: Error) -> String {
        switch error as? MataCoreError {
        case .sync(let message), .storage(let message), .notFound(let message), .invalidInput(let message):
            message
        case .boundExceeded(let name, let limit):
            "\(name) exceeds \(limit)"
        case .nothingToUndo:
            "Nothing to undo"
        case nil:
            error.localizedDescription
        }
    }
}

extension AppModel: StudyFeedback {
    func didAnswer(_ rating: MataUI.Rating) {
        Task { await refresh() }
    }

    func didUndo() {
        Task { await refresh() }
    }
}
