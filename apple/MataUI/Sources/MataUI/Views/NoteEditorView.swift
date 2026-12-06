import SwiftUI

/// Plain-text field editor for existing and new notes. Fields hold Anki HTML; the
/// editor shows it verbatim so nothing is lost on round trip (a rich-text editor
/// would need to preserve arbitrary template markup).
public struct NoteEditorView: View {
    @State private var model: NoteEditorViewModel
    private let onFinish: (NoteID?) -> Void
    private let onDelete: (() -> Void)?
    private let showCancel: Bool
    @State private var links: NoteLinksModel?
    @State private var audioPick: AudioPick?
    @State private var confirmingDelete = false
    @State private var showingHistory = false
    @AppStorage(WordAudioSources.key) private var audioSources = WordAudioSources()
    @Environment(\.mataTheme) private var theme

    public init(
        model: NoteEditorViewModel,
        showCancel: Bool = true,
        onDelete: (() -> Void)? = nil,
        onFinish: @escaping (NoteID?) -> Void
    ) {
        self._model = State(initialValue: model)
        self.showCancel = showCancel
        self.onDelete = onDelete
        self.onFinish = onFinish
        self._links = State(initialValue: model.layer.map { NoteLinksModel(noteID: $0.noteID, client: $0.client) })
    }

    public var body: some View {
        Form {
            if model.isNew {
                Section {
                    Picker("Type", selection: Binding(
                        get: { model.notetypeID ?? -1 },
                        set: { model.selectNotetype($0) }
                    )) {
                        ForEach(model.notetypes) { Text($0.name).tag($0.id) }
                    }
                    .accessibilityIdentifier("noteEditor.notetype")
                    Picker("Deck", selection: Binding(
                        get: { model.deckID ?? -1 },
                        set: { model.deckID = $0 }
                    )) {
                        ForEach(model.decks) { Text($0.displayName).tag($0.id) }
                    }
                    .accessibilityIdentifier("noteEditor.deck")
                }
            }
            Section("Fields") {
                ForEach(Array($model.fields.enumerated()), id: \.element.id) { index, $field in
                    VStack(alignment: .leading, spacing: Spacing.xs) {
                        FieldEditorRow(
                            name: field.name,
                            value: $field.value,
                            accessibilityPrefix: "noteEditor",
                            showPin: model.isNew,
                            isPinned: model.pinnedFields.contains(field.name),
                            onTogglePin: { model.togglePin(fieldName: field.name) },
                            showFindAudio: model.audioFields.contains(index),
                            onFindAudio: {
                                Task {
                                    if let picker = await model.audioPicker(forField: index, sources: audioSources.sources) {
                                        audioPick = AudioPick(field: index, model: picker)
                                    }
                                }
                            },
                            onAttachMedia: { filename, data in
                                try await model.attachMedia(filename: filename, data: data)
                            },
                            onEdited: {
                                if index == 0 && model.isNew {
                                    model.scheduleDuplicateCheck()
                                }
                            }
                        )
                        if index == 0, let warning = model.duplicateWarning {
                            Label(warning, systemImage: "exclamationmark.triangle.fill")
                                .font(TypeScale.caption)
                                .foregroundStyle(.orange)
                                .accessibilityIdentifier("noteEditor.duplicateWarning")
                        }
                    }
                }
            }
            Section("Tags") {
                TagChipsEditor(
                    tagsText: $model.tagsText,
                    allTags: model.availableTags,
                    accessibilityIdentifier: "noteEditor.tags"
                )
            }
            if let links {
                NoteLinksSection(model: links)
            }
            if let layer = model.layer {
                Section {
                    #if os(macOS)
                    Button {
                        showingHistory = true
                    } label: {
                        Label("History…", systemImage: "clock.arrow.circlepath")
                    }
                    .accessibilityIdentifier("noteEditor.history")
                    #else
                    NavigationLink {
                        NoteHistoryView(model: NoteHistoryModel(noteID: layer.noteID, client: layer.client)) {
                            Task { await model.load() }
                        }
                    } label: {
                        Label("History", systemImage: "clock.arrow.circlepath")
                    }
                    .accessibilityIdentifier("noteEditor.history")
                    #endif
                }
            }
            if !model.isNew {
                Section {
                    Button("Delete Note", systemImage: "trash", role: .destructive) {
                        confirmingDelete = true
                    }
                    .accessibilityIdentifier("noteEditor.delete")
                }
            }
            if let error = model.lastError {
                Section { Text(error).foregroundStyle(.red) }
            }
        }
        #if os(macOS)
        .formStyle(.grouped)
        #endif
        .overlay {
            switch model.phase {
            case .loading: ProgressView()
            case .failed(let message): Text(message).foregroundStyle(theme.palette.secondaryText).padding()
            case .editing, .saving, .saved: EmptyView()
            }
        }
        .navigationTitle(model.isNew ? "Add Note" : "Edit Note")
        .inlineNavigationTitle()
        .toolbar {
            if showCancel {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { onFinish(nil) }
                }
            }
            ToolbarItem(placement: .confirmationAction) {
                Button(model.isNew ? "Add" : "Save") {
                    Task {
                        await model.save()
                        guard case .saved(let id) = model.phase else { return }
                        if model.isNew {
                            model.startAnother()
                        }
                        onFinish(id)
                    }
                }
                .keyboardShortcut(.return, modifiers: .command)
                .disabled(!model.canSave)
                .accessibilityIdentifier("noteEditor.save")
            }
        }
        .alert("Delete Note?", isPresented: $confirmingDelete) {
            Button("Delete", role: .destructive) {
                Task {
                    if await model.deleteNote() {
                        if let onDelete {
                            onDelete()
                        } else {
                            onFinish(nil)
                        }
                    }
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("The note and its cards will be moved to Recently Deleted.")
        }
        .task { await model.load() }
        .sheet(item: $audioPick) { pick in
            NavigationStack {
                WordAudioPickerView(model: pick.model) { value in
                    model.setAudio(value, forField: pick.field)
                    audioPick = nil
                } onCancel: {
                    audioPick = nil
                }
            }
        }
        #if os(macOS)
        .sheet(isPresented: $showingHistory) {
            if let layer = model.layer {
                NavigationStack {
                    NoteHistoryView(model: NoteHistoryModel(noteID: layer.noteID, client: layer.client)) {
                        Task { await model.load() }
                    }
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("Close") { showingHistory = false }
                        }
                    }
                }
                .frame(minWidth: 480, minHeight: 420)
            }
        }
        #endif
    }
}

private struct AudioPick: Identifiable {
    let field: Int
    let model: WordAudioPickerModel
    var id: Int { field }
}
