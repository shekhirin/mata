import SwiftUI
import MataUI

struct SettingsView: View {
    var body: some View {
        TabView {
            GeneralSettings().tabItem { Label("General", systemImage: "gearshape") }
            SyncSettingsView().tabItem { Label("Sync", systemImage: "arrow.triangle.2.circlepath") }
            AnkiConnectSettingsView().tabItem { Label("AnkiConnect", systemImage: "puzzlepiece.extension") }
            CardSettingsTab().tabItem { Label("Cards", systemImage: "rectangle.on.rectangle") }
        }
        .frame(width: 520)
        .padding(Spacing.m)
    }
}

struct GeneralSettings: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        @Bindable var preferences = model.preferences
        Form {
            Picker("Theme", selection: $preferences.theme) {
                ForEach(Appearance.allCases) { Text($0.rawValue.capitalized).tag($0) }
            }
            LabeledContent("Scheduler", value: "RWKV-Instant")
            LabeledContent("Model", value: model.modelStatus)
            Picker("Answer buttons", selection: $preferences.answerButtons) {
                ForEach(AnswerButtons.allCases, id: \.self) { Text($0.label).tag($0) }
            }
            Toggle(isOn: $preferences.showsStudyButtons) {
                Text("Show study buttons")
                Text("Without them, Space shows the answer and \(preferences.answerButtons.keyRangeHint) answer.")
            }
        }
        .formStyle(.grouped)
    }
}

struct SyncSettingsView: View {
    @Environment(AppModel.self) private var model
    @State private var endpoint = ""
    @State private var username = ""
    @State private var password = ""
    @State private var message: String?
    @State private var isWorking = false

    var body: some View {
        @Bindable var preferences = model.preferences
        Form {
            if model.isLoggedIn, let account = model.syncAccount {
                LabeledContent("Server", value: account.endpoint.absoluteString)
                LabeledContent("Account", value: account.username)
                Toggle("Sync media", isOn: $preferences.syncMedia)
                Toggle(isOn: $preferences.syncsAutomatically) {
                    Text("Sync automatically")
                    Text("When Mata opens or quits, and after studying.")
                }
                Button("Log Out") { model.logOut() }
                Section {
                    ServerFeaturesList(features: model.serverFeatures)
                } header: {
                    Text("Server Features")
                } footer: {
                    Text("Every Anki sync server syncs your collection and media. Features marked red need a Mata sync server.")
                }
                .task { await model.refreshServerFeatures() }
                if model.backup.status != nil || model.backup.problem != nil {
                    Section {
                        BackupStatusRows(model: model.backup) { model.reviewBackup() }
                    } header: {
                        Text("Backup")
                    } footer: {
                        Text("Your Mata server copies your collection to another sync server, such as AnkiWeb. It never removes anything there without asking.")
                    }
                    .task { await model.refreshBackup() }
                }
            } else {
                if let account = model.syncAccount {
                    Text("Signed in as \(account.username) on another device; waiting for iCloud Keychain to bring the key, or log in again.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                if let problem = model.accountProblem {
                    Text(problem).font(.caption).foregroundStyle(.red)
                }
                TextField("Server URL", text: $endpoint, prompt: Text(AppModel.ankiWebSyncEndpoint))
                TextField("Username", text: $username)
                SecureField("Password", text: $password)
                Button("Log In") { Task { await logIn() } }
                    .disabled(endpoint.isEmpty || username.isEmpty || password.isEmpty || isWorking)
            }
            if let message {
                Text(message).font(.caption).foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .onAppear {
            // Upstream Anki's default; self-hosted servers replace it.
            endpoint = model.syncAccount?.endpoint.absoluteString ?? AppModel.ankiWebSyncEndpoint
            username = model.syncAccount?.username ?? ""
        }
    }

    private func logIn() async {
        isWorking = true
        defer { isWorking = false }
        do {
            try await model.logIn(endpoint: endpoint, username: username, password: password)
            password = ""
            message = model.shared?.scope == .iCloud
                ? "Logged in. Your other devices sign in through iCloud Keychain."
                : "Logged in. The host key is stored in your Keychain."
        } catch {
            message = AppModel.describe(error)
        }
    }
}

struct AnkiConnectSettingsView: View {
    @Environment(AppModel.self) private var model
    @State private var enabled = true
    @State private var port = AnkiConnectConfiguration.defaultPort
    @State private var originsText = ""
    @State private var problem: String?

    var body: some View {
        Form {
            Toggle("Enable AnkiConnect (Yomitan, ASBPlayer, …)", isOn: $enabled)
            TextField("Port", value: $port, format: .number.grouping(.never))
            VStack(alignment: .leading) {
                Text("Allowed origins (one per line)")
                TextEditor(text: $originsText)
                    .font(.system(.body, design: .monospaced))
                    .frame(minHeight: 70)
                Text("Origins listed here are granted by requestPermission without asking, e.g. chrome-extension://<id>.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            LabeledContent("Status", value: model.ankiConnectStatus.summary)
            if let problem {
                Text(problem).foregroundStyle(.red).font(.caption)
            }
            Button("Apply") { Task { await apply() } }
        }
        .formStyle(.grouped)
        .onAppear {
            enabled = model.preferences.ankiConnectEnabled
            port = model.preferences.ankiConnectPort
            originsText = model.preferences.ankiConnectAllowedOrigins.joined(separator: "\n")
        }
    }

    private func apply() async {
        let configuration = AnkiConnectConfiguration(
            enabled: enabled, port: port, allowedOrigins: AnkiConnectConfiguration.parseOrigins(originsText)
        )
        if let problem = configuration.validate() {
            self.problem = problem.description
            return
        }
        problem = nil
        model.preferences.ankiConnectEnabled = configuration.enabled
        model.preferences.ankiConnectPort = configuration.port
        model.preferences.ankiConnectAllowedOrigins = configuration.allowedOrigins
        await model.applyAnkiConnect()
    }
}

/// What vocab cards show, and which note types use their own HTML.
struct CardSettingsTab: View {
    @Environment(AppModel.self) private var model
    @AppStorage("vocabDisplay") private var vocabDisplay = VocabDisplayOptions()

    var body: some View {
        if let client = model.client, let rendering = model.rendering {
            NavigationStack {
                Form {
                    Section("Vocabulary cards") {
                        VocabDisplaySettings(options: $vocabDisplay)
                    }
                    Section {
                        NavigationLink("Note Types") {
                            NotetypeSettingsView(client: client, settings: rendering)
                        }
                        NavigationLink("Fields & Templates") {
                            NotetypeFieldEditorList(client: client, mataServer: model.serverFeatures?.studyDays) {
                                Task { await model.refresh() }
                            }
                        }
                        NavigationLink("Word Audio") { WordAudioSourceSettings() }
                    }
                    Section {
                        HistoryRetentionPicker(layer: model.layer, client: client)
                    } header: {
                        Text("Note history")
                    } footer: {
                        Text("Every edit keeps the version it replaces, on this Mac. Open a note's history from its editor; deleted notes are under Collection ▸ Recently Deleted.")
                    }
                }
                .formStyle(.grouped)
            }
            .frame(minHeight: 480)
        } else {
            ProgressView()
        }
    }
}
