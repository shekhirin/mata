import MataUI
import SwiftUI

struct SettingsScreen: View {
    @Environment(AppModel.self) private var app
    @AppStorage("theme") private var theme: MataTheme = .light

    var body: some View {
        Form {
            Section {
                Picker("Scheduler", selection: Binding(
                    get: { app.schedulerChoice },
                    set: { choice in Task { await app.selectScheduler(choice) } }
                )) {
                    ForEach(SchedulerChoice.allCases) { Text($0.title).tag($0) }
                }
                .accessibilityIdentifier("settings.scheduler")
                Text(app.schedulerChoice.summary)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                modelStatus
            } header: {
                Text("Scheduling")
            }

            Section("Sync") {
                SyncAccountView()
            }

            Section("Appearance") {
                Picker("Theme", selection: $theme) {
                    ForEach(MataTheme.allCases) { Text($0.rawValue.capitalized).tag($0) }
                }
            }
        }
        .navigationTitle("Settings")
    }

    @ViewBuilder private var modelStatus: some View {
        switch app.modelStatus {
        case .notNeeded:
            EmptyView()
        case .loading:
            HStack { ProgressView(); Text("Loading model…") }
        case .loaded(let label, let backend):
            LabeledContent("Model", value: "\(label) · \(backend == "metal" ? "GPU" : "CPU")")
                .accessibilityIdentifier("settings.model")
        case .unavailable(let message):
            Label(message, systemImage: "exclamationmark.triangle")
                .foregroundStyle(.orange)
                .accessibilityIdentifier("settings.modelMissing")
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

    var body: some View {
        if app.isLoggedIn, let endpoint = app.syncEndpoint {
            LabeledContent("Server", value: endpoint.host() ?? endpoint.absoluteString)
            if let status = app.sync?.statusText {
                Text(status).font(.footnote).foregroundStyle(.secondary)
            }
            Button("Sync Now") { Task { await app.sync?.sync() } }
                .disabled(app.sync?.isRunning ?? true)
            Button("Log Out", role: .destructive) { app.logout() }
        } else {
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
