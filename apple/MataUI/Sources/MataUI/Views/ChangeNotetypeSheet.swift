import SwiftUI

/// Browse ▸ Change Note Type: moves the selected notes to another notetype, mapping
/// fields and card types (`ChangeNotetypeModel`).
public struct ChangeNotetypeSheet: View {
    @State private var model: ChangeNotetypeModel
    private let onDone: () -> Void
    @Environment(\.dismiss) private var dismiss

    public init(noteIDs: [NoteID], client: any MataLayerClient, onDone: @escaping () -> Void) {
        self._model = State(initialValue: ChangeNotetypeModel(noteIDs: noteIDs, client: client))
        self.onDone = onDone
    }

    private var noteCount: String {
        "\(model.noteIDs.count) \(model.noteIDs.count == 1 ? "note" : "notes")"
    }

    public var body: some View {
        NavigationStack {
            Form {
                if let old = model.old, let target = model.target, let map = model.map {
                    Section {
                        Picker("New Note Type", selection: Binding(
                            get: { target.id },
                            set: { id in Task { await model.choose(id) } }
                        )) {
                            ForEach(model.notetypes) { Text($0.name).tag($0.id) }
                        }
                        .accessibilityIdentifier("changeNotetype.target")
                    } header: {
                        Text("\(noteCount) of \(old.name)")
                    }
                    Section("Fields") {
                        ForEach(Array(target.fields.enumerated()), id: \.offset) { ord, name in
                            slotPicker(name, options: old.fields, selection: map.fields[ord]) {
                                model.setField(ord, from: $0)
                            }
                        }
                    }
                    if let templates = map.templates {
                        Section("Card Types") {
                            ForEach(Array(target.templates.enumerated()), id: \.offset) { ord, template in
                                slotPicker(template.name, options: old.templates.map(\.name), selection: templates[ord]) {
                                    model.setTemplate(ord, from: $0)
                                }
                            }
                        }
                    } else {
                        Section {
                            Text("Cloze cards keep their numbers; cards past the new note type's card types are deleted.")
                                .foregroundStyle(.secondary)
                        }
                    }
                    let warnings = warningText
                    if !warnings.isEmpty {
                        Section { Text(warnings).foregroundStyle(.orange) }
                    }
                    Section {
                        Text("Changing the note type requires a full sync.")
                            .foregroundStyle(.secondary)
                    }
                }
                if let error = model.lastError {
                    Section { Text(error).foregroundStyle(.red) }
                }
            }
            #if os(macOS)
            .formStyle(.grouped)
            #endif
            .navigationTitle("Change Note Type")
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Change") {
                        Task {
                            if await model.apply() {
                                onDone()
                                dismiss()
                            }
                        }
                    }
                    .disabled(model.map == nil || model.isWorking)
                    .accessibilityIdentifier("changeNotetype.apply")
                }
            }
            .task { await model.load() }
        }
        #if os(macOS)
        .frame(minWidth: 420, minHeight: 420)
        #endif
    }

    private var warningText: String {
        var lines: [String] = []
        if !model.droppedFields.isEmpty {
            lines.append("Content of \(model.droppedFields.joined(separator: ", ")) will be lost.")
        }
        if !model.droppedTemplates.isEmpty {
            lines.append("Cards of \(model.droppedTemplates.joined(separator: ", ")) will be deleted.")
        }
        return lines.joined(separator: "\n")
    }

    private func slotPicker(
        _ title: String, options: [String], selection: Int?, set: @escaping (Int?) -> Void
    ) -> some View {
        Picker(title, selection: Binding(get: { selection ?? -1 }, set: { set($0 < 0 ? nil : $0) })) {
            Text("(Nothing)").tag(-1)
            ForEach(Array(options.enumerated()), id: \.offset) { ord, name in
                Text(name).tag(ord)
            }
        }
    }
}
