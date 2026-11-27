import MataCoreFFIClient
import MataUI
import SwiftUI
import UniformTypeIdentifiers

struct DecksScreen: View {
    let client: MataCoreFFIClient
    @Environment(AppModel.self) private var app
    @Environment(\.mataTheme) private var theme
    @State private var decks: DeckListViewModel
    @State private var showingImporter = false
    @State private var addingNote = false
    @State private var newDeckName: String?

    init(client: MataCoreFFIClient) {
        self.client = client
        self._decks = State(initialValue: DeckListViewModel(client: client))
    }

    var body: some View {
        List {
            if let status = app.sync?.statusText {
                VStack(alignment: .leading, spacing: 6) {
                    Text(status)
                        .font(TypeScale.caption)
                        .foregroundStyle(theme.palette.secondaryText)
                        .accessibilityIdentifier("sync.status")
                    // Media can take minutes after a full download; studying stays possible.
                    if let fraction = app.sync?.mediaFraction {
                        ProgressView(value: fraction)
                            .accessibilityIdentifier("sync.mediaProgress")
                    }
                }
            }
            ForEach(decks.rows) { row in
                NavigationLink(value: row.deck) {
                    HStack {
                        Text(row.title)
                            .font(TypeScale.body)
                            .padding(.leading, CGFloat(row.depth) * Spacing.m)
                        Spacer()
                        DueCount(count: row.deck.newCount, color: theme.palette.accent)
                        DueCount(count: row.deck.learnCount, color: theme.palette.pitchHigh)
                        DueCount(count: row.deck.reviewCount, color: .green)
                    }
                }
                .accessibilityIdentifier("deck.\(row.deck.name)")
            }
        }
        .overlay {
            if decks.rows.isEmpty {
                ContentUnavailableView {
                    Label("No decks yet", systemImage: "rectangle.stack")
                } description: {
                    Text("Import an .apkg deck or sync with your server.")
                } actions: {
                    Button("Import Deck…") { showingImporter = true }
                }
            }
        }
        .navigationTitle("Decks")
        .navigationDestination(for: DeckSummary.self) { deck in
            StudyScreen(client: client, deck: deck)
        }
        .toolbar {
            ToolbarItem(placement: .topBarLeading) {
                if app.isLoggedIn, let sync = app.sync {
                    Button {
                        Task { await sync.sync() }
                    } label: {
                        Label("Sync", systemImage: "arrow.triangle.2.circlepath")
                    }
                    .disabled(sync.isRunning)
                    .accessibilityIdentifier("decks.sync")
                }
            }
            ToolbarItem(placement: .topBarTrailing) {
                Menu {
                    Button("Add Note", systemImage: "square.and.pencil") { addingNote = true }
                    Button("New Deck", systemImage: "folder.badge.plus") { newDeckName = "" }
                    Button("Import Deck…", systemImage: "square.and.arrow.down") { showingImporter = true }
                } label: {
                    Label("Add", systemImage: "plus")
                }
                .accessibilityIdentifier("decks.add")
            }
        }
        .fileImporter(isPresented: $showingImporter, allowedContentTypes: Self.packageTypes) { result in
            if case .success(let url) = result {
                Task { await app.importPackage(at: url) }
            }
        }
        .sheet(isPresented: $addingNote) {
            NavigationStack {
                NoteEditorView(
                    model: NoteEditorViewModel(target: .new(notetypeID: nil, deckID: nil), client: client, adder: app.noteAdder())
                ) { added in
                    // Keep the sheet open after adding, like Anki's Add window; Cancel closes.
                    if added == nil { addingNote = false }
                }
            }
        }
        .alert("New Deck", isPresented: Binding(get: { newDeckName != nil }, set: { if !$0 { newDeckName = nil } })) {
            TextField("Parent::Child", text: Binding(get: { newDeckName ?? "" }, set: { newDeckName = $0 }))
            Button("Create") {
                let name = newDeckName ?? ""
                newDeckName = nil
                Task {
                    await decks.createDeck(named: name)
                    app.collectionChanged()
                }
            }
            Button("Cancel", role: .cancel) { newDeckName = nil }
        }
        .confirmationDialog(
            "Full sync required",
            isPresented: Binding(
                get: { app.sync?.phase == .needsFullSyncChoice },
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
        .refreshable {
            if app.isLoggedIn { await app.sync?.sync() }
            await decks.load()
        }
        .task(id: app.collectionVersion) { await decks.load() }
    }

    static let packageTypes: [UTType] = [
        UTType(importedAs: "net.ankiweb.apkg"),
        UTType(importedAs: "net.ankiweb.colpkg"),
    ]
}

private struct DueCount: View {
    var count: Int
    var color: Color

    var body: some View {
        Text("\(count)")
            .font(TypeScale.caption.monospacedDigit())
            .foregroundStyle(count == 0 ? Color.secondary.opacity(0.4) : color)
            .frame(minWidth: 28, alignment: .trailing)
    }
}
