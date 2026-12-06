import MataCoreFFIClient
import MataUI
import SwiftUI
import UniformTypeIdentifiers

/// Destinations pushed onto the main navigation stack from Today and deck pages.
enum AppRoute: Hashable {
    case deck(DeckID)
    case study(StudyScope, title: String)
    case browse
    case settings
}

/// Today (the whole collection) at the root, with decks, study, browse and settings pushed on top.
/// One `DeckListViewModel` serves every page so counts agree across the stack.
struct CollectionNavigation: View {
    let client: MataCoreFFIClient
    @Environment(AppModel.self) private var app
    @State private var decks: DeckListViewModel
    @State private var path: [AppRoute] = []

    init(client: MataCoreFFIClient) {
        self.client = client
        self._decks = State(initialValue: DeckListViewModel(client: client))
    }

    var body: some View {
        NavigationStack(path: $path) {
            DeckPage(client: client, decks: decks, deckID: nil, path: $path)
                .navigationDestination(for: AppRoute.self) { route in
                    switch route {
                    case .deck(let id):
                        DeckPage(client: client, decks: decks, deckID: id, path: $path)
                    case .study(let scope, let title):
                        StudyScreen(client: client, decks: decks, scope: scope, title: title)
                    case .browse:
                        BrowseScreen(client: client)
                    case .settings:
                        SettingsScreen()
                    }
                }
        }
        .task(id: app.countsVersion) { await decks.load() }
    }
}

/// Today (`deckID == nil`) or one deck: what is due with a Study button, then the subdecks.
struct DeckPage: View {
    let client: MataCoreFFIClient
    let decks: DeckListViewModel
    /// `nil` is the collection root.
    let deckID: DeckID?
    @Binding var path: [AppRoute]
    @Environment(AppModel.self) private var app
    @Environment(\.mataTheme) private var theme
    @Environment(\.dismiss) private var dismiss
    @State private var showingImporter = false
    @State private var addingNote = false
    @State private var newDeckName: String?
    @State private var pendingEdit: PendingDeckEdit?
    @State private var showingOptions = false
    @State private var activity: ReviewActivityLoad = .loading
    @State private var pickedDay: Int?

    /// A year of weeks, as much as the heatmap fits on any screen.
    private static let activityDays: UInt32 = 53 * 7

    private var deck: DeckSummary? { deckID.flatMap(decks.deck) }
    private var scope: StudyScope { deckID.map(StudyScope.deck) ?? .collection }
    private var isRoot: Bool { deckID == nil }
    private var children: [DeckSummary] {
        deck.map { $0.children(in: decks.decks) } ?? DeckSummary.topLevel(in: decks.decks)
    }
    private var title: String { deck?.title ?? "Today" }

    var body: some View {
        prompts(sheets(list))
            .clearsHeatmapPick($pickedDay)
            .refreshable {
                if app.isLoggedIn { await app.sync?.sync() }
                await decks.load()
                await decks.loadOverview(scope)
            }
            .task(id: app.countsVersion) { await decks.loadOverview(scope) }
            .task(id: app.collectionVersion) { await loadActivity() }
            // A deck deleted (here or by sync) takes its page with it.
            .onChange(of: decks.decks) {
                if deckID != nil && deck == nil { dismiss() }
            }
    }

    private var list: some View {
        List {
            if isRoot, let sync = app.sync {
                if let issue = sync.issueText {
                    HStack {
                        Label(issue, systemImage: "exclamationmark.icloud")
                            .font(TypeScale.caption)
                            .foregroundStyle(theme.palette.secondaryText)
                            .accessibilityIdentifier("sync.issue")
                        Spacer()
                        Button("Retry") { Task { await sync.sync() } }
                            .font(TypeScale.caption)
                            .disabled(sync.isRunning)
                            .accessibilityIdentifier("sync.retry")
                    }
                } else if !Self.showsProgressAsSubtitle, let status = sync.progressText {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(status)
                            .font(TypeScale.caption)
                            .foregroundStyle(theme.palette.secondaryText)
                            .accessibilityIdentifier("sync.status")
                        // Media can take minutes after a full download; studying stays possible.
                        if let fraction = sync.mediaFraction {
                            ProgressView(value: fraction)
                                .accessibilityIdentifier("sync.mediaProgress")
                        }
                    }
                }
            }
            if !(isRoot && decks.decks.isEmpty) {
                Section {
                    StudyHeader(
                        overview: decks.overviews[scope],
                        tomorrow: decks.tomorrow[scope],
                        isUpdating: app.isReplayingHistory,
                        studyTitle: isRoot ? "Study" : "Study \(title)"
                    ) {
                        path.append(.study(scope, title: title))
                    }
                }
                .listRowBackground(Color.clear)
                .listRowInsets(EdgeInsets())
            }
            if !children.isEmpty {
                Section(isRoot ? "Decks" : "Subdecks") {
                    ForEach(children) { child in
                        row(child)
                    }
                }
            }
            if let deck, children.isEmpty {
                Section {
                    LabeledContent("Cards", value: deck.cardCount.formatted())
                }
            }
            if !(isRoot && decks.decks.isEmpty) {
                Section("Activity") {
                    ReviewActivityView(load: activity, picked: $pickedDay)
                        .accessibilityIdentifier("deck.activity")
                }
            }
        }
        .overlay {
            if isRoot && decks.decks.isEmpty {
                ContentUnavailableView {
                    Label("No decks yet", systemImage: "rectangle.stack")
                } description: {
                    Text("Import an .apkg deck or sync with your server.")
                } actions: {
                    Button("Import Deck…") { showingImporter = true }
                }
            }
        }
        .navigationTitle(title)
        .inlineNavigationTitle()
        .modifier(SyncProgressSubtitle(text: isRoot ? app.sync?.progressText : nil))
        .toolbar { toolbar }
    }

    /// iOS 26 can put progress under the title, where it shows without pushing the decks
    /// down; earlier systems get a list row while the sync runs.
    private static var showsProgressAsSubtitle: Bool {
        if #available(iOS 26.0, *) { true } else { false }
    }

    private func loadActivity() async {
        do {
            activity = .loaded(try await client.reviewActivity(scope, days: Self.activityDays))
        } catch {
            activity = .failed(SyncCoordinator.describe(error))
        }
    }

    private func sheets(_ content: some View) -> some View {
        content
        .fileImporter(isPresented: $showingImporter, allowedContentTypes: Self.packageTypes) { result in
            if case .success(let url) = result {
                Task { await app.importPackage(at: url) }
            }
        }
        .sheet(isPresented: $addingNote) {
            NavigationStack {
                NoteEditorView(
                    model: NoteEditorViewModel(target: .new(notetypeID: nil, deckID: deckID), client: client, adder: app.noteAdder())
                ) { added in
                    // Keep the sheet open after adding, like Anki's Add window; Cancel closes.
                    if added == nil { addingNote = false }
                }
            }
        }
        .sheet(isPresented: $showingOptions) {
            if let deck {
                DeckOptionsSheet(deck: deck, decks: decks) { edit($0) }
                    .presentationDetents([.medium, .large])
            }
        }
    }

    private func prompts(_ content: some View) -> some View {
        content
        .deckEditPrompts(
            $pendingEdit,
            rename: { deck, name in edit { await decks.renameDeck(deck, to: name) } },
            delete: { deck in edit { await decks.deleteDeck(deck) } }
        )
        .alert(
            "Couldn’t Change Decks",
            isPresented: Binding(get: { decks.lastError != nil }, set: { if !$0 { decks.lastError = nil } })
        ) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(decks.lastError ?? "")
        }
        .alert(isRoot ? "New Deck" : "New Subdeck", isPresented: Binding(get: { newDeckName != nil }, set: { if !$0 { newDeckName = nil } })) {
            TextField(isRoot ? "Parent::Child" : "Name", text: Binding(get: { newDeckName ?? "" }, set: { newDeckName = $0 }))
            Button("Create") {
                let name = newDeckName ?? ""
                newDeckName = nil
                edit { await decks.createDeck(named: deck.map { "\($0.name)::\(name)" } ?? name) }
            }
            Button("Cancel", role: .cancel) { newDeckName = nil }
        }
        .confirmationDialog(
            "Full sync required",
            isPresented: Binding(
                get: { isRoot && app.sync?.phase == .needsFullSyncChoice },
                set: { if !$0 { app.sync?.dismissFullSyncChoice() } }
            ),
            titleVisibility: .visible
        ) {
            Button("Download from server", role: .destructive) {
                Task { await app.sync?.fullSync(.download) }
            }
            Button("Upload this device", role: .destructive) {
                Task { await app.sync?.fullSync(.upload) }
            }
            Button("Cancel", role: .cancel) { app.sync?.cancelFullSyncChoice() }
        } message: {
            Text("This collection and the server can no longer be merged. Choose which side to keep; the other side's changes since the last sync will be lost.")
        }
    }

    private func row(_ child: DeckSummary) -> some View {
        let paused = child.isPaused(in: decks.decks)
        let subdecks = child.children(in: decks.decks).count
        return NavigationLink(value: AppRoute.deck(child.id)) {
            HStack(spacing: Spacing.m) {
                Image(systemName: paused ? "pause.circle" : subdecks > 0 ? "folder.fill" : "rectangle.stack.fill")
                    .font(.title3)
                    .foregroundStyle(paused ? theme.palette.secondaryText : theme.palette.accent)
                    .frame(width: 28)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(child.title)
                        .font(TypeScale.body)
                        .foregroundStyle(paused ? theme.palette.secondaryText : theme.palette.text)
                    Text(subtitle(child, subdecks: subdecks, paused: paused))
                        .font(TypeScale.caption)
                        .foregroundStyle(theme.palette.secondaryText)
                }
                Spacer()
                if !paused && child.dueCount > 0 {
                    Text(verbatim: String(child.dueCount))
                        .monospacedDigit()
                        .foregroundStyle(theme.palette.secondaryText)
                        .accessibilityLabel("\(child.dueCount) due")
                }
            }
        }
        .accessibilityIdentifier("deck.\(child.name)")
        .contextMenu {
            Button("Study", systemImage: "play.fill") { path.append(.study(.deck(child.id), title: child.title)) }
            Divider()
            DeckEditMenu(deck: child, decks: decks.decks, begin: { pendingEdit = $0 }) { parent in
                edit { await decks.moveDeck(child, under: parent) }
            }
        }
        .swipeActions(edge: .leading) {
            Button("Study", systemImage: "play.fill") { path.append(.study(.deck(child.id), title: child.title)) }
                .tint(theme.palette.accent)
        }
        .swipeActions {
            Button("Delete", systemImage: "trash") { pendingEdit = .delete(child) }
                .tint(.red)
        }
    }

    private func subtitle(_ deck: DeckSummary, subdecks: Int, paused: Bool) -> String {
        var parts: [String] = []
        if paused { parts.append(String(localized: "Paused")) }
        if subdecks > 0 { parts.append(String(localized: "\(subdecks) subdecks")) }
        parts.append(String(localized: "\(deck.cardCount) cards"))
        return parts.joined(separator: " · ")
    }

    private var settingsAttentionCount: Int {
        (app.backup.needsReview == nil ? 0 : 1) + app.layer.conflicts.count
    }

    @ToolbarContentBuilder
    private var toolbar: some ToolbarContent {
        if isRoot {
            ToolbarItemGroup(placement: .topBarLeading) {
                Button {
                    path.append(.settings)
                } label: {
                    Image(systemName: "gearshape")
                        .overlay(alignment: .topTrailing) {
                            if settingsAttentionCount > 0 {
                                Circle()
                                    .fill(.red)
                                    .frame(width: 8, height: 8)
                                    .offset(x: 2, y: -2)
                            }
                        }
                }
                .accessibilityLabel("Settings")
                .accessibilityValue(settingsAttentionCount > 0 ? "\(settingsAttentionCount) need attention" : "")
                .accessibilityIdentifier("decks.settings")

                if app.isLoggedIn, let sync = app.sync {
                    Button {
                        Task { await sync.sync() }
                    } label: {
                        Label("Sync", systemImage: "arrow.triangle.2.circlepath")
                            .modifier(SpinsWhile(active: sync.isRunning))
                    }
                    .disabled(sync.isRunning)
                    .accessibilityIdentifier("decks.sync")
                }
            }
            ToolbarItem(placement: .topBarTrailing) {
                Button("Browse", systemImage: "magnifyingglass") { path.append(.browse) }
                    .accessibilityIdentifier("decks.browse")
            }
        } else {
            ToolbarItem(placement: .topBarTrailing) {
                Button("Deck Options", systemImage: "slider.horizontal.3") { showingOptions = true }
                    .accessibilityIdentifier("deck.options")
            }
        }
        ToolbarItem(placement: .topBarTrailing) {
            Menu {
                Button("Add Note", systemImage: "square.and.pencil") { addingNote = true }
                Button(isRoot ? "New Deck" : "New Subdeck", systemImage: "folder.badge.plus") { newDeckName = "" }
                if isRoot {
                    Button("Import Deck…", systemImage: "square.and.arrow.down") { showingImporter = true }
                }
            } label: {
                Label("Add", systemImage: "plus")
            }
            .accessibilityIdentifier("decks.add")
        }
    }

    /// Deck edits change counts the rest of the app shows (badge, widgets, sync state).
    private func edit(_ body: @escaping @MainActor () async -> Void) {
        Task {
            await body()
            app.collectionChanged()
        }
    }

    static let packageTypes: [UTType] = [
        UTType(importedAs: "net.ankiweb.apkg"),
        UTType(importedAs: "net.ankiweb.colpkg"),
    ]
}

/// What is due with the Study button, or "All caught up" with tomorrow's count.
struct StudyHeader: View {
    let overview: StudyOverview?
    let tomorrow: StudyCounts?
    /// The model is still replaying history, so reviews are counted by calendar.
    let isUpdating: Bool
    let studyTitle: String
    let study: () -> Void
    @Environment(\.mataTheme) private var theme

    var body: some View {
        VStack(spacing: Spacing.s) {
            if let overview {
                if overview.counts.total == 0 {
                    caughtUp
                } else {
                    due(overview)
                }
            } else {
                ProgressView().frame(height: 120)
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, Spacing.m)
    }

    private var caughtUp: some View {
        Group {
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 64))
                .foregroundStyle(.green)
                .padding(.bottom, Spacing.xs)
                .accessibilityHidden(true)
            Text("All caught up")
                .font(.title2.weight(.semibold))
                .accessibilityIdentifier("study.caughtUp")
            if let tomorrow {
                Text(tomorrow.total == 0 ? "Nothing due tomorrow" : "\(tomorrow.total) due tomorrow")
                    .font(.subheadline)
                    .foregroundStyle(theme.palette.secondaryText)
            }
            updatingNote
        }
    }

    @ViewBuilder
    private var updatingNote: some View {
        if isUpdating {
            Label("Updating review count…", systemImage: "arrow.triangle.2.circlepath")
                .font(TypeScale.caption)
                .foregroundStyle(theme.palette.secondaryText)
                .accessibilityIdentifier("study.updating")
        }
    }

    @ViewBuilder
    private func due(_ overview: StudyOverview) -> some View {
        Text(verbatim: String(overview.counts.total))
            .font(.system(size: 64, weight: .semibold, design: .rounded))
            .monospacedDigit()
            .accessibilityIdentifier("study.dueCount")
        Text(dueCaption(overview))
            .font(.subheadline)
            .foregroundStyle(theme.palette.secondaryText)
        updatingNote
        HStack(spacing: Spacing.l) {
            count(overview.counts.newCount, "New", theme.palette.accent)
            count(overview.counts.learnCount, "Learning", theme.palette.pitchHigh)
            count(overview.counts.reviewCount, "Review", .green)
        }
        .padding(.top, Spacing.xs)
        Button(action: study) {
            Text(studyTitle)
                .font(.headline)
                // The accent is light in dark mode; the background color keeps the label legible on it.
                .foregroundStyle(Color(uiColor: .systemBackground))
                .frame(maxWidth: .infinity)
        }
        .buttonStyle(.borderedProminent)
        .buttonBorderShape(.capsule)
        .controlSize(.large)
        .padding(.top, Spacing.m)
        .padding(.horizontal, Spacing.m)
        .accessibilityIdentifier("study.start")
    }

    private func dueCaption(_ overview: StudyOverview) -> String {
        guard let seconds = overview.estimatedSeconds else { return String(localized: "due") }
        return String(localized: "due · \(StudyEstimate.label(seconds: seconds))")
    }

    private func count(_ value: Int, _ label: LocalizedStringKey, _ color: Color) -> some View {
        VStack(spacing: 2) {
            Text(verbatim: String(value))
                .font(.title3.weight(.semibold).monospacedDigit())
                .foregroundStyle(value == 0 ? theme.palette.secondaryText.opacity(0.5) : color)
            Text(label)
                .font(TypeScale.caption)
                .foregroundStyle(theme.palette.secondaryText)
        }
    }
}

private struct SyncProgressSubtitle: ViewModifier {
    let text: String?

    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            content.navigationSubtitle(text ?? "")
        } else {
            content
        }
    }
}

/// The sync button spinning is the whole signal that a sync is under way, as in Mail.
private struct SpinsWhile: ViewModifier {
    let active: Bool

    func body(content: Content) -> some View {
        if #available(iOS 18.0, *) {
            content.symbolEffect(.rotate, isActive: active)
        } else {
            content
        }
    }
}
