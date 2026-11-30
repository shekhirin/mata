import SwiftUI
import UniformTypeIdentifiers
import MataUI

/// Anki packages, declared as imported types in Info.plist so Finder routes them here.
enum PackageTypes {
    static let apkg = UTType(importedAs: "dev.mata.anki-package", conformingTo: .data)
    static let colpkg = UTType(importedAs: "dev.mata.anki-collection-package", conformingTo: .data)
    static var all: [UTType] { [apkg, colpkg] }
    static let extensions: Set<String> = ["apkg", "colpkg"]
}

struct MainWindow: View {
    @Environment(AppModel.self) private var model
    @AppStorage("vocabDisplay") private var vocabDisplay = VocabDisplayOptions()
    @Environment(\.mataTheme) private var theme
    @State private var isDropTargeted = false

    var body: some View {
        switch model.launchState {
        case .loading:
            ProgressView("Opening collection…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .failed(let message):
            ContentUnavailableView("Could not open the collection", systemImage: "exclamationmark.triangle", description: Text(message))
        case .ready:
            content.environment(\.vocabDisplay, vocabDisplay)
        }
    }

    private var content: some View {
        @Bindable var model = model
        return NavigationSplitView {
            DeckSidebar()
                .navigationSplitViewColumnWidth(min: 220, ideal: 260)
        } detail: {
            detail
        }
        .toolbar {
            ToolbarItemGroup {
                Button { ImportPanel.present(model: model) } label: { Label("Import", systemImage: "square.and.arrow.down") }
                if model.layer.conflicts.count > 0 {
                    Button { model.reviewingConflicts = true } label: {
                        Label("\(model.layer.conflicts.count) Sync Conflicts", systemImage: "arrow.triangle.branch")
                    }
                    .badge(model.layer.conflicts.count)
                    .help("A sync replaced changes made on this device; review them")
                    .accessibilityIdentifier("toolbar.conflicts")
                }
                SyncToolbarButton()
            }
        }
        .sheet(isPresented: syncSheetBinding) { SyncSheet().environment(model) }
        .sheet(isPresented: $model.reviewingBackup) {
            if let client = model.client {
                NavigationStack { BackupReviewView(model: model.backup, client: client) }
                    .frame(minWidth: 460, minHeight: 420)
            }
        }
        .sheet(isPresented: $model.reviewingConflicts) {
            if let client = model.client {
                NavigationStack {
                    SyncConflictsView(model: model.layer.conflicts, client: client) { Task { await model.refresh() } }
                        .toolbar {
                            ToolbarItem(placement: .confirmationAction) {
                                Button("Done") { model.reviewingConflicts = false }
                            }
                        }
                }
                .frame(minWidth: 520, minHeight: 420)
            }
        }
        .dropDestination(for: URL.self) { urls, _ in
            let packages = urls.filter { PackageTypes.extensions.contains($0.pathExtension.lowercased()) }
            guard !packages.isEmpty else { return false }
            Task { for url in packages { await model.importPackage(at: url) } }
            return true
        } isTargeted: { isDropTargeted = $0 }
        .overlay {
            if isDropTargeted {
                RoundedRectangle(cornerRadius: 12)
                    .strokeBorder(theme.palette.accent, style: StrokeStyle(lineWidth: 3, dash: [8]))
                    .padding(Spacing.s)
                    .allowsHitTesting(false)
            }
        }
    }

    @ViewBuilder private var detail: some View {
        if let deckID = model.studyingDeckID {
            MacStudyView(deckID: deckID)
                .id(deckID)
        } else if let deck = model.selectedDeck {
            DeckOverview(deck: deck)
        } else {
            ContentUnavailableView(
                "No decks",
                systemImage: "rectangle.stack",
                description: Text("Import an .apkg with ⇧⌘I or drop one here.")
            )
        }
    }

    /// The sheet shows while a sync runs or needs an answer; finished/failed states are
    /// summarised in the toolbar instead.
    private var syncSheetBinding: Binding<Bool> {
        Binding(
            get: {
                switch model.syncPhase {
                case .running(_, .user), .needsFullSync: true
                case .running(_, .automatic), .idle, .finished, .failed: false
                }
            },
            set: { if !$0 { model.dismissSyncResult() } }
        )
    }
}

struct DeckSidebar: View {
    @Environment(AppModel.self) private var model
    @Environment(\.mataTheme) private var theme
    @State private var newDeckName = ""
    @State private var isAddingDeck = false
    @State private var pendingEdit: PendingDeckEdit?

    var body: some View {
        @Bindable var model = model
        List(selection: $model.selectedDeckID) {
            Section("Decks") {
                ForEach(model.decks) { deck in
                    DeckSidebarRow(deck: deck)
                        .tag(deck.id)
                        // One element per row: without combining, macOS copies the
                        // identifier onto every child (name and each count label).
                        .accessibilityElement(children: .combine)
                        .accessibilityIdentifier("deck.\(deck.name)")
                        .contextMenu {
                            DeckEditMenu(deck: deck, decks: model.decks, begin: { pendingEdit = $0 }) { parent in
                                Task { await model.moveDeck(deck, under: parent) }
                            }
                        }
                }
            }
        }
        .onDeleteCommand {
            if let deck = model.selectedDeck { pendingEdit = .delete(deck) }
        }
        .deckEditPrompts(
            $pendingEdit,
            rename: { deck, name in Task { await model.renameDeck(deck, to: name) } },
            delete: { deck in Task { await model.deleteDeck(deck) } }
        )
        .onChange(of: model.selectedDeckID) { model.studyingDeckID = nil }
        .safeAreaInset(edge: .bottom) {
            VStack(alignment: .leading, spacing: Spacing.xs) {
                if let message = model.statusMessage {
                    Text(message)
                        .font(.caption)
                        .foregroundStyle(theme.palette.secondaryText)
                        .lineLimit(3)
                        .accessibilityIdentifier("status.message")
                }
                Label(model.ankiConnectStatus.summary, systemImage: "puzzlepiece.extension")
                    .font(.caption)
                    .foregroundStyle(theme.palette.secondaryText)
                    .lineLimit(1)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(Spacing.s)
        }
        .toolbar {
            ToolbarItem {
                Button { isAddingDeck = true } label: { Label("New Deck", systemImage: "plus") }
            }
        }
        .alert("New Deck", isPresented: $isAddingDeck) {
            TextField("Parent::Child", text: $newDeckName)
            Button("Create") {
                let name = newDeckName
                newDeckName = ""
                Task { await model.createDeck(named: name) }
            }
            Button("Cancel", role: .cancel) { newDeckName = "" }
        }
    }
}

struct DeckSidebarRow: View {
    var deck: DeckSummary
    @Environment(\.mataTheme) private var theme

    var body: some View {
        HStack {
            Text(deck.pathComponents.last ?? deck.name)
                .padding(.leading, CGFloat(deck.pathComponents.count - 1) * Spacing.m)
            Spacer()
            CountText(count: deck.newCount, color: theme.palette.accent)
            CountText(count: deck.learnCount, color: theme.palette.pitchHigh)
            CountText(count: deck.reviewCount, color: .green)
        }
    }
}

/// Reserves four digits per column (as MataUI's `CountBadge`) so three-digit counts
/// never run into their neighbour and columns line up across rows.
struct CountText: View {
    var count: Int
    var color: Color

    var body: some View {
        ZStack(alignment: .trailing) {
            Text("0000").hidden()
            Text(verbatim: String(count))
                .foregroundStyle(count == 0 ? Color.secondary.opacity(0.4) : color)
        }
        .font(.callout.monospacedDigit())
        .padding(.leading, Spacing.xs)
    }
}

struct DeckOverview: View {
    var deck: DeckSummary
    @Environment(AppModel.self) private var model
    @Environment(\.mataTheme) private var theme
    @State private var activity: ReviewActivityLoad = .loading
    @State private var pickedDay: Int?

    /// A year of weeks, as much as the heatmap fits in any window.
    private static let activityDays: UInt32 = 53 * 7

    var body: some View {
        VStack(spacing: Spacing.l) {
            Text(deck.name).font(TypeScale.title)
            HStack(spacing: Spacing.xl) {
                stat("New", deck.newCount, theme.palette.accent)
                stat("Learning", deck.learnCount, theme.palette.pitchHigh)
                stat("Review", deck.reviewCount, .green)
            }
            Button("Study Now") { model.studyingDeckID = deck.id }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)
                .keyboardShortcut(.defaultAction)
                .disabled(deck.dueCount == 0)
                .accessibilityIdentifier("deck.study")
            Text(model.modelStatus)
                .font(.caption)
                .foregroundStyle(theme.palette.secondaryText)
            ReviewActivityView(load: activity, picked: $pickedDay, height: 120)
                .frame(maxWidth: 720)
                .padding(.horizontal, Spacing.xl)
                .accessibilityIdentifier("deck.activity")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(theme.palette.background)
        // The deck's counts change with every answer and sync, and so may its history.
        .task(id: deck) { await loadActivity() }
    }

    private func loadActivity() async {
        guard let client = model.client else { return }
        do {
            activity = .loaded(try await client.reviewActivity(.deck(deck.id), days: Self.activityDays))
        } catch {
            activity = .failed(AppModel.describe(error))
        }
    }

    private func stat(_ title: String, _ value: Int, _ color: Color) -> some View {
        VStack {
            Text("\(value)").font(.system(size: 34, weight: .medium).monospacedDigit()).foregroundStyle(color)
            Text(title).font(.caption).foregroundStyle(theme.palette.secondaryText)
        }
    }
}

struct SyncToolbarButton: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if model.backup.needsReview != nil {
            Button { model.reviewBackup() } label: {
                Label("Backup Needs Review", systemImage: "exclamationmark.icloud")
            }
            .help("The server held a backup back; review it")
            .accessibilityIdentifier("backup.toolbar")
        }
        Button {
            Task { await model.sync() }
        } label: {
            // The sheet shows a sync the user started; this is all an automatic one shows.
            if case .running(_, .automatic) = model.syncPhase {
                ProgressView().controlSize(.small)
            } else {
                Label("Sync", systemImage: symbol)
            }
        }
        .help(help)
        .disabled(!model.isLoggedIn || model.syncPhase.isRunning)
    }

    private var symbol: String {
        switch model.syncPhase {
        case .failed: "exclamationmark.arrow.triangle.2.circlepath"
        default: "arrow.triangle.2.circlepath"
        }
    }

    private var help: String {
        switch model.syncPhase {
        case .idle: model.isLoggedIn ? "Sync (⌘Y)" : "Log in under Settings → Sync"
        case .running: "Syncing…"
        case .needsFullSync: "Full sync required"
        case .finished(_, let date): "Last synced \(date.formatted(date: .omitted, time: .shortened))"
        case .failed(let message): "Sync failed: \(message)"
        }
    }
}
