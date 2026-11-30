import SwiftUI

/// A note's earlier versions; each opens a comparison with the note as it is now.
public struct NoteHistoryView: View {
    @State private var model: NoteHistoryModel
    private let onRestore: () -> Void
    @Environment(\.mataTheme) private var theme

    public init(model: NoteHistoryModel, onRestore: @escaping () -> Void = {}) {
        self._model = State(initialValue: model)
        self.onRestore = onRestore
    }

    public var body: some View {
        List {
            if let error = model.lastError {
                Text(error).foregroundStyle(.red)
            }
            ForEach(model.revisions) { revision in
                NavigationLink {
                    RevisionComparisonView(model: model, revision: revision, onRestore: onRestore)
                } label: {
                    VStack(alignment: .leading, spacing: Spacing.xs) {
                        Text(AnkiFieldText.plainText(revision.fields.first ?? "")).lineLimit(1)
                        Text(revision.modified, format: .dateTime.year().month().day().hour().minute())
                            .font(TypeScale.caption)
                            .foregroundStyle(theme.palette.secondaryText)
                    }
                }
                .accessibilityIdentifier("history.revision.\(revision.id)")
            }
        }
        .overlay {
            if model.revisions.isEmpty && !model.isLoading && model.lastError == nil {
                ContentUnavailableView(
                    "No earlier versions", systemImage: "clock.arrow.circlepath",
                    description: Text("Each edit keeps the version it replaces here.")
                )
            }
        }
        .navigationTitle("History")
        .task { await model.load() }
    }
}

/// One earlier version against the current note, field by field.
struct RevisionComparisonView: View {
    let model: NoteHistoryModel
    let revision: NoteRevision
    let onRestore: () -> Void
    @State private var confirming = false
    @Environment(\.dismiss) private var dismiss
    @Environment(\.mataTheme) private var theme

    var body: some View {
        let diffs = model.diff(revision)
        Form {
            Section {
                Text(revision.modified, format: .dateTime.year().month().day().hour().minute())
                if revision.tags != model.current?.tags {
                    LabeledContent("Tags then", value: revision.tags.joined(separator: " "))
                }
            } footer: {
                Text("Struck-through text is what this version had; highlighted text is what the note has now.")
            }
            ForEach(diffs) { diff in
                Section(diff.name) {
                    DiffText(diff: diff)
                        .foregroundStyle(diff.changed ? theme.palette.text : theme.palette.secondaryText)
                }
            }
            if let error = model.lastError {
                Section { Text(error).foregroundStyle(.red) }
            }
        }
        .formStyle(.grouped)
        .navigationTitle("Earlier Version")
        .toolbar {
            ToolbarItem(placement: .confirmationAction) {
                Button("Restore") { confirming = true }
                    .disabled(!model.differs(revision))
                    .accessibilityIdentifier("history.restore")
            }
        }
        .confirmationDialog("Restore this version?", isPresented: $confirming) {
            Button("Restore") {
                Task {
                    if await model.restore(revision) {
                        onRestore()
                        dismiss()
                    }
                }
            }
        } message: {
            Text("The note's current content stays in its history.")
        }
    }
}

/// A field's word diff as one run of styled text.
struct DiffText: View {
    let diff: FieldDiff

    var body: some View {
        if diff.runs.isEmpty {
            Text("Empty").italic()
        } else {
            diff.runs.reduce(Text("")) { text, run in
                switch run {
                case .same(let s):
                    text + Text(s)
                case .removed(let s):
                    text + Text(s).strikethrough().foregroundColor(.red)
                case .added(let s):
                    text + Text(s).foregroundColor(.green).bold()
                }
            }
            .textSelection(.enabled)
        }
    }
}

/// Deleted notes with their last content; each can come back into a chosen deck.
public struct DeletedNotesView: View {
    @State private var model: DeletedNotesModel
    @State private var restoring: NoteRevision?
    @State private var deckID: DeckID?
    private let onRestore: () -> Void
    @Environment(\.mataTheme) private var theme

    public init(model: DeletedNotesModel, onRestore: @escaping () -> Void = {}) {
        self._model = State(initialValue: model)
        self.onRestore = onRestore
    }

    public var body: some View {
        List {
            if let error = model.lastError {
                Text(error).foregroundStyle(.red)
            }
            ForEach(model.notes) { note in
                HStack {
                    VStack(alignment: .leading, spacing: Spacing.xs) {
                        Text(model.preview(note)).lineLimit(1)
                        Text("\(model.notetypeName(note)) · \(note.modified.formatted(.relative(presentation: .named)))")
                            .font(TypeScale.caption)
                            .foregroundStyle(theme.palette.secondaryText)
                    }
                    Spacer()
                    Button("Restore") {
                        deckID = model.decks.first?.id
                        restoring = note
                    }
                    .disabled(!model.canUndelete(note))
                    .accessibilityIdentifier("deleted.restore.\(note.id)")
                }
            }
        }
        .overlay {
            if model.notes.isEmpty && model.lastError == nil {
                ContentUnavailableView("No deleted notes", systemImage: "trash")
            }
        }
        .navigationTitle("Recently Deleted")
        .task { await model.load() }
        .sheet(item: $restoring) { note in
            NavigationStack {
                Form {
                    Section {
                        Text(model.preview(note))
                        Picker("Deck", selection: $deckID) {
                            ForEach(model.decks) { Text($0.name).tag(Optional($0.id)) }
                        }
                        .accessibilityIdentifier("deleted.deck")
                    } footer: {
                        Text("The note comes back as a new note with new cards; its review history stays with the deleted cards.")
                    }
                }
                .formStyle(.grouped)
                .navigationTitle("Restore Note")
                .inlineNavigationTitle()
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Cancel") { restoring = nil }
                    }
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Restore") {
                            guard let deckID else { return }
                            Task {
                                if await model.undelete(note, into: deckID) != nil { onRestore() }
                                restoring = nil
                            }
                        }
                        .disabled(deckID == nil)
                        .accessibilityIdentifier("deleted.confirm")
                    }
                }
            }
        }
    }
}

/// Settings row: how long this device keeps earlier and deleted note versions.
public struct HistoryRetentionPicker: View {
    let layer: LayerModel
    let client: any MataLayerClient

    public init(layer: LayerModel, client: any MataLayerClient) {
        self.layer = layer
        self.client = client
    }

    public var body: some View {
        Picker("Keep note history", selection: Binding(
            get: { layer.retention },
            set: { choice in Task { await layer.setRetention(choice, client: client) } }
        )) {
            ForEach(Self.choices(including: layer.retention), id: \.self) { Text($0.label).tag($0) }
        }
        .accessibilityIdentifier("settings.historyRetention")
        if let problem = layer.problem {
            Text(problem).font(.footnote).foregroundStyle(.red)
        }
    }

    /// A day count set elsewhere stays selectable.
    static func choices(including current: HistoryRetention) -> [HistoryRetention] {
        HistoryRetention.choices.contains(current) ? HistoryRetention.choices : HistoryRetention.choices + [current]
    }
}
