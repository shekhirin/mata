import SwiftUI
import MataUI

/// Field-by-field editing state shared by the Add window and the edit sheet.
///
/// Mac stand-in until MataUI's shared note editor lands: plain text fields over the raw
/// field HTML, which is what Anki's editor stores too.
@MainActor
@Observable
final class NoteDraft {
    var notetype: Notetype?
    var values: [String] = []
    var tagsText = ""

    func reset(to notetype: Notetype, values: [String]? = nil, tags: [String] = []) {
        self.notetype = notetype
        self.values = values.map { padded($0, to: notetype.fields.count) } ?? Array(repeating: "", count: notetype.fields.count)
        tagsText = tags.joined(separator: " ")
    }

    /// Anki tags are space-separated and cannot contain spaces.
    var tags: [String] {
        tagsText.split(whereSeparator: \.isWhitespace).map(String.init)
    }

    /// Anki rejects notes whose first field is empty.
    var canSave: Bool {
        guard let first = values.first else { return false }
        return !first.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func padded(_ values: [String], to count: Int) -> [String] {
        Array((values + Array(repeating: "", count: max(0, count - values.count))).prefix(count))
    }
}

struct FieldEditors: View {
    @Bindable var draft: NoteDraft

    var body: some View {
        if let notetype = draft.notetype {
            ForEach(Array(notetype.fields.enumerated()), id: \.offset) { index, name in
                TextField(name, text: binding(index), axis: .vertical)
                    .lineLimit(1...6)
                    .accessibilityIdentifier("field.\(name)")
            }
            TextField("Tags (space-separated)", text: $draft.tagsText)
                .accessibilityIdentifier("field.tags")
        }
    }

    private func binding(_ index: Int) -> Binding<String> {
        Binding(
            get: { index < draft.values.count ? draft.values[index] : "" },
            set: { if index < draft.values.count { draft.values[index] = $0 } }
        )
    }
}

struct NoteEditorSheet: View {
    let noteID: NoteID
    var onSave: () -> Void = {}
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var draft = NoteDraft()
    @State private var original: Note?
    @State private var error: String?
    @State private var links: NoteLinksModel?
    @State private var showingHistory = false

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.m) {
            Text(draft.notetype.map { "Edit \($0.name) note" } ?? "Edit note").font(.headline)
            Form {
                FieldEditors(draft: draft)
                if let links { NoteLinksSection(model: links) }
            }
            .formStyle(.grouped)
            if let error {
                Text(error).foregroundStyle(.red).font(.caption)
            }
            HStack {
                Button("History…", systemImage: "clock.arrow.circlepath") { showingHistory = true }
                    .disabled(model.client == nil)
                    .accessibilityIdentifier("noteEditor.history")
                Spacer()
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button("Save") { Task { await save() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(!draft.canSave)
            }
        }
        .padding(Spacing.m)
        .frame(minWidth: 480, minHeight: 360)
        .task { await load() }
        .sheet(isPresented: $showingHistory) {
            if let client = model.client {
                NavigationStack {
                    NoteHistoryView(model: NoteHistoryModel(noteID: noteID, client: client)) {
                        // The restored version replaces whatever the draft holds.
                        Task { await load() }
                        onSave()
                    }
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) { Button("Close") { showingHistory = false } }
                    }
                }
                .frame(minWidth: 480, minHeight: 420)
            }
        }
    }

    private func load() async {
        guard let client = model.client else { return }
        do {
            let note = try await client.note(id: noteID)
            guard let notetype = model.notetypes.first(where: { $0.id == note.notetypeID }) else {
                error = "Unknown note type \(note.notetypeID)"
                return
            }
            original = note
            draft.reset(to: notetype, values: note.fields, tags: note.tags)
            if links == nil { links = NoteLinksModel(noteID: noteID, client: client) }
        } catch {
            self.error = String(describing: error)
        }
    }

    private func save() async {
        guard let client = model.client, let original, let notetype = draft.notetype else { return }
        do {
            let fields = Dictionary(uniqueKeysWithValues: zip(notetype.fields, draft.values))
            try await client.updateNoteFields(noteID: noteID, fields: fields)
            let newTags = Set(draft.tags)
            let oldTags = Set(original.tags)
            let added = newTags.subtracting(oldTags).sorted()
            let removed = oldTags.subtracting(newTags).sorted()
            if !added.isEmpty { try await client.addTags(noteIDs: [noteID], tags: added) }
            if !removed.isEmpty { try await client.removeTags(noteIDs: [noteID], tags: removed) }
            onSave()
            dismiss()
        } catch {
            self.error = String(describing: error)
        }
    }
}

struct AddNoteWindow: View {
    @Environment(AppModel.self) private var model
    @State private var draft = NoteDraft()
    @State private var deckID: DeckID?
    @State private var notetypeID: NotetypeID?
    @State private var message: String?

    var body: some View {
        Form {
            Picker("Type", selection: $notetypeID) {
                ForEach(model.notetypes) { Text($0.name).tag(Optional($0.id)) }
            }
            .accessibilityIdentifier("add.notetype")
            Picker("Deck", selection: $deckID) {
                ForEach(model.decks) { Text($0.displayName).tag(Optional($0.id)) }
            }
            .accessibilityIdentifier("add.deck")
            Section { FieldEditors(draft: draft) }
            HStack {
                if let message {
                    Text(message).font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Add") { Task { await add() } }
                    .keyboardShortcut(.return, modifiers: .command)
                    .disabled(!draft.canSave || deckID == nil)
                    .accessibilityIdentifier("add.submit")
            }
        }
        .formStyle(.grouped)
        .frame(minWidth: 460, minHeight: 420)
        .onAppear(perform: prepare)
        .onChange(of: notetypeID) { _, id in
            guard let notetype = model.notetypes.first(where: { $0.id == id }) else { return }
            // Keep what was typed when switching between types with the same fields.
            draft.reset(to: notetype, values: draft.values, tags: draft.tags)
        }
        .onChange(of: model.addNoteTemplateID) { prepare() }
    }

    private func prepare() {
        if deckID == nil { deckID = model.selectedDeckID ?? model.decks.first?.id }
        if let templateID = model.addNoteTemplateID {
            model.addNoteTemplateID = nil
            Task { await prefill(from: templateID) }
            return
        }
        if notetypeID == nil, let first = model.notetypes.first(where: { $0.name == "Basic" }) ?? model.notetypes.first {
            notetypeID = first.id
            draft.reset(to: first)
        }
    }

    /// `guiAddCards` with a note: open the Add window prefilled from that note, like
    /// AnkiConnect does with its `note` parameter.
    private func prefill(from noteID: NoteID) async {
        guard let client = model.client, let note = try? await client.note(id: noteID),
              let notetype = model.notetypes.first(where: { $0.id == note.notetypeID })
        else { return }
        notetypeID = notetype.id
        draft.reset(to: notetype, values: note.fields, tags: note.tags)
    }

    private func add() async {
        guard let deckID, let notetype = draft.notetype else { return }
        do {
            try await model.addNote(deckID: deckID, notetypeID: notetype.id, fields: draft.values, tags: draft.tags)
            message = "Added."
            draft.reset(to: notetype, tags: draft.tags)
        } catch {
            message = String(describing: error)
        }
    }
}
