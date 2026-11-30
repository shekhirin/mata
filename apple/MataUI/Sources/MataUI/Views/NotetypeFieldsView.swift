import SwiftUI

/// Note types, each opening its field editor.
public struct NotetypeFieldEditorList: View {
    let client: any MataLayerClient
    let mataServer: FeatureSupport?
    let onChange: () -> Void
    @State private var notetypes: [Notetype] = []
    @State private var error: String?

    /// `mataServer` is whether the sync server is a Mata server (`studyDays` support
    /// tells), which decides what a field edit costs at the next sync.
    public init(client: any MataLayerClient, mataServer: FeatureSupport?, onChange: @escaping () -> Void = {}) {
        self.client = client
        self.mataServer = mataServer
        self.onChange = onChange
    }

    public var body: some View {
        List {
            if let error { Text(error).foregroundStyle(.red) }
            ForEach(notetypes) { notetype in
                NavigationLink(notetype.name) {
                    NotetypeFieldsView(
                        model: NotetypeFieldsModel(notetypeID: notetype.id, client: client),
                        title: notetype.name, mataServer: mataServer, onChange: onChange
                    )
                }
                .accessibilityIdentifier("fields.notetype.\(notetype.name)")
            }
        }
        .navigationTitle("Fields")
        .task {
            do {
                notetypes = try await client.notetypes()
            } catch {
                self.error = LayerText.describe(error)
            }
        }
    }
}

/// One note type's fields: add, rename, reorder, remove, and what kind each holds.
public struct NotetypeFieldsView: View {
    @State private var model: NotetypeFieldsModel
    let title: String
    let mataServer: FeatureSupport?
    let onChange: () -> Void
    @State private var newName = ""
    @State private var renaming: NotetypeField?
    @State private var renameText = ""
    @State private var removing: NotetypeField?
    @Environment(\.mataTheme) private var theme

    public init(model: NotetypeFieldsModel, title: String, mataServer: FeatureSupport?, onChange: @escaping () -> Void = {}) {
        self._model = State(initialValue: model)
        self.title = title
        self.mataServer = mataServer
        self.onChange = onChange
    }

    public var body: some View {
        Form {
            Section {
                ForEach(model.fields) { field in
                    FieldRow(
                        field: field, count: model.fields.count,
                        rename: {
                            renameText = field.name
                            renaming = field
                        },
                        move: { ord in Task { await model.move(field, to: ord) } },
                        setKind: { kind in Task { await model.setKind(kind, of: field) } },
                        remove: { removing = field }
                    )
                }
                .onMove { source, destination in Task { await model.move(from: source, to: destination) } }
            } header: {
                Text("Fields")
            } footer: {
                Text(Self.syncNote(mataServer))
            }
            Section {
                HStack {
                    TextField("New field", text: $newName)
                        .accessibilityIdentifier("fields.newName")
                    Button("Add") {
                        let name = newName
                        Task {
                            await model.add(name)
                            if model.lastError == nil { newName = "" }
                        }
                    }
                    .disabled(newName.trimmingCharacters(in: .whitespaces).isEmpty || model.isWorking)
                    .accessibilityIdentifier("fields.add")
                }
            }
            if let error = model.lastError {
                Section { Text(error).foregroundStyle(.red).accessibilityIdentifier("fields.error") }
            }
        }
        .formStyle(.grouped)
        .navigationTitle(title)
        .task { await model.load() }
        .onChange(of: model.edits) { onChange() }
        .alert("Rename Field", isPresented: Binding(get: { renaming != nil }, set: { if !$0 { renaming = nil } })) {
            TextField("Name", text: $renameText)
                .accessibilityIdentifier("fields.renameText")
            Button("Cancel", role: .cancel) { renaming = nil }
            Button("Rename") {
                guard let field = renaming else { return }
                let name = renameText
                Task { await model.rename(field, to: name) }
                renaming = nil
            }
            .accessibilityIdentifier("fields.renameConfirm")
        } message: {
            Text("Card templates that use the field are updated too.")
        }
        .confirmationDialog(
            "Remove \(removing?.name ?? "field")?",
            isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } }),
            titleVisibility: .visible
        ) {
            Button("Remove Field", role: .destructive) {
                guard let field = removing else { return }
                Task { await model.remove(field) }
                removing = nil
            }
        } message: {
            Text("Its content is removed from every note of this type. Each note's previous version stays in its history.")
        }
    }

    static func syncNote(_ mataServer: FeatureSupport?) -> String {
        switch mataServer {
        case .supported?:
            "Your Mata sync server brings field changes to your other devices with the next sync."
        case .unsupported?:
            "With this sync server, the next sync after a field change is a full sync: you choose which copy of the collection to keep, as in Anki."
        default:
            "A Mata sync server brings field changes to your other devices with the next sync; with any other server, the next sync is a full sync, as in Anki."
        }
    }
}

private struct FieldRow: View {
    let field: NotetypeField
    let count: Int
    let rename: () -> Void
    let move: (Int) -> Void
    let setKind: (FieldKind) -> Void
    let remove: () -> Void
    @Environment(\.mataTheme) private var theme

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: Spacing.xs) {
                Text(field.name)
                Text(field.content.label)
                    .font(TypeScale.caption)
                    .foregroundStyle(theme.palette.secondaryText)
            }
            Spacer()
            Menu {
                Button("Rename…", systemImage: "pencil", action: rename)
                    .accessibilityIdentifier("fields.rename")
                if case .single(let kind) = field.content {
                    Picker("Kind", selection: Binding(get: { kind.choice }, set: { setKind($0) })) {
                        ForEach(FieldKind.choices, id: \.self) { Text($0.label).tag($0) }
                    }
                }
                Button("Move Up", systemImage: "arrow.up") { move(field.ord - 1) }
                    .disabled(field.ord == 0)
                Button("Move Down", systemImage: "arrow.down") { move(field.ord + 1) }
                    .disabled(field.ord + 1 >= count)
                Divider()
                Button("Remove…", systemImage: "trash", role: .destructive, action: remove)
                    .disabled(count <= 1)
            } label: {
                Image(systemName: "ellipsis.circle")
            }
            .accessibilityIdentifier("fields.menu.\(field.name)")
        }
    }
}
