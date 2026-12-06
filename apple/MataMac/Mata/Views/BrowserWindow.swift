import SwiftUI
import MataUI

/// Card browser: smart FTS5 + Anki search syntax, sortable table, double-click to edit,
/// delete, change deck, and forget/reset.
struct BrowserWindow: View {
    @Environment(AppModel.self) private var model
    @State private var rows: [BrowserRow] = []
    @State private var totalCount = 0
    @State private var selection = Set<CardID>()
    @State private var sortOrder = [KeyPathComparator(\BrowserRow.sortField)]
    @State private var editing: EditedNote?
    @State private var pendingDeleteNoteIDs: [NoteID] = []
    @State private var error: String?
    @State private var isSearching = false

    var body: some View {
        @Bindable var model = model
        Table(rows, selection: $selection, sortOrder: $sortOrder) {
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
            TableColumn("Tags") { Text($0.tags.joined(separator: " ")) }
        }
        .contextMenu(forSelectionType: CardID.self) { ids in
            let chosen = rows.filter { ids.contains($0.id) }
            Button("Edit Note") { edit(ids) }.disabled(ids.count != 1)
            Divider()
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
            Divider()
            Button(
                uniqueNoteIDs(for: ids).count > 1 ? "Delete Notes" : "Delete Note",
                role: .destructive
            ) {
                pendingDeleteNoteIDs = uniqueNoteIDs(for: ids)
            }
            .disabled(ids.isEmpty)
        } primaryAction: { ids in
            edit(ids)
        }
        .onDeleteCommand {
            let noteIDs = uniqueNoteIDs(for: selection)
            if !noteIDs.isEmpty {
                pendingDeleteNoteIDs = noteIDs
            }
        }
        .onChange(of: sortOrder) { _, order in rows.sort(using: order) }
        .searchable(text: $model.browserQuery, prompt: "Search text or deck:Japanese is:due")
        .onSubmit(of: .search) { Task { await search() } }
        .overlay {
            if let error {
                ContentUnavailableView("Search failed", systemImage: "magnifyingglass", description: Text(error))
            } else if rows.isEmpty && !isSearching {
                ContentUnavailableView.search(text: model.browserQuery)
            }
        }
        .navigationSubtitle("\(totalCount) \(totalCount == 1 ? "card" : "cards")")
        .sheet(item: $editing) { item in
            NoteEditorSheet(noteID: item.id) { Task { await search() } }
                .environment(model)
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
        .frame(minWidth: 720, minHeight: 400)
        // `guiBrowse` and menu searches bump the generation to re-run the query.
        .task(id: model.browserSearchGeneration) { await search() }
    }

    private func search() async {
        guard let client = model.client else { return }
        isSearching = true
        defer { isSearching = false }
        do {
            let trimmed = model.browserQuery.trimmingCharacters(in: .whitespacesAndNewlines)
            let page = try await client.browseCards(
                query: model.browserQuery,
                mode: .smart,
                sort: trimmed.isEmpty ? .sortField : .relevance,
                order: .ascending,
                offset: 0,
                limit: nil
            )
            var found = page.rows
            if trimmed.isEmpty {
                found.sort(using: sortOrder)
            }
            rows = found
            totalCount = page.totalCount
            selection = selection.intersection(found.map(\.id))
            error = nil
        } catch {
            rows = []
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
        // A state can move a card out of the query (is:suspended, flag:1).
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

    private func edit(_ ids: Set<CardID>) {
        guard ids.count == 1, let id = ids.first, let row = rows.first(where: { $0.id == id }) else { return }
        editing = EditedNote(id: row.noteID)
    }
}
