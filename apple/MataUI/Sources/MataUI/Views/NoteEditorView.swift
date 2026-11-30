import SwiftUI

/// Plain-text field editor for existing and new notes. Fields hold Anki HTML; the
/// editor shows it verbatim so nothing is lost on round trip (a rich-text editor
/// would need to preserve arbitrary template markup).
public struct NoteEditorView: View {
    @State private var model: NoteEditorViewModel
    private let onFinish: (NoteID?) -> Void
    @State private var links: NoteLinksModel?
    @State private var audioPick: AudioPick?
    @AppStorage(WordAudioSources.key) private var audioSources = WordAudioSources()
    @Environment(\.mataTheme) private var theme

    public init(model: NoteEditorViewModel, onFinish: @escaping (NoteID?) -> Void) {
        self._model = State(initialValue: model)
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
                        ForEach(model.decks) { Text($0.name).tag($0.id) }
                    }
                    .accessibilityIdentifier("noteEditor.deck")
                }
            }
            Section("Fields") {
                ForEach(Array($model.fields.enumerated()), id: \.element.id) { index, $field in
                    VStack(alignment: .leading, spacing: Spacing.xs) {
                        HStack {
                            Text(field.name).font(TypeScale.caption).foregroundStyle(theme.palette.secondaryText)
                            if model.audioFields.contains(index) {
                                Spacer()
                                Button {
                                    Task {
                                        if let picker = await model.audioPicker(forField: index, sources: audioSources.sources) {
                                            audioPick = AudioPick(field: index, model: picker)
                                        }
                                    }
                                } label: {
                                    Label("Find Audio", systemImage: "waveform.badge.magnifyingglass")
                                        .font(TypeScale.caption)
                                }
                                .buttonStyle(.borderless)
                                .accessibilityIdentifier("noteEditor.findAudio.\(field.name)")
                            }
                        }
                        TextField(field.name, text: $field.value, axis: .vertical)
                            .lineLimit(1...8)
                            .accessibilityIdentifier("noteEditor.field.\(field.name)")
                    }
                }
            }
            Section("Tags") {
                TextField("space separated", text: $model.tagsText)
                    .accessibilityIdentifier("noteEditor.tags")
                    #if os(iOS)
                    .textInputAutocapitalization(.never)
                    #endif
                    .autocorrectionDisabled()
            }
            if let links {
                NoteLinksSection(model: links)
            }
            if let layer = model.layer {
                Section {
                    NavigationLink {
                        NoteHistoryView(model: NoteHistoryModel(noteID: layer.noteID, client: layer.client)) {
                            Task { await model.load() }
                        }
                    } label: {
                        Label("History", systemImage: "clock.arrow.circlepath")
                    }
                    .accessibilityIdentifier("noteEditor.history")
                }
            }
            if let error = model.lastError {
                Section { Text(error).foregroundStyle(.red) }
            }
        }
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
            ToolbarItem(placement: .cancellationAction) {
                Button("Cancel") { onFinish(nil) }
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
                .disabled(!model.canSave)
                .accessibilityIdentifier("noteEditor.save")
            }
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
    }
}

private struct AudioPick: Identifiable {
    let field: Int
    let model: WordAudioPickerModel
    var id: Int { field }
}
