import MataUI
import SwiftUI

struct SettingsScreen: View {
    @Environment(AppModel.self) private var app
    @State private var reviewingBackup = false
    @AppStorage("theme") private var theme: Appearance = .system
    @AppStorage("answerButtons") private var answerButtons: AnswerButtons = .two
    @AppStorage("studyButtons") private var showsStudyButtons = true
    @AppStorage("vocabDisplay") private var vocabDisplay = VocabDisplayOptions()

    var body: some View {
        Form {
            Section {
                Picker("Answer buttons", selection: $answerButtons) {
                    ForEach(AnswerButtons.allCases, id: \.self) { Text($0.label).tag($0) }
                }
                .accessibilityIdentifier("settings.answerButtons")
            } header: {
                Text("Scheduling")
            } footer: {
                Text("Mata always shows the card you are most likely to forget now (RWKV-Instant). Two buttons grade each review as pass or fail, which the model learns from cleanly.")
            }

            Section {
                Toggle("Show study buttons", isOn: $showsStudyButtons)
                    .accessibilityIdentifier("settings.studyButtons")
            } header: {
                Text("Study")
            } footer: {
                Text("Hides Show Answer and the answer buttons. Tap the card to show the answer, then tap or swipe left for Again and right for Good.")
            }

            Section("Sync") {
                SyncAccountView()
            }

            if app.isLoggedIn {
                Section {
                    ServerFeaturesList(features: app.serverFeatures)
                } header: {
                    Text("Server Features")
                } footer: {
                    Text("Every Anki sync server syncs your collection and media. Features marked red need a Mata sync server.")
                }
                .task { await app.refreshServerFeatures() }

                if app.backup.status != nil || app.backup.problem != nil {
                    Section {
                        BackupStatusRows(model: app.backup) { reviewingBackup = true }
                    } header: {
                        Text("Backup")
                    } footer: {
                        Text("Your Mata server copies your collection to another sync server, such as AnkiWeb. It never removes anything there without asking.")
                    }
                }
            }

            if let client = app.client {
                Section {
                    NavigationLink {
                        SyncConflictsView(model: app.layer.conflicts, client: client) { app.collectionChanged() }
                    } label: {
                        LabeledContent("Sync Conflicts") {
                            if app.layer.conflicts.count > 0 { Text("\(app.layer.conflicts.count)") }
                        }
                    }
                    .accessibilityIdentifier("settings.conflicts")
                    NavigationLink("Recently Deleted") {
                        DeletedNotesView(model: DeletedNotesModel(client: client)) { app.collectionChanged() }
                    }
                    .accessibilityIdentifier("settings.deleted")
                    HistoryRetentionPicker(layer: app.layer, client: client)
                } header: {
                    Text("History")
                } footer: {
                    Text("Every edit keeps the version it replaces, on this device. Sync conflicts list what a sync replaced with another device's change.")
                }
            }

            if let client = app.client {
                Section {
                    NavigationLink("Tags") {
                        TagManagerView(model: TagManagerModel(client: client)) { app.collectionChanged() }
                    }
                    .accessibilityIdentifier("settings.tags")
                    NavigationLink("Find Duplicates") {
                        DuplicatesView(model: DuplicatesModel(client: client)) { app.collectionChanged() }
                    }
                    .accessibilityIdentifier("settings.duplicates")
                    NavigationLink("Empty Cards") {
                        EmptyCardsView(model: EmptyCardsModel(client: client)) { app.collectionChanged() }
                    }
                    .accessibilityIdentifier("settings.emptyCards")
                } header: {
                    Text("Collection")
                } footer: {
                    Text("Rename, merge, or delete tags across every note; resolve duplicate notes; remove cards whose fields went empty.")
                }
            }

            if let client = app.client, let rendering = app.rendering {
                Section {
                    VocabDisplaySettings(options: $vocabDisplay)
                    NavigationLink("Note Types") {
                        NotetypeSettingsView(client: client, settings: rendering)
                    }
                    .accessibilityIdentifier("settings.notetypes")
                    NavigationLink("Fields & Templates") {
                        NotetypeFieldEditorList(client: client, mataServer: app.serverFeatures?.studyDays) {
                            app.collectionChanged()
                        }
                    }
                    .accessibilityIdentifier("settings.fields")
                    NavigationLink("Word Audio") { WordAudioSourceSettings() }
                        .accessibilityIdentifier("settings.wordAudio")
                } header: {
                    Text("Cards")
                } footer: {
                    Text("What Mata's vocabulary cards show. Note Types switches a note type to its own HTML; Fields adds, renames, reorders and types its fields. Word Audio picks where Find Audio looks.")
                }
            }

            Section("Appearance") {
                Picker("Theme", selection: $theme) {
                    ForEach(Appearance.allCases) { Text($0.rawValue.capitalized).tag($0) }
                }
            }
        }
        .navigationTitle("Settings")
        .inlineNavigationTitle()
        .task(id: app.isLoggedIn) { await app.refreshBackup() }
        .sheet(isPresented: $reviewingBackup) {
            if let client = app.client {
                NavigationStack { BackupReviewView(model: app.backup, client: client) }
            }
        }
    }
}

private struct SyncAccountView: View {
    @Environment(AppModel.self) private var app
    // Upstream Anki's default; self-hosted servers replace it.
    @State private var server = AppModel.ankiWebSyncEndpoint
    @State private var username = ""
    @State private var password = ""
    @State private var isWorking = false
    @State private var error: String?
    @AppStorage(AppModel.autoSyncKey) private var syncsAutomatically = true

    var body: some View {
        if app.isLoggedIn, let endpoint = app.syncEndpoint {
            LabeledContent("Server", value: endpoint.host() ?? endpoint.absoluteString)
            if let sync = app.sync {
                if let status = sync.progressText ?? sync.issueText {
                    Text(status).font(.footnote).foregroundStyle(.secondary)
                } else if let lastSynced = sync.lastSynced {
                    Text("Last synced \(lastSynced, format: .relative(presentation: .named))")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            }
            Button("Sync Now") { Task { await app.sync?.sync() } }
                .disabled(app.sync?.isRunning ?? true)
            Toggle(isOn: $syncsAutomatically) {
                Text("Sync automatically")
                Text("When Mata opens or goes to the background, and after studying.")
            }
            .accessibilityIdentifier("sync.automatic")
            Button("Log Out", role: .destructive) { app.logout() }
            if endpoint.host()?.hasSuffix("ankiweb.net") == true {
                AnkiWebAttribution()
            }
        } else {
            if let account = app.syncAccount {
                Text("Signed in as \(account.username) on another device; waiting for iCloud Keychain to bring the key, or log in again.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .onAppear {
                        server = account.endpoint.absoluteString
                        username = account.username
                    }
            }
            if let problem = app.accountProblem {
                Text(problem).font(.footnote).foregroundStyle(.red)
            }
            TextField("Server", text: $server, prompt: Text(AppModel.ankiWebSyncEndpoint))
                .textContentType(.URL)
                .keyboardType(.URL)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .accessibilityIdentifier("sync.server")
            TextField("Username", text: $username)
                .textContentType(.username)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .accessibilityIdentifier("sync.username")
            SecureField("Password", text: $password)
                .textContentType(.password)
                .accessibilityIdentifier("sync.password")
            if let error {
                Text(error).font(.footnote).foregroundStyle(.red)
            }
            Button {
                Task { await login() }
            } label: {
                if isWorking { ProgressView() } else { Text("Log In") }
            }
            .disabled(isWorking || server.isEmpty || username.isEmpty || password.isEmpty)
            .accessibilityIdentifier("sync.login")
        }
    }

    private func login() async {
        guard let url = URL(string: server.trimmingCharacters(in: .whitespaces)) else {
            error = "Invalid server URL"
            return
        }
        isWorking = true
        defer { isWorking = false }
        do {
            try await app.login(endpoint: url, username: username, password: password)
            password = ""
            error = nil
        } catch {
            self.error = SyncCoordinator.describe(error)
        }
    }
}

/// AnkiWeb is a free service funded by AnkiMobile sales; clients that use it should say so.
private struct AnkiWebAttribution: View {
    @Environment(\.openURL) private var openURL

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Label("Sync provided by AnkiWeb", systemImage: "icloud.and.arrow.up")
                .font(.footnote.weight(.semibold))
            Text("AnkiWeb is supported by sales of AnkiMobile. Please consider purchasing a copy to support the sync servers.")
                .font(.footnote)
                .foregroundStyle(.secondary)
            Button("View AnkiMobile in the App Store") {
                // AnkiMobile Flashcards (Ankitects Pty Ltd).
                if let url = URL(string: "https://apps.apple.com/app/id373493387") { openURL(url) }
            }
            .font(.footnote)
        }
        .padding(.vertical, 4)
    }
}
