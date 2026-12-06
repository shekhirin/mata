import SwiftUI
import MataUI

/// Sheet wrapper around `MataUI.NoteEditorView` for editing an existing note on macOS.
struct NoteEditorSheet: View {
    let noteID: NoteID
    var onSave: () -> Void = {}
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        Group {
            if let client = model.client {
                NavigationStack {
                    NoteEditorView(
                        model: NoteEditorViewModel(target: .existing(noteID), client: client),
                        onDelete: {
                            Task { await model.refresh() }
                            onSave()
                            dismiss()
                        }
                    ) { saved in
                        if saved != nil {
                            Task { await model.refresh() }
                            onSave()
                        }
                        dismiss()
                    }
                }
            } else {
                ProgressView()
            }
        }
        .frame(minWidth: 480, minHeight: 380)
    }
}

/// Add Note window backed by `MataUI.NoteEditorView` so macOS shares Word Audio lookup,
/// atomic saves, and field editing with iOS.
struct AddNoteWindow: View {
    @Environment(AppModel.self) private var model
    @State private var editorModel: NoteEditorViewModel?
    @State private var statusMessage: String?

    var body: some View {
        Group {
            if let editorModel {
                NavigationStack {
                    NoteEditorView(model: editorModel, showCancel: false) { addedID in
                        if addedID != nil {
                            statusMessage = "Added."
                        }
                    }
                    .safeAreaInset(edge: .bottom) {
                        if let statusMessage {
                            HStack {
                                Text(statusMessage)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                Spacer()
                            }
                            .padding(.horizontal, Spacing.m)
                            .padding(.vertical, Spacing.xs)
                        }
                    }
                }
            } else {
                ProgressView()
            }
        }
        .frame(minWidth: 480, minHeight: 420)
        .task { await setupEditor() }
        .onChange(of: model.addNoteTemplateID) {
            Task { await applyPrefillIfNeeded() }
        }
    }

    private func setupEditor() async {
        guard editorModel == nil, let client = model.client else { return }
        let appModel = model
        let vm = NoteEditorViewModel(
            target: .new(notetypeID: nil, deckID: model.selectedDeckID),
            client: client,
            adder: { notetypeID, deckID, fields, tags in
                try await appModel.addNote(
                    deckID: deckID,
                    notetypeID: notetypeID,
                    fields: fields,
                    tags: tags
                )
            }
        )
        editorModel = vm
        await applyPrefillIfNeeded()
    }

    private func applyPrefillIfNeeded() async {
        guard let templateID = model.addNoteTemplateID, let editorModel else { return }
        model.addNoteTemplateID = nil
        await editorModel.prefill(from: templateID)
    }
}
