import SwiftUI
import MataUI

/// Progress while syncing, and Anki's upload-or-download question when schemas diverged.
struct SyncSheet: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        VStack(spacing: Spacing.m) {
            switch model.syncPhase {
            case .running(let progress, _):
                if case .media(let done, let total)? = progress, total > 0 {
                    ProgressView(value: min(1, Double(done) / Double(total)))
                        .frame(width: 240)
                } else {
                    ProgressView()
                }
                Text(progressText(progress))
            case .needsFullSync:
                Text("Full sync required").font(.headline)
                Text("""
                The collection on the server and this Mac can no longer be merged (for example, \
                a note type's fields changed on both). Choose which copy to keep; the other is replaced.
                """)
                .fixedSize(horizontal: false, vertical: true)
                HStack {
                    Button("Cancel", role: .cancel) { model.dismissSyncResult() }
                    Spacer()
                    Button("Download from Server") { Task { await model.fullSync(.download) } }
                    Button("Upload to Server") { Task { await model.fullSync(.upload) } }
                }
            case .idle, .finished, .failed:
                EmptyView()
            }
        }
        .padding(Spacing.l)
        .frame(width: 440)
    }

    private func progressText(_ progress: MataUI.SyncProgress?) -> String {
        switch progress {
        case nil, .connecting?: "Connecting…"
        case .collection(let sent, let received)?: "Syncing collection (\(sent) sent, \(received) received)…"
        case .media(let done, let total)?: total > 0 ? "Syncing media \(done)/\(total)…" : "Syncing media…"
        case .finished?: "Finishing…"
        }
    }
}

/// Always rendered while the app runs, so it also performs window requests coming from
/// AnkiConnect (`guiBrowse`, `guiAddCards`) even when no window is open.
struct MenuBarLabel: View {
    @Environment(AppModel.self) private var model
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        HStack(spacing: 2) {
            Image(systemName: model.backup.needsReview == nil ? "rectangle.stack" : "exclamationmark.icloud")
            if model.dueCount > 0 { Text("\(model.dueCount)") }
        }
        .onChange(of: model.windowRequest) { _, request in
            guard let request else { return }
            openWindow(id: request.target.rawValue)
            NSApplication.shared.activate()
        }
        .task {
            // Day rollover and AnkiConnect writes change due counts without app events.
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(60))
                await model.refresh()
            }
        }
    }
}

struct MenuBarContent: View {
    @Environment(AppModel.self) private var model
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Text("\(model.dueCount) cards due")
        Text(model.ankiConnectStatus.summary)
        Divider()
        Button("Open Mata") {
            openWindow(id: WindowRequest.Target.main.rawValue)
            NSApplication.shared.activate()
        }
        Button("Add Note…") {
            openWindow(id: WindowRequest.Target.addNote.rawValue)
            NSApplication.shared.activate()
        }
        Button("Browse") {
            openWindow(id: WindowRequest.Target.browser.rawValue)
            NSApplication.shared.activate()
        }
        Button("Sync Now") { Task { await model.sync() } }
            .disabled(!model.isLoggedIn || model.syncPhase.isRunning)
        if model.backup.needsReview != nil {
            Button("Backup Needs Review…") {
                model.reviewBackup()
                NSApplication.shared.activate()
            }
        }
        Divider()
        SettingsLink { Text("Settings…") }
        Button("Quit Mata") { NSApplication.shared.terminate(nil) }
            .keyboardShortcut("q")
    }
}
