import SwiftUI
import MataUI

/// Card browser: Anki search syntax, sortable table, double-click to edit.
struct BrowserWindow: View {
    @Environment(AppModel.self) private var model
    @State private var rows: [BrowserRow] = []
    @State private var selection = Set<CardID>()
    @State private var sortOrder = [KeyPathComparator(\BrowserRow.sortField)]
    @State private var editing: EditedNote?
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
            TableColumn("Due", value: \.due) { Text("\($0.due)").monospacedDigit() }
            TableColumn("Interval", value: \.interval) { Text(intervalText($0.interval)).monospacedDigit() }
            TableColumn("Tags") { Text($0.tags.joined(separator: " ")) }
        }
        .contextMenu(forSelectionType: CardID.self) { ids in
            Button("Edit Note") { edit(ids) }.disabled(ids.count != 1)
            Divider()
            CardStateMenuItems(rows: rows.filter { ids.contains($0.id) }) { action in
                Task { await apply(action, to: ids) }
            }
        } primaryAction: { ids in
            edit(ids)
        }
        .onChange(of: sortOrder) { _, order in rows.sort(using: order) }
        .searchable(text: $model.browserQuery, prompt: "deck:Japanese tag:N3 is:due")
        .onSubmit(of: .search) { Task { await search() } }
        .overlay {
            if let error {
                ContentUnavailableView("Search failed", systemImage: "magnifyingglass", description: Text(error))
            } else if rows.isEmpty && !isSearching {
                ContentUnavailableView.search(text: model.browserQuery)
            }
        }
        .navigationSubtitle("\(rows.count) cards")
        .sheet(item: $editing) { item in
            NoteEditorSheet(noteID: item.id) { Task { await search() } }
                .environment(model)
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
            let ids = try await client.findCards(query: model.browserQuery)
            var found = try await client.browserRows(for: ids)
            found.sort(using: sortOrder)
            rows = found
            selection = selection.intersection(found.map(\.id))
            error = nil
        } catch {
            rows = []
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

    private func edit(_ ids: Set<CardID>) {
        guard ids.count == 1, let id = ids.first, let row = rows.first(where: { $0.id == id }) else { return }
        editing = EditedNote(id: row.noteID)
    }

    private func intervalText(_ days: Int64) -> String {
        days <= 0 ? "—" : "\(days)d"
    }
}
