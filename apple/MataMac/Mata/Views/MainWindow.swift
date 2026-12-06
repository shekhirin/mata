import AppKit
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
                .navigationSplitViewColumnWidth(
                    min: DeckSidebar.minWidth, ideal: DeckSidebar.idealWidth, max: DeckSidebar.maxWidth
                )
                .background(SidebarDividerReset(width: DeckSidebar.idealWidth))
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
    static let minWidth: CGFloat = 220
    static let idealWidth: CGFloat = 260
    static let maxWidth: CGFloat = 420

    @Environment(AppModel.self) private var model
    @Environment(\.mataTheme) private var theme
    @AppStorage("sidebar.collapsedDecks") private var collapsed = CollapsedDecks()
    @State private var newDeckName = ""
    @State private var isAddingDeck = false
    @State private var pendingEdit: PendingDeckEdit?

    var body: some View {
        @Bindable var model = model
        let tree = DeckTree(model.decks)
        List(selection: $model.selectedDeckID) {
            Section("Decks") {
                ForEach(tree.roots) { deck in
                    DeckSidebarNode(deck: deck, tree: tree, collapsed: $collapsed, pendingEdit: $pendingEdit)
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

/// The deck list as a tree: subdecks by parent path, each level in Anki's order.
struct DeckTree {
    let roots: [DeckSummary]
    private let childrenByParent: [[String]: [DeckSummary]]

    init(_ decks: [DeckSummary]) {
        let sorted = decks.sorted { $0.pathComponents.lexicographicallyPrecedes($1.pathComponents) }
        let paths = Set(sorted.map(\.pathComponents))
        // A deck whose parent is not listed stays reachable at the top level.
        roots = sorted.filter { $0.isTopLevel || !paths.contains(Array($0.pathComponents.dropLast())) }
        childrenByParent = Dictionary(grouping: sorted.filter { !$0.isTopLevel }) { Array($0.pathComponents.dropLast()) }
    }

    func children(of deck: DeckSummary) -> [DeckSummary] {
        childrenByParent[deck.pathComponents] ?? []
    }
}

/// Decks folded in the sidebar, kept on this device. Anki's own collapsed flag is not
/// written, so folding here does not change the deck list in Anki.
struct CollapsedDecks: RawRepresentable, Hashable {
    var ids: Set<DeckID> = []

    init() {}

    init?(rawValue: String) {
        ids = Set(rawValue.split(separator: ",").compactMap { DeckID(String($0)) })
    }

    var rawValue: String { ids.sorted().map(String.init).joined(separator: ",") }

    func isExpanded(_ deck: DeckSummary) -> Bool { !ids.contains(deck.id) }

    mutating func setExpanded(_ expanded: Bool, _ deck: DeckSummary) {
        if expanded { ids.remove(deck.id) } else { ids.insert(deck.id) }
    }
}

/// A deck row and, under a disclosure triangle, its subdecks.
struct DeckSidebarNode: View {
    var deck: DeckSummary
    var tree: DeckTree
    @Binding var collapsed: CollapsedDecks
    @Binding var pendingEdit: PendingDeckEdit?

    var body: some View {
        let children = tree.children(of: deck)
        if children.isEmpty {
            row
        } else {
            DisclosureGroup(isExpanded: expanded) {
                ForEach(children) { child in
                    DeckSidebarNode(deck: child, tree: tree, collapsed: $collapsed, pendingEdit: $pendingEdit)
                }
            } label: {
                row
            }
        }
    }

    private var expanded: Binding<Bool> {
        Binding(
            get: { collapsed.isExpanded(deck) },
            set: { collapsed.setExpanded($0, deck) }
        )
    }

    private var row: some View {
        DeckSidebarRow(deck: deck)
            .tag(deck.id)
            // One element per row: without combining, macOS copies the
            // identifier onto every child (name and each count label).
            .accessibilityElement(children: .combine)
            .accessibilityIdentifier("deck.\(deck.name)")
            .contextMenu { DeckRowMenu(deck: deck, pendingEdit: $pendingEdit) }
    }
}

private struct DeckRowMenu: View {
    var deck: DeckSummary
    @Binding var pendingEdit: PendingDeckEdit?
    @Environment(AppModel.self) private var model

    var body: some View {
        DeckEditMenu(deck: deck, decks: model.decks, begin: { pendingEdit = $0 }) { parent in
            Task { await model.moveDeck(deck, under: parent) }
        }
    }
}

struct DeckSidebarRow: View {
    var deck: DeckSummary
    @Environment(\.mataTheme) private var theme

    var body: some View {
        HStack(spacing: 0) {
            // The outline indents subdecks; the name takes the width the counts leave.
            Text(deck.title)
                .lineLimit(1)
                .truncationMode(.tail)
                .frame(maxWidth: .infinity, alignment: .leading)
                .help(deck.displayName)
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
    /// `.increased` on a selected row in a key window, where the tint is the accent colour.
    @Environment(\.backgroundProminence) private var prominence

    var body: some View {
        ZStack(alignment: .trailing) {
            Text("0000").hidden()
            Text(verbatim: String(count))
                .foregroundStyle(style)
        }
        .font(.callout.monospacedDigit())
        .fixedSize()
        .padding(.leading, Spacing.xs)
    }

    private var style: Color {
        switch (prominence, count) {
        case (.increased, 0): .white.opacity(0.5)
        case (.increased, _): .white
        case (_, 0): .secondary.opacity(0.4)
        case (_, _): color
        }
    }
}

/// Double-clicking the sidebar divider puts the sidebar back at its default width.
/// Left alone, AppKit's split view collapses the detail pane instead, which shows as the
/// sidebar jumping to nearly the whole window.
struct SidebarDividerReset: NSViewRepresentable {
    var width: CGFloat

    func makeNSView(context: Context) -> ProbeView { ProbeView(width: width) }
    func updateNSView(_ view: ProbeView, context: Context) { view.width = width }

    final class ProbeView: NSView {
        var width: CGFloat
        private var monitor: Any?

        init(width: CGFloat) {
            self.width = width
            super.init(frame: .zero)
        }

        @available(*, unavailable) required init?(coder: NSCoder) { fatalError() }

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            if let monitor { NSEvent.removeMonitor(monitor) }
            monitor = nil
            guard window != nil else { return }
            monitor = NSEvent.addLocalMonitorForEvents(matching: .leftMouseDown) { [weak self] event in
                guard let self, event.clickCount == 2, event.window === self.window,
                      let split = self.splitView, self.dividerHit(event, in: split) else { return event }
                split.setPosition(self.width, ofDividerAt: 0)
                return nil
            }
        }

        override func removeFromSuperview() {
            if let monitor { NSEvent.removeMonitor(monitor) }
            monitor = nil
            super.removeFromSuperview()
        }

        /// The split view holding the sidebar, found up the view tree.
        private var splitView: NSSplitView? {
            var view = superview
            while let current = view {
                if let split = current as? NSSplitView, split.isVertical { return split }
                view = current.superview
            }
            return nil
        }

        /// The divider is a hairline; AppKit takes clicks a few points either side of it.
        private func dividerHit(_ event: NSEvent, in split: NSSplitView) -> Bool {
            guard let sidebar = split.arrangedSubviews.first, !split.isSubviewCollapsed(sidebar) else { return false }
            let point = split.convert(event.locationInWindow, from: nil)
            let edge = sidebar.frame.maxX + split.dividerThickness / 2
            return abs(point.x - edge) <= 5 && point.y >= split.bounds.minY && point.y <= split.bounds.maxY
        }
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
            VStack(spacing: Spacing.xs) {
                if let parent = deck.parentDisplayName {
                    Text(parent)
                        .font(.callout)
                        .foregroundStyle(theme.palette.secondaryText)
                }
                Text(deck.title).font(TypeScale.title)
            }
            HStack(spacing: Spacing.xl) {
                stat("New", deck.newCount, theme.palette.accent)
                stat("Learning", deck.learnCount, theme.palette.pitchHigh)
                stat("Review", deck.reviewCount, .green)
            }
            if model.isReplayingHistory {
                Label("Updating review count…", systemImage: "arrow.triangle.2.circlepath")
                    .font(.callout)
                    .foregroundStyle(theme.palette.secondaryText)
                    .accessibilityIdentifier("deck.updating")
            }
            Button("Study Now") { model.studyingDeckID = deck.id }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)
                .keyboardShortcut(.defaultAction)
                .disabled(deck.dueCount == 0)
                .accessibilityIdentifier("deck.study")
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
