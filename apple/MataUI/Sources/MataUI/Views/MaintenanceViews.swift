import SwiftUI

/// Tools ▸ Empty Cards: every card whose template the note no longer fills, removed in
/// one go. Notes whose cards are all empty keep their first card unless told otherwise.
public struct EmptyCardsView: View {
    @State private var model: EmptyCardsModel
    @State private var confirming = false
    private let onChange: () -> Void
    @Environment(\.mataTheme) private var theme

    public init(model: EmptyCardsModel, onChange: @escaping () -> Void = {}) {
        self._model = State(initialValue: model)
        self.onChange = onChange
    }

    public var body: some View {
        List {
            if let error = model.lastError {
                Text(error).foregroundStyle(.red).accessibilityIdentifier("emptyCards.error")
            }
            if let result = model.lastResult {
                Text(result)
                    .font(TypeScale.caption)
                    .foregroundStyle(theme.palette.secondaryText)
                    .accessibilityIdentifier("emptyCards.result")
            }
            if !model.notes.isEmpty {
                Section {
                    Toggle("Keep notes with no valid cards", isOn: $model.keepNotes)
                        .accessibilityIdentifier("emptyCards.keepNotes")
                } footer: {
                    Text("A note whose cards are all empty keeps its first card; turn this off to delete such notes too.")
                }
                Section {
                    ForEach(model.notes) { note in
                        VStack(alignment: .leading, spacing: Spacing.xs) {
                            Text(AnkiFieldText.plainText(note.sortField)).lineLimit(1)
                            Text("\(note.notetypeName) · \(note.cardNames.joined(separator: ", "))")
                                .font(TypeScale.caption)
                                .foregroundStyle(note.willDeleteNote ? .orange : theme.palette.secondaryText)
                        }
                        .accessibilityElement(children: .combine)
                        .accessibilityIdentifier("emptyCards.row.\(note.noteID)")
                    }
                } header: {
                    Text("\(model.notes.reduce(0) { $0 + $1.cardIDs.count }) empty cards on \(model.notes.count) notes")
                }
            }
        }
        .overlay {
            if model.loaded && model.notes.isEmpty && model.lastError == nil {
                ContentUnavailableView("No empty cards", systemImage: "checkmark.rectangle.stack")
            }
        }
        .navigationTitle("Empty Cards")
        .toolbar {
            ToolbarItem {
                Button("Delete") { confirming = true }
                    .disabled(model.cardsToRemove == 0)
                    .accessibilityIdentifier("emptyCards.delete")
            }
        }
        .task { await model.load() }
        .confirmationDialog(
            "Delete \(model.cardsToRemove) empty cards?",
            isPresented: $confirming,
            titleVisibility: .visible
        ) {
            Button(model.notesToRemove > 0 ? "Delete Cards and \(model.notesToRemove) Notes" : "Delete Cards", role: .destructive) {
                Task { if await model.remove() { onChange() } }
            }
            .accessibilityIdentifier("emptyCards.confirmDelete")
        } message: {
            Text("Their review history goes with them.")
        }
    }
}

/// Find Duplicates: notes of one notetype whose chosen field matches once folded. Tag
/// them all `duplicate`, or keep one note per group and delete the rest.
public struct DuplicatesView: View {
    @State private var model: DuplicatesModel
    @State private var keeping: DuplicateNote?
    private let onChange: () -> Void
    @Environment(\.mataTheme) private var theme

    public init(model: DuplicatesModel, onChange: @escaping () -> Void = {}) {
        self._model = State(initialValue: model)
        self.onChange = onChange
    }

    public var body: some View {
        List {
            Section {
                Picker("Note Type", selection: Binding(get: { model.notetypeID }, set: { model.selectNotetype($0) })) {
                    ForEach(model.notetypes) { Text($0.name).tag(Optional($0.id)) }
                }
                .accessibilityIdentifier("duplicates.notetype")
                Picker("Field", selection: $model.fieldID) {
                    ForEach(model.fields, id: \.id) { Text($0.name).tag(Optional($0.id)) }
                }
                .accessibilityIdentifier("duplicates.field")
                Button("Find Duplicates") { Task { await model.search() } }
                    .disabled(model.fieldID == nil)
                    .accessibilityIdentifier("duplicates.search")
            } footer: {
                Text("Compares the field ignoring case, accents, and formatting.")
            }
            if let error = model.lastError {
                Text(error).foregroundStyle(.red).accessibilityIdentifier("duplicates.error")
            }
            if let result = model.lastResult {
                Text(result)
                    .font(TypeScale.caption)
                    .foregroundStyle(theme.palette.secondaryText)
                    .accessibilityIdentifier("duplicates.result")
            }
            if model.searched && model.groups.isEmpty {
                Text("No duplicates").foregroundStyle(theme.palette.secondaryText)
                    .accessibilityIdentifier("duplicates.none")
            }
            ForEach(Array(model.groups.enumerated()), id: \.offset) { index, group in
                Section("\(group.first?.preview ?? "") · \(group.count) notes") {
                    ForEach(group) { note in
                        HStack {
                            VStack(alignment: .leading, spacing: Spacing.xs) {
                                Text(note.preview).lineLimit(1)
                                if !note.tags.isEmpty {
                                    Text(note.tags.joined(separator: " "))
                                        .font(TypeScale.caption)
                                        .foregroundStyle(theme.palette.secondaryText)
                                }
                            }
                            Spacer()
                            Button("Keep") { keeping = note }
                                .accessibilityIdentifier("duplicates.keep.\(note.id)")
                        }
                    }
                }
            }
        }
        .navigationTitle("Duplicates")
        .toolbar {
            ToolbarItem {
                Button("Tag Duplicates") {
                    Task { if await model.tagDuplicates() { onChange() } }
                }
                .disabled(model.groups.isEmpty)
                .accessibilityIdentifier("duplicates.tag")
            }
        }
        .task { await model.load() }
        .confirmationDialog(
            "Keep this note and delete the others?",
            isPresented: Binding(get: { keeping != nil }, set: { if !$0 { keeping = nil } }),
            titleVisibility: .visible
        ) {
            Button("Delete Others", role: .destructive) {
                guard let note = keeping else { return }
                Task { if await model.keep(note) { onChange() } }
            }
            .accessibilityIdentifier("duplicates.confirmKeep")
        } message: {
            Text("Deleted notes stay in Recently Deleted.")
        }
    }
}
