import AppKit
import SwiftUI
import MataUI

/// 3-pane card/note browser: filter sidebar (saved searches, states, flags, decks, note
/// types, tags), sortable Cards/Notes table with full batch ops, and a collapsible right
/// inspector with auto-save Edit, live Card Preview, and Card Info (`revlog`).
struct BrowserWindow: View {
    @Environment(AppModel.self) private var model
    @State private var displayMode: BrowserDisplayMode = .cards
    @State private var rows: [BrowserRow] = []
    @State private var noteRows: [NoteBrowserRow] = []
    @State private var totalCount = 0
    @State private var cardSelection = Set<CardID>()
    @State private var noteSelection = Set<NoteID>()
    @State private var sortOrder = [KeyPathComparator(\BrowserRow.sortField)]
    @State private var noteSortOrder = [KeyPathComparator(\NoteBrowserRow.sortField)]

    @State private var showInspector = true
    @State private var tags: [String] = []
    @State private var savedSearches: [SavedSearch] = SavedSearchesStore.load()
    @State private var showingSaveSearch = false
    @State private var newSavedSearchName = ""

    @State private var pendingDeleteNoteIDs: [NoteID] = []
    @State private var batchTagsSheet: BatchTagsContext?
    @State private var findReplaceNoteIDs: [NoteID]?
    @State private var changeNotetypeNoteIDs: [NoteID]?
    @State private var repositionCardIDs: [CardID]?

    @State private var error: String?
    @State private var isSearching = false
    @State private var debounceTask: Task<Void, Never>?

    private var activeInspectorTarget: (noteID: NoteID, cardID: CardID?)? {
        switch displayMode {
        case .cards:
            guard cardSelection.count == 1,
                  let cid = cardSelection.first,
                  let row = rows.first(where: { $0.id == cid })
            else { return nil }
            return (row.noteID, row.id)
        case .notes:
            guard noteSelection.count == 1,
                  let nid = noteSelection.first
            else { return nil }
            return (nid, nil)
        }
    }

    private var selectedNoteIDs: [NoteID] {
        switch displayMode {
        case .cards: uniqueNoteIDs(for: cardSelection)
        case .notes: noteSelection.sorted()
        }
    }

    private var querySuggestions: [String] {
        BrowserQueryBuilder.suggestions(
            for: model.browserQuery,
            decks: model.decks,
            tags: tags,
            notetypes: model.notetypes
        )
    }

    private var allFieldNames: [String] {
        Array(Set(model.notetypes.flatMap(\.fields))).sorted()
    }

    var body: some View {
        @Bindable var model = model
        NavigationSplitView {
            sidebar
                .navigationSplitViewColumnWidth(min: 190, ideal: 220, max: 300)
        } detail: {
            centerTable
                .inspector(isPresented: $showInspector) {
                    inspectorPane
                        .inspectorColumnWidth(min: 300, ideal: 360, max: 520)
                }
        }
        .searchable(text: $model.browserQuery, prompt: "Search text or deck:Japanese is:due")
        .searchSuggestions {
            ForEach(querySuggestions, id: \.self) { suggestion in
                Text(suggestion).searchCompletion(suggestion)
            }
        }
        .onSubmit(of: .search) { Task { await search() } }
        .onChange(of: model.browserQuery) { _, _ in scheduleSearch() }
        .onChange(of: displayMode) { _, _ in Task { await search() } }
        .navigationSubtitle(
            "\(totalCount) \(displayMode == .cards ? (totalCount == 1 ? "card" : "cards") : (totalCount == 1 ? "note" : "notes"))"
        )
        .toolbar {
            ToolbarItem(placement: .principal) {
                Picker("Mode", selection: $displayMode) {
                    ForEach(BrowserDisplayMode.allCases) { mode in
                        Text(mode.rawValue).tag(mode)
                    }
                }
                .pickerStyle(.segmented)
                .frame(width: 150)
            }
            ToolbarItemGroup(placement: .primaryAction) {
                if !model.browserQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Button("Save Search", systemImage: "bookmark") {
                        newSavedSearchName = model.browserQuery
                        showingSaveSearch = true
                    }
                    .help("Save current search query")
                }
                Menu {
                    if displayMode == .cards && !cardSelection.isEmpty {
                        Menu("Change Deck") {
                            ForEach(model.decks) { deck in
                                Button(deck.displayName) {
                                    Task { await changeDeck(cardSelection, to: deck.id) }
                                }
                            }
                        }
                        CardStateMenuItems(rows: rows.filter { cardSelection.contains($0.id) }) { action in
                            Task { await apply(action, to: cardSelection) }
                        }
                        Button("Forget (Reset to New)") {
                            Task { await forget(cardSelection) }
                        }
                        Button("Reposition New Cards…") {
                            repositionCardIDs = cardSelection.sorted()
                        }
                        Divider()
                    }
                    Button("Add Tags…") {
                        batchTagsSheet = BatchTagsContext(noteIDs: selectedNoteIDs, mode: .add)
                    }
                    .disabled(selectedNoteIDs.isEmpty)
                    Button("Remove Tags…") {
                        batchTagsSheet = BatchTagsContext(noteIDs: selectedNoteIDs, mode: .remove)
                    }
                    .disabled(selectedNoteIDs.isEmpty)
                    Button("Find and Replace…") {
                        findReplaceNoteIDs = selectedNoteIDs
                    }
                    .disabled(selectedNoteIDs.isEmpty)
                    Button("Change Note Type…") {
                        changeNotetypeNoteIDs = selectedNoteIDs
                    }
                    .disabled(selectedNoteIDs.isEmpty)
                    Divider()
                    Button(
                        selectedNoteIDs.count > 1 ? "Delete Notes" : "Delete Note",
                        role: .destructive
                    ) {
                        pendingDeleteNoteIDs = selectedNoteIDs
                    }
                    .disabled(selectedNoteIDs.isEmpty)
                } label: {
                    Label("Actions", systemImage: "ellipsis.circle")
                }
                .disabled(selectedNoteIDs.isEmpty)

                Button {
                    showInspector.toggle()
                } label: {
                    Label("Inspector", systemImage: "sidebar.right")
                }
                .help("Toggle Inspector")
            }
        }
        .alert("Save Search", isPresented: $showingSaveSearch) {
            TextField("Name", text: $newSavedSearchName)
            Button("Save") {
                let name = newSavedSearchName.trimmingCharacters(in: .whitespacesAndNewlines)
                let query = model.browserQuery.trimmingCharacters(in: .whitespacesAndNewlines)
                if !name.isEmpty, !query.isEmpty {
                    savedSearches.append(SavedSearch(name: name, query: query))
                    SavedSearchesStore.save(savedSearches)
                }
            }
            Button("Cancel", role: .cancel) {}
        }
        .alert(
            pendingDeleteNoteIDs.count > 1
                ? "Delete \(pendingDeleteNoteIDs.count) Notes?"
                : "Delete Note?",
            isPresented: Binding(
                get: { !pendingDeleteNoteIDs.isEmpty },
                set: { if !$0 { pendingDeleteNoteIDs = [] } }
            )
        ) {
            Button("Delete", role: .destructive) {
                let ids = pendingDeleteNoteIDs
                pendingDeleteNoteIDs = []
                Task { await deleteNotes(ids) }
            }
            Button("Cancel", role: .cancel) { pendingDeleteNoteIDs = [] }
        } message: {
            Text("The selected notes and their cards will be moved to Recently Deleted.")
        }
        .sheet(item: $batchTagsSheet) { ctx in
            if let client = model.client {
                BatchTagsSheet(noteIDs: ctx.noteIDs, mode: ctx.mode, client: client) {
                    Task {
                        await loadTags()
                        await search()
                    }
                }
            }
        }
        .sheet(isPresented: Binding(
            get: { findReplaceNoteIDs != nil },
            set: { if !$0 { findReplaceNoteIDs = nil } }
        )) {
            if let client = model.client, let ids = findReplaceNoteIDs {
                FindReplaceSheet(noteIDs: ids, fieldNames: allFieldNames, client: client) {
                    Task { await search() }
                }
            }
        }
        .sheet(isPresented: Binding(
            get: { changeNotetypeNoteIDs != nil },
            set: { if !$0 { changeNotetypeNoteIDs = nil } }
        )) {
            if let client = model.client as? any MataLayerClient, let ids = changeNotetypeNoteIDs {
                ChangeNotetypeSheet(noteIDs: ids, client: client) {
                    Task {
                        await loadTags()
                        await search()
                    }
                }
            }
        }
        .sheet(isPresented: Binding(
            get: { repositionCardIDs != nil },
            set: { if !$0 { repositionCardIDs = nil } }
        )) {
            if let client = model.client, let ids = repositionCardIDs {
                RepositionCardsSheet(cardIDs: ids, client: client) {
                    Task { await search() }
                }
            }
        }
        .frame(minWidth: 920, minHeight: 500)
        // `guiBrowse` and menu searches bump the generation to re-run the query.
        .task(id: model.browserSearchGeneration) {
            await loadTags()
            await search()
        }
    }

    @ViewBuilder
    private var sidebar: some View {
        List {
            Section {
                sidebarButton("All Cards", systemImage: "rectangle.stack") {
                    model.browserQuery = ""
                    Task { await search() }
                }
                ForEach(BrowserQueryBuilder.stateFilters, id: \.term) { item in
                    sidebarButton(item.label, systemImage: item.icon) {
                        applySidebarTerm(item.term)
                    }
                }
            } header: {
                Text("Filter")
            }

            if !savedSearches.isEmpty {
                Section("Saved Searches") {
                    ForEach(savedSearches) { saved in
                        sidebarButton(saved.name, systemImage: "bookmark") {
                            model.browserQuery = saved.query
                            Task { await search() }
                        }
                        .contextMenu {
                            Button("Delete", role: .destructive) {
                                savedSearches.removeAll { $0.id == saved.id }
                                SavedSearchesStore.save(savedSearches)
                            }
                        }
                    }
                }
            }

            Section("Flags") {
                ForEach(CardFlag.flags) { flag in
                    sidebarButton(flag.label, systemImage: "flag.fill") {
                        applySidebarTerm(BrowserQueryBuilder.flagTerm(flag))
                    }
                }
            }

            if !model.decks.isEmpty {
                Section("Decks") {
                    ForEach(model.decks) { deck in
                        sidebarButton(deck.displayName, systemImage: "folder") {
                            applySidebarTerm(BrowserQueryBuilder.deckTerm(deck.name))
                        }
                    }
                }
            }

            if !model.notetypes.isEmpty {
                Section("Note Types") {
                    ForEach(model.notetypes) { nt in
                        sidebarButton(nt.name, systemImage: "doc.text") {
                            applySidebarTerm(BrowserQueryBuilder.notetypeTerm(nt.name))
                        }
                    }
                }
            }

            if !tags.isEmpty {
                Section("Tags") {
                    ForEach(tags, id: \.self) { tag in
                        sidebarButton(tag, systemImage: "tag") {
                            applySidebarTerm(BrowserQueryBuilder.tagTerm(tag))
                        }
                    }
                }
            }
        }
        .listStyle(.sidebar)
    }

    private func sidebarButton(_ title: String, systemImage: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Label(title, systemImage: systemImage)
                .lineLimit(1)
        }
        .buttonStyle(.plain)
    }

    private func applySidebarTerm(_ term: String) {
        let flags = NSEvent.modifierFlags
        let negate = flags.contains(.option)
        let append = flags.contains(.command)
        model.browserQuery = BrowserQueryBuilder.apply(
            term: term,
            to: model.browserQuery,
            negate: negate,
            append: append
        )
        Task { await search() }
    }

    @ViewBuilder
    private var centerTable: some View {
        Group {
            switch displayMode {
            case .cards:
                cardsTable
            case .notes:
                notesTable
            }
        }
        .overlay {
            if let error {
                ContentUnavailableView("Search failed", systemImage: "magnifyingglass", description: Text(error))
            } else if !isSearching && ((displayMode == .cards && rows.isEmpty) || (displayMode == .notes && noteRows.isEmpty)) {
                ContentUnavailableView.search(text: model.browserQuery)
            }
        }
    }

    private var cardsTable: some View {
        Table(rows, selection: $cardSelection, sortOrder: $sortOrder) {
            TableColumn("Sort Field", value: \.sortField) { row in
                HStack(spacing: 6) {
                    Text(row.sortField)
                    CardStateBadge(flag: row.flag, visibility: row.visibility)
                }
            }
            TableColumn("Deck", value: \.deckName) { Text(DeckSummary.displayName($0.deckName)) }
            TableColumn("Note Type", value: \.notetypeName)
            TableColumn("Due", value: \.due) { Text($0.dueDisplayText).monospacedDigit() }
            TableColumn("Interval", value: \.interval) { Text($0.intervalDisplayText).monospacedDigit() }
            TableColumn("Lapses", value: \.lapses) { Text("\($0.lapses)").monospacedDigit() }
            TableColumn("Tags") { Text($0.tags.joined(separator: " ")) }
        }
        .contextMenu(forSelectionType: CardID.self) { ids in
            let chosen = rows.filter { ids.contains($0.id) }
            let nids = uniqueNoteIDs(for: ids)
            Menu("Change Deck") {
                ForEach(model.decks) { deck in
                    Button(deck.displayName) {
                        Task { await changeDeck(ids, to: deck.id) }
                    }
                }
            }
            .disabled(ids.isEmpty || model.decks.isEmpty)
            CardStateMenuItems(rows: chosen) { action in
                Task { await apply(action, to: ids) }
            }
            Button("Forget (Reset to New)") {
                Task { await forget(ids) }
            }
            .disabled(ids.isEmpty)
            Button("Reposition New Cards…") {
                repositionCardIDs = ids.sorted()
            }
            .disabled(ids.isEmpty)
            Divider()
            Button("Add Tags…") {
                batchTagsSheet = BatchTagsContext(noteIDs: nids, mode: .add)
            }
            .disabled(nids.isEmpty)
            Button("Remove Tags…") {
                batchTagsSheet = BatchTagsContext(noteIDs: nids, mode: .remove)
            }
            .disabled(nids.isEmpty)
            Button("Find and Replace…") {
                findReplaceNoteIDs = nids
            }
            .disabled(nids.isEmpty)
            Button("Change Note Type…") {
                changeNotetypeNoteIDs = nids
            }
            .disabled(nids.isEmpty)
            Divider()
            Button(nids.count > 1 ? "Delete Notes" : "Delete Note", role: .destructive) {
                pendingDeleteNoteIDs = nids
            }
            .disabled(nids.isEmpty)
        } primaryAction: { ids in
            cardSelection = ids
            showInspector = true
        }
        .onDeleteCommand {
            let nids = uniqueNoteIDs(for: cardSelection)
            if !nids.isEmpty { pendingDeleteNoteIDs = nids }
        }
        .onChange(of: sortOrder) { _, order in rows.sort(using: order) }
    }

    private var notesTable: some View {
        Table(noteRows, selection: $noteSelection, sortOrder: $noteSortOrder) {
            TableColumn("Sort Field", value: \.sortField)
            TableColumn("Note Type", value: \.notetypeName)
            TableColumn("Cards", value: \.cardCount) { Text("\($0.cardCount)").monospacedDigit() }
            TableColumn("Decks") { Text($0.deckNames.map(DeckSummary.displayName).joined(separator: ", ")) }
            TableColumn("Tags") { Text($0.tags.joined(separator: " ")) }
        }
        .contextMenu(forSelectionType: NoteID.self) { ids in
            let nids = ids.sorted()
            Button("Add Tags…") {
                batchTagsSheet = BatchTagsContext(noteIDs: nids, mode: .add)
            }
            .disabled(nids.isEmpty)
            Button("Remove Tags…") {
                batchTagsSheet = BatchTagsContext(noteIDs: nids, mode: .remove)
            }
            .disabled(nids.isEmpty)
            Button("Find and Replace…") {
                findReplaceNoteIDs = nids
            }
            .disabled(nids.isEmpty)
            Button("Change Note Type…") {
                changeNotetypeNoteIDs = nids
            }
            .disabled(nids.isEmpty)
            Divider()
            Button(nids.count > 1 ? "Delete Notes" : "Delete Note", role: .destructive) {
                pendingDeleteNoteIDs = nids
            }
            .disabled(nids.isEmpty)
        } primaryAction: { ids in
            noteSelection = ids
            showInspector = true
        }
        .onDeleteCommand {
            let nids = noteSelection.sorted()
            if !nids.isEmpty { pendingDeleteNoteIDs = nids }
        }
        .onChange(of: noteSortOrder) { _, order in noteRows.sort(using: order) }
    }

    @ViewBuilder
    private var inspectorPane: some View {
        if let client = model.client, let target = activeInspectorTarget {
            CardInspectorView(
                noteID: target.noteID,
                cardID: target.cardID,
                client: client,
                registry: model.rendering?.registry ?? CardRendererRegistry(),
                onChanged: {
                    Task {
                        await loadTags()
                        await search()
                    }
                },
                onDeleted: {
                    Task {
                        await model.refresh()
                        await search()
                    }
                }
            )
            .id("\(target.noteID)-\(target.cardID ?? -1)")
        } else {
            ContentUnavailableView(
                selectedNoteIDs.count > 1 ? "\(selectedNoteIDs.count) Notes Selected" : "No Selection",
                systemImage: "sidebar.right",
                description: Text(
                    selectedNoteIDs.count > 1
                        ? "Use the Actions menu or right-click to run batch operations."
                        : "Select a card or note to edit, preview, or inspect its history."
                )
            )
        }
    }

    private func loadTags() async {
        guard let client = model.client else { return }
        tags = (try? await client.tags()) ?? []
    }

    private func scheduleSearch() {
        debounceTask?.cancel()
        debounceTask = Task {
            try? await Task.sleep(nanoseconds: 180_000_000)
            guard !Task.isCancelled else { return }
            await search()
        }
    }

    private func search() async {
        debounceTask?.cancel()
        guard let client = model.client else { return }
        isSearching = true
        defer { isSearching = false }
        let trimmed = model.browserQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        let defaultSort: BrowserSortField = trimmed.isEmpty ? .sortField : .relevance
        do {
            switch displayMode {
            case .cards:
                let page = try await client.browseCards(
                    query: model.browserQuery,
                    mode: .smart,
                    sort: defaultSort,
                    order: .ascending,
                    offset: 0,
                    limit: nil
                )
                var found = page.rows
                if trimmed.isEmpty { found.sort(using: sortOrder) }
                rows = found
                noteRows = []
                totalCount = page.totalCount
                cardSelection = cardSelection.intersection(found.map(\.id))
            case .notes:
                let page = try await client.browseNotes(
                    query: model.browserQuery,
                    mode: .smart,
                    sort: defaultSort,
                    order: .ascending,
                    offset: 0,
                    limit: nil
                )
                var found = page.rows
                if trimmed.isEmpty { found.sort(using: noteSortOrder) }
                noteRows = found
                rows = []
                totalCount = page.totalCount
                noteSelection = noteSelection.intersection(found.map(\.id))
            }
            error = nil
        } catch {
            rows = []
            noteRows = []
            totalCount = 0
            self.error = String(describing: error)
        }
    }

    private func apply(_ action: CardStateAction, to ids: Set<CardID>) async {
        guard let client = model.client else { return }
        do {
            _ = try await client.apply(action, to: ids.sorted())
        } catch {
            self.error = String(describing: error)
            return
        }
        await search()
    }

    private func changeDeck(_ ids: Set<CardID>, to deckID: DeckID) async {
        guard let client = model.client else { return }
        do {
            _ = try await client.changeDeck(cardIDs: ids.sorted(), to: deckID)
        } catch {
            self.error = String(describing: error)
            return
        }
        await model.refresh()
        await search()
    }

    private func forget(_ ids: Set<CardID>) async {
        guard let client = model.client else { return }
        do {
            _ = try await client.forgetCards(ids.sorted(), restoreOriginalPosition: false)
        } catch {
            self.error = String(describing: error)
            return
        }
        await model.refresh()
        await search()
    }

    private func deleteNotes(_ noteIDs: [NoteID]) async {
        guard let client = model.client else { return }
        do {
            _ = try await client.deleteNotes(noteIDs)
        } catch {
            self.error = String(describing: error)
            return
        }
        await model.refresh()
        await search()
    }

    private func uniqueNoteIDs(for cardIDs: Set<CardID>) -> [NoteID] {
        var seen = Set<NoteID>()
        return rows.compactMap { row in
            guard cardIDs.contains(row.id), seen.insert(row.noteID).inserted else { return nil }
            return row.noteID
        }
    }
}

private struct BatchTagsContext: Identifiable {
    let id = UUID()
    let noteIDs: [NoteID]
    let mode: BatchTagsSheet.Mode
}
