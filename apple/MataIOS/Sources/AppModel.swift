import Foundation
import MataCore
import MataCoreFFIClient
import MataUI
import Observation
import WidgetKit

/// App-wide state: the open collection, scheduler/model status, sync account and
/// imports. Screens observe it; all core work goes through `MataCoreFFIClient`.
@MainActor
@Observable
final class AppModel {
    enum State {
        case launching
        case ready(MataCoreFFIClient)
        case failed(String)
    }

    enum ModelStatus: Equatable {
        /// FSRS needs no model.
        case notNeeded
        case loading
        case loaded(label: String, backend: String)
        /// The mode's bundled model is absent or failed to load; scheduling uses FSRS.
        case unavailable(String)
    }

    struct ImportResult: Equatable {
        var filename: String
        var message: String
        var succeeded: Bool
    }

    private(set) var state: State = .launching
    private(set) var schedulerChoice: SchedulerChoice
    private(set) var modelStatus: ModelStatus = .notNeeded
    /// The shared sync account, also when its host key has not reached this device yet.
    private(set) var syncAccount: SyncAccount?
    private(set) var isLoggedIn = false
    /// Why the shared sync account could not be read.
    private(set) var accountProblem: String?
    var lastImport: ImportResult?
    /// Bumped after imports, sync and edits so deck lists reload.
    private(set) var collectionVersion = 0
    private(set) var sync: SyncCoordinator?
    /// Per-card-type rendering choices; set once the collection is open.
    private(set) var rendering: RenderingSettings?

    let configuration: LaunchConfiguration
    /// Settings that follow the user to their other devices.
    let shared: SharedSettings
    private let keychain: KeychainStore
    private let models: ModelLocator

    /// AnkiWeb's sync entry point, upstream Anki's default. AnkiWeb then redirects each
    /// account to its own sync host, which `adoptMovedSyncEndpoint` persists.
    nonisolated static let ankiWebSyncEndpoint = "https://sync.ankiweb.net/"

    init(
        configuration: LaunchConfiguration,
        keychain: KeychainStore? = nil,
        models: ModelLocator = .bundled
    ) {
        self.configuration = configuration
        self.shared = SharedSettings(store: configuration.sharedStore, scope: configuration.sharing)
        self.keychain = keychain ?? KeychainStore(scope: configuration.sharing)
        self.models = models
        self.schedulerChoice = SchedulerChoice.stored(in: configuration.defaults)
    }

    var syncEndpoint: URL? { syncAccount?.endpoint }

    var client: MataCoreFFIClient? {
        if case .ready(let client) = state { return client }
        return nil
    }

    // MARK: Launch

    func launch() async {
        guard case .launching = state else { return }
        do {
            let client = try await MataCoreFFIClient.open(directory: configuration.collectionDirectory)
            state = .ready(client)
            dropLegacyCredentials()
            shared.mirrorPreferences(into: configuration.defaults)
            schedulerChoice = SchedulerChoice.stored(in: configuration.defaults)
            let rendering = RenderingSettings(client: client, shared: shared)
            self.rendering = rendering
            await rendering.load()
            refreshVocabModels()
            shared.start { [weak self] changed in
                Task { await self?.sharedSettingsChanged(changed) }
            }
            sync = SyncCoordinator(client: client, background: .application) { [weak self] in
                await self?.adoptMovedSyncEndpoint()
                // A sync can bring notetypes another device chose a rendering for.
                await self?.rendering?.load()
                self?.collectionChanged()
            }
            await applyScheduler(schedulerChoice, client: client)
            await restoreSyncAccount()
            await refreshWidgets()
            if let fixture = configuration.fixturePackage {
                await importPackage(data: fixture, filename: "fixture.apkg")
            }
        } catch {
            state = .failed("Could not open the collection: \(SyncCoordinator.describe(error))")
        }
    }

    /// Re-reads the device time zone (the day boundary depends on it), e.g. on foreground.
    func refreshTimeZone() async {
        try? await client?.setTimeZone(.current)
        await refreshWidgets()
    }

    func collectionChanged() {
        collectionVersion += 1
        Task { await refreshWidgets() }
        refreshVocabModels()
    }

    /// Parses new and edited vocab notes ahead of study. Cards parse on demand anyway, so a
    /// failure here only costs that work later; it is not worth interrupting the user.
    private func refreshVocabModels() {
        guard let client else { return }
        Task.detached(priority: .utility) { try? await client.refreshVocabModels() }
    }

    // MARK: Widgets

    /// 53 weeks: GitHub's year grid, wider than any widget family draws. The streak is
    /// counted over the whole history regardless.
    private static let widgetHistoryDays: UInt32 = 53 * 7

    /// Rewrites the review-activity snapshot the widgets draw and asks them to redraw.
    func refreshWidgets() async {
        guard let client, let store = configuration.reviewActivityStore else { return }
        do {
            try store.save(try await client.reviewActivity(days: Self.widgetHistoryDays))
            WidgetCenter.shared.reloadAllTimelines()
        } catch {
            // The widgets keep showing the previous snapshot; the next change retries.
        }
    }

    // MARK: Scheduler

    func selectScheduler(_ choice: SchedulerChoice) async {
        guard let client else { return }
        choice.store(in: configuration.defaults)
        schedulerChoice = choice
        await applyScheduler(choice, client: client)
        collectionChanged()
    }

    private func applyScheduler(_ choice: SchedulerChoice, client: MataCoreFFIClient) async {
        guard let modelName = choice.modelName else {
            await client.setScheduler(.fsrs)
            modelStatus = .notNeeded
            return
        }
        guard let bundle = models.bundle(named: modelName) else {
            await client.setScheduler(.fsrs)
            modelStatus = .unavailable("The \(modelName.uppercased()) model is not bundled in this build. Using FSRS.")
            return
        }
        modelStatus = .loading
        do {
            let info = try await client.loadModel(bundle: bundle)
            await client.setScheduler(choice.kind)
            modelStatus = .loaded(label: info.label, backend: info.backend)
        } catch {
            await client.setScheduler(.fsrs)
            modelStatus = .unavailable("Could not load \(modelName.uppercased()): \(SyncCoordinator.describe(error)). Using FSRS.")
        }
    }

    // MARK: Import

    /// Imports a package the user picked or opened; the file is copied first because
    /// Files/share URLs are security-scoped and may vanish after the callback.
    func importPackage(at url: URL) async {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        do {
            let data = try Data(contentsOf: url)
            await importPackage(data: data, filename: url.lastPathComponent)
        } catch {
            lastImport = ImportResult(filename: url.lastPathComponent, message: error.localizedDescription, succeeded: false)
        }
    }

    func importPackage(data: Data, filename: String) async {
        guard let client else { return }
        let ext = (filename as NSString).pathExtension.lowercased()
        guard ext == "apkg" || ext == "colpkg" else {
            lastImport = ImportResult(filename: filename, message: "Only .apkg and .colpkg files can be imported.", succeeded: false)
            return
        }
        let temp = FileManager.default.temporaryDirectory.appending(path: "import-\(UUID().uuidString).\(ext)")
        do {
            try data.write(to: temp)
            defer { try? FileManager.default.removeItem(at: temp) }
            let summary = try await client.collection.importPackage(path: temp.path(percentEncoded: false))
            lastImport = ImportResult(
                filename: filename,
                message: "Imported \(summary.notes) notes, \(summary.cards) cards, \(summary.mediaFiles) media files.",
                succeeded: true
            )
            await rendering?.load()
            collectionChanged()
        } catch {
            lastImport = ImportResult(filename: filename, message: SyncCoordinator.describe(error), succeeded: false)
        }
    }

    // MARK: Adding notes

    func noteAdder() -> NoteAdder? {
        guard let client else { return nil }
        return { [weak self] notetypeID, deckID, fields, tags in
            let note = try await client.collection.addNote(input: NewNoteInput(
                deckId: deckID, notetypeId: notetypeID, fields: fields, tags: tags, allowDuplicate: false
            ))
            await self?.collectionChanged()
            return note.id
        }
    }

    // MARK: Shared settings

    /// Applies what another device changed. Theme and answer buttons need nothing here:
    /// the mirror writes them to `UserDefaults`, which `@AppStorage` observes.
    private func sharedSettingsChanged(_ changed: Set<SharedSetting>) async {
        guard let client else { return }
        if changed.contains(.scheduler) {
            let choice = SchedulerChoice.stored(in: configuration.defaults)
            if choice != schedulerChoice {
                schedulerChoice = choice
                await applyScheduler(choice, client: client)
                collectionChanged()
            }
        }
        if changed.contains(.syncAccount) {
            await restoreSyncAccount()
        }
        if changed.contains(where: { if case .notetypeHTML = $0 { true } else { false } }) {
            await rendering?.load()
        }
    }

    /// Host keys from before sharing: iOS kept them per endpoint on this device only, and
    /// without a username they cannot be moved. Signing in once signs in every device.
    private func dropLegacyCredentials() {
        guard configuration.sharing == .iCloud else { return }
        try? KeychainStore(service: keychain.service, scope: .thisDevice).deleteAll()
        configuration.defaults.removeObject(forKey: "syncEndpoint")
    }

    // MARK: Sync account

    /// Signs in with the shared account once its host key is here. iCloud Keychain and
    /// iCloud key-value storage sync independently, so the account can arrive first; the
    /// next foreground or keychain-carrying change retries.
    func restoreSyncAccount() async {
        guard let client else { return }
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
            await client.configureSync(endpoint: account.endpoint, hostKey: key)
            accountProblem = nil
            isLoggedIn = true
        } catch {
            syncAccount = nil
            isLoggedIn = false
            accountProblem = SyncCoordinator.describe(error)
        }
    }

    /// Exchanges the password for a host key and keeps only the key (Keychain).
    func login(endpoint: URL, username: String, password: String) async throws {
        guard let client else { return }
        guard endpoint.scheme == "https" || endpoint.scheme == "http" else {
            throw MataCoreError.invalidInput("The server URL must start with https:// or http://")
        }
        try await client.login(endpoint: endpoint, username: username, password: password)
        guard let key = await client.hostKey else { throw MataCoreError.sync("login returned no host key") }
        if let previous = syncAccount, previous.username != username {
            try? keychain.delete(account: previous.username)
        }
        try keychain.write(key, account: username)
        let account = SyncAccount(endpoint: endpoint, username: username)
        try shared.setSyncAccount(.signedIn(account))
        syncAccount = account
        accountProblem = nil
        isLoggedIn = true
    }

    /// AnkiWeb moves an account to its sync host by answering `meta` with a redirect; the
    /// core follows it and reports the new endpoint. Keep using it from now on, on every
    /// device (the host key is keyed by username, so it stays put).
    func adoptMovedSyncEndpoint() async {
        guard let client, var account = syncAccount, let moved = await client.syncEndpoint,
              moved != account.endpoint
        else { return }
        account.endpoint = moved
        // On failure the old endpoint stays; the next sync is simply redirected again.
        if (try? shared.setSyncAccount(.signedIn(account))) != nil {
            syncAccount = account
        }
    }

    /// Signs out every device: the host key and the account are both shared.
    func logout() {
        if let account = syncAccount {
            try? keychain.delete(account: account.username)
        }
        try? shared.setSyncAccount(.signedOut)
        syncAccount = nil
        isLoggedIn = false
        // The client keeps the key in memory until relaunch; reopening is not worth it
        // because sync is only reachable from the UI while logged in.
    }
}
