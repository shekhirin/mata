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
    /// Only a sync the user started shows its progress in a sheet.
    case running(MataUI.SyncProgress?, SyncTrigger)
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
    enum Target: String { case main, browser, addNote = "add-note", deleted, tags, emptyCards = "empty-cards", duplicates, stats }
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
    /// Settings that follow the user to their other devices; set at launch.
    private(set) var shared: SharedSettings?
    private var keychain: KeychainStore?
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
    /// What the Statistics window shows; its toolbar button points it at the selected deck.
    var statsScope: MataUI.StudyScope = .collection
    /// Deck being studied in the main window, or `nil` for the overview.
    var studyingDeckID: DeckID?
    private(set) var statusMessage: String?

    // Services.
    private(set) var ankiConnectStatus: AnkiConnectStatus = .disabled
    private(set) var syncPhase: SyncPhase = .idle
    /// What the sync server offers beyond Anki's protocol; `nil` until read.
    private(set) var serverFeatures: MataUI.ServerFeatures?
    private(set) var isLoggedIn = false
    /// The shared sync account, also when its host key has not reached this Mac yet.
    private(set) var syncAccount: SyncAccount?
    /// Why the shared sync account could not be read.
    private(set) var accountProblem: String?
    /// The built-in RWKV model and its backend, once the collection is open.
    private(set) var modelStatus: String = ""
    /// The model's latest history replay; `nil` until one runs.
    private(set) var schedulerReplay: SchedulerReplay?

    // Navigation requested by AnkiConnect or menus.
    private(set) var windowRequest: WindowRequest?
    var browserQuery = ""
    /// Bumped to make an open browser re-run `browserQuery`.
    private(set) var browserSearchGeneration = 0
    /// Note whose fields seed the Add window (`guiAddCards` with a note id).
    var addNoteTemplateID: NoteID?

    /// The sync server's backup of this account (Mata sync servers only).
    let backup: BackupModel
    /// Set to show the backup review sheet in the main window.
    var reviewingBackup = false
    /// History retention and the sync conflicts the toolbar badges.
    let layer = LayerModel()
    /// Set to show the sync conflicts sheet in the main window.
    var reviewingConflicts = false

    init(preferences: Preferences = Preferences()) {
        self.preferences = preferences
        self.backup = BackupModel(defaults: preferences.defaults)
        backup.onReviewNeeded = BackupNotifier.notify
    }

    /// After each sync and when Settings opens: the server may have held a backup back.
    func refreshBackup() async {
        guard isLoggedIn, let client else { return }
        await backup.refresh(client)
    }

    /// On launch and after each sync: prunes history past the retention setting (a sync may
    /// bring old versions from another device) and rereads the conflicts it left.
    func refreshLayer() async {
        guard let client else { return }
        await layer.refresh(client)
    }

    func reviewBackup() {
        reviewingBackup = true
        windowRequest = WindowRequest(target: .main)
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
            Task { [weak self] in
                for await replay in client.schedulerReplays {
                    await self?.schedulerReplayChanged(replay)
                }
            }
            try await client.setTimeZone(.current)
            self.collection = collection
            self.client = client
            let shared = SharedSettings(store: environment.makeSharedStore(), scope: environment.sharing)
            self.shared = shared
            keychain = KeychainStore(scope: environment.sharing)
            dropLegacyCredentials(sharing: environment.sharing)
            shared.mirrorPreferences(into: preferences.defaults)
            preferences.reloadShared()
            let rendering = RenderingSettings(client: client, shared: shared)
            self.rendering = rendering
            await rendering.load()
            shared.start { [weak self] changed in
                Task { await self?.sharedSettingsChanged(changed) }
            }

            if let seed = environment.seedPackage {
                try await importPackage(data: seed, named: "uitest-seed.apkg")
            }
            if !environment.isUITest {
                await restoreSyncLogin()
                ankiConnectService = AnkiConnectService(collection: collection) { [weak self] request in
                    Task { @MainActor in self?.handle(request) }
                }
                await applyAnkiConnect()
            }
            let info = try await client.model()
            modelStatus = "\(info.label) on \(info.backend)"
            log.notice("ready (model: \(self.modelStatus, privacy: .public))")
            launchState = .ready
            await refreshLayer()
            await refresh()
            await syncAutomatically()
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

    /// Review counts follow the calendar while the model replays history, so the deck
    /// view says so and the counts reload once it is done.
    private func schedulerReplayChanged(_ replay: SchedulerReplay) async {
        schedulerReplay = replay
        switch replay {
        case .running: break
        case .finished: await refresh()
        case .failed(let reason): log.error("history replay failed: \(reason, privacy: .public)")
        }
    }

    var isReplayingHistory: Bool {
        if case .running = schedulerReplay { return true }
        return false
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

    func renameDeck(_ deck: DeckSummary, to name: String) async {
        await editDecks { try await $0.renameDeck(deck.id, to: name) }
    }

    /// `nil` moves the deck to the top level.
    func moveDeck(_ deck: DeckSummary, under parent: DeckSummary?) async {
        await editDecks { _ = try await $0.moveDecks([deck.id], under: parent?.id) }
    }

    func deleteDeck(_ deck: DeckSummary) async {
        await editDecks { client in
            let deletion = try await client.deleteDecks([deck.id])
            statusMessage = "Deleted \(deletion.removedDecks) deck(s) and \(deletion.removedCards) card(s)."
        }
    }

    private func editDecks(_ body: (MataCoreFFIClient) async throws -> Void) async {
        guard let client else { return }
        do {
            try await body(client)
            // A study session may hold the removed deck or cards whose deck changed.
            studyingDeckID = nil
        } catch {
            statusMessage = String(describing: error)
        }
        await refresh()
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
        await rendering?.load()
        await refresh()
    }

    @discardableResult
    func addNote(deckID: DeckID, notetypeID: NotetypeID, fields: [String], tags: [String]) async throws -> NoteID {
        guard let collection else { throw MataCoreError.notFound("collection") }
        let note = try await collection.addNote(input: NewNoteInput(
            deckId: deckID, notetypeId: notetypeID, fields: fields, tags: tags, allowDuplicate: false
        ))
        await refresh()
        return note.id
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

    // MARK: Shared settings

    /// Applies what another device changed. Theme and answer buttons only need the
    /// preferences re-read.
    private func sharedSettingsChanged(_ changed: Set<SharedSetting>) async {
        preferences.reloadShared()
        if changed.contains(.syncAccount) {
            await restoreSyncLogin()
        }
        if changed.contains(where: { if case .notetypeHTML = $0 { true } else { false } }) {
            await rendering?.load()
        }
    }

    /// Host keys from before sharing lived in the file-based keychain under another
    /// service. Signing in once now signs in every device.
    private func dropLegacyCredentials(sharing: SharingScope) {
        guard sharing == .iCloud else { return }
        try? KeychainStore(service: "dev.mata.mac.sync", scope: .thisDevice).deleteAll()
        preferences.dropLegacySyncAccount()
    }

    // MARK: Sync

    /// Signs in with the shared account once its host key is here. iCloud Keychain and
    /// iCloud key-value storage sync independently, so the account can arrive first;
    /// activating the app retries.
    func restoreSyncLogin() async {
        guard let client, let shared, let keychain else { return }
        do {
            guard case .signedIn(let account)? = try shared.syncAccount() else {
                syncAccount = nil
                isLoggedIn = false
                return
            }
            syncAccount = account
            guard let key = try keychain.read(account: account.username) else {
                isLoggedIn = false
                return
            }
            await client.configureSync(endpoint: account.endpoint, hostKey: key, syncMedia: preferences.syncMedia)
            accountProblem = nil
            isLoggedIn = true
        } catch {
            syncAccount = nil
            isLoggedIn = false
            accountProblem = Self.describe(error)
        }
    }

    func logIn(endpoint: String, username: String, password: String) async throws {
        guard let client, let shared, let keychain else { return }
        guard let url = URL(string: endpoint), url.scheme == "https" || url.scheme == "http" else {
            throw MataCoreError.invalidInput("“\(endpoint)” is not an http(s) URL")
        }
        try await client.login(endpoint: url, username: username, password: password, syncMedia: preferences.syncMedia)
        guard let key = await client.hostKey else { throw MataCoreError.sync("login returned no host key") }
        if let previous = syncAccount, previous.username != username {
            try? keychain.delete(account: previous.username)
        }
        let account = SyncAccount(endpoint: url, username: username)
        if syncAccount != account {
            // Days recorded for another account are not this one's; the core tells servers
            // apart by URL but not accounts on one server.
            try await client.forgetStudyDays()
            await refreshServerFeatures()
            backup.reset()
        }
        try keychain.write(key, account: username)
        try shared.setSyncAccount(.signedIn(account))
        syncAccount = account
        accountProblem = nil
        isLoggedIn = true
    }

    /// The account may have arrived before its host key; activation is a cheap time to look
    /// again. UI tests never sign in.
    func retrySyncLoginIfWaiting() async {
        guard environment?.isUITest == false, !isLoggedIn, syncAccount != nil else { return }
        await restoreSyncLogin()
    }

    /// Signs out every device: the host key and the account are both shared.
    func logOut() {
        if let account = syncAccount {
            try? keychain?.delete(account: account.username)
        }
        try? shared?.setSyncAccount(.signedOut)
        syncAccount = nil
        isLoggedIn = false
        serverFeatures = nil
        backup.reset()
        Task {
            // On failure the days stay until the next login to another account drops them.
            try? await client?.forgetStudyDays()
        }
    }

    func refreshServerFeatures() async {
        guard let client else { return }
        // Unreadable features show as not checked; the next sync rewrites them.
        serverFeatures = try? await client.serverFeatures()
    }

    func sync(_ trigger: SyncTrigger = .user) async {
        guard let client, !syncPhase.isRunning else { return }
        await run(client.sync(), trigger)
    }

    /// Anki's automatic sync: on open, on quit, and after studying, so reviews reach the
    /// user's other devices without a click.
    func syncAutomatically() async {
        guard isLoggedIn, preferences.syncsAutomatically else { return }
        await sync(.automatic)
    }

    func fullSync(_ direction: MataUI.FullSyncDirection) async {
        guard let client, !syncPhase.isRunning else { return }
        await run(client.fullSync(direction), .user)
    }

    func dismissSyncResult() {
        if !syncPhase.isRunning { syncPhase = .idle }
    }

    private func run(_ stream: AsyncThrowingStream<MataUI.SyncProgress, Error>, _ trigger: SyncTrigger) async {
        syncPhase = .running(nil, trigger)
        do {
            for try await progress in stream {
                switch progress {
                case .finished(.fullSyncRequired):
                    syncPhase = .needsFullSync
                case .finished(let outcome):
                    syncPhase = .finished(outcome, Date())
                default:
                    syncPhase = .running(progress, trigger)
                }
            }
        } catch {
            syncPhase = .failed(Self.describe(error))
        }
        await adoptMovedSyncEndpoint()
        await refreshServerFeatures()
        await refreshBackup()
        await refreshLayer()
        // A sync can bring notetypes another device chose a rendering for.
        await rendering?.load()
        await refresh()
    }

    /// AnkiWeb moves an account to its sync host by redirecting `meta`; the core follows it
    /// and reports the new endpoint. Keep using it on every device (the host key is keyed by
    /// username, so it stays where it is).
    func adoptMovedSyncEndpoint() async {
        guard let client, let shared, var account = syncAccount,
              let moved = await client.syncEndpoint, moved != account.endpoint
        else { return }
        account.endpoint = moved
        // On failure the old endpoint stays; the next sync is simply redirected again.
        if (try? shared.setSyncAccount(.signedIn(account))) != nil {
            syncAccount = account
        }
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
