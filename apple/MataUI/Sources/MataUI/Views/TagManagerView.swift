import SwiftUI

/// Every tag with how many notes it marks; rename (onto an existing tag merges), delete,
/// and clear the ones no note uses. Edits cover nested tags, as in Anki.
public struct TagManagerView: View {
    @State private var model: TagManagerModel
    @State private var renaming: TagUsage?
    @State private var newName = ""
    @State private var deleting: TagUsage?
    private let onChange: () -> Void
    @Environment(\.mataTheme) private var theme

    public init(model: TagManagerModel, onChange: @escaping () -> Void = {}) {
        self._model = State(initialValue: model)
        self.onChange = onChange
    }

    public var body: some View {
        List {
            if let error = model.lastError {
                Text(error).foregroundStyle(.red).accessibilityIdentifier("tags.error")
            }
            if let result = model.lastResult {
                Text(result)
                    .font(TypeScale.caption)
                    .foregroundStyle(theme.palette.secondaryText)
                    .accessibilityIdentifier("tags.result")
            }
            ForEach(model.shown) { tag in
                HStack {
                    Text(model.filter.isEmpty ? tag.leaf : tag.name)
                        .padding(.leading, model.filter.isEmpty ? CGFloat(tag.depth) * Spacing.m : 0)
                    Spacer()
                    Text("\(tag.noteCount)")
                        .monospacedDigit()
                        .foregroundStyle(theme.palette.secondaryText)
                }
                .contentShape(Rectangle())
                .accessibilityElement(children: .combine)
                .accessibilityIdentifier("tags.row.\(tag.name)")
                .contextMenu { actions(tag) }
                .swipeActions {
                    Button("Delete", role: .destructive) { deleting = tag }
                    Button("Rename") { startRename(tag) }
                }
            }
        }
        .searchable(text: $model.filter, prompt: "Filter tags")
        .overlay {
            if model.tags.isEmpty && model.lastError == nil {
                ContentUnavailableView("No tags", systemImage: "tag")
            }
        }
        .navigationTitle("Tags")
        .toolbar {
            ToolbarItem {
                Button("Clear Unused") {
                    Task { if await model.clearUnused() { onChange() } }
                }
                .accessibilityIdentifier("tags.clearUnused")
            }
        }
        .task { await model.load() }
        .sheet(item: $renaming) { tag in renameSheet(tag) }
        .confirmationDialog(
            "Delete \(deleting?.name ?? "")?",
            isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } }),
            titleVisibility: .visible
        ) {
            Button("Delete from \(deleting?.noteCount ?? 0) Notes", role: .destructive) {
                guard let tag = deleting else { return }
                Task { if await model.delete([tag]) { onChange() } }
            }
            .accessibilityIdentifier("tags.confirmDelete")
        } message: {
            Text("The tag and the tags nested under it are removed from every note.")
        }
    }

    @ViewBuilder private func actions(_ tag: TagUsage) -> some View {
        Button("Rename…") { startRename(tag) }
        Button("Delete…", role: .destructive) { deleting = tag }
    }

    private func startRename(_ tag: TagUsage) {
        newName = tag.name
        renaming = tag
    }

    private func renameSheet(_ tag: TagUsage) -> some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Name", text: $newName)
                        .autocorrectionDisabled()
                        .accessibilityIdentifier("tags.newName")
                } footer: {
                    if model.merges(tag, into: newName) {
                        Text("A tag with this name exists; renaming merges the two.")
                    } else {
                        Text("Nested tags move with it. Use :: to nest.")
                    }
                }
            }
            .formStyle(.grouped)
            .navigationTitle("Rename Tag")
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { renaming = nil }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(model.merges(tag, into: newName) ? "Merge" : "Rename") {
                        let name = newName
                        renaming = nil
                        Task { if await model.rename(tag, to: name) { onChange() } }
                    }
                    .disabled(newName.trimmingCharacters(in: .whitespaces).isEmpty || newName == tag.name)
                    .accessibilityIdentifier("tags.rename")
                }
            }
        }
    }
}
