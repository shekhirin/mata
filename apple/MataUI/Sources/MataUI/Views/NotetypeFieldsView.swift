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
                        templates: NotetypeTemplatesModel(notetypeID: notetype.id, client: client),
                        title: notetype.name, mataServer: mataServer, onChange: onChange
                    )
                }
                .accessibilityIdentifier("fields.notetype.\(notetype.name)")
            }
        }
        .navigationTitle("Fields & Templates")
        .task {
            do {
                notetypes = try await client.notetypes()
            } catch {
                self.error = LayerText.describe(error)
            }
        }
    }
}

/// One note type's fields (add, rename, reorder, remove, and what kind each holds), its card
/// types and styling, and the note type itself.
public struct NotetypeFieldsView: View {
    @State private var model: NotetypeFieldsModel
    @State private var templates: NotetypeTemplatesModel
    let title: String
    let mataServer: FeatureSupport?
    let onChange: () -> Void
    @State private var newName = ""
    @State private var renaming: NotetypeField?
    @State private var renameText = ""
    @State private var removing: NotetypeField?
    @State private var removingTemplate: Int?
    @State private var notetypeAction: NotetypeAction?
    @State private var notetypeName = ""
    @State private var confirmingDelete = false
    @Environment(\.mataTheme) private var theme
    @Environment(\.dismiss) private var dismiss

    private enum NotetypeAction { case rename, clone }

    public init(
        model: NotetypeFieldsModel, templates: NotetypeTemplatesModel, title: String,
        mataServer: FeatureSupport?, onChange: @escaping () -> Void = {}
    ) {
        self._model = State(initialValue: model)
        self._templates = State(initialValue: templates)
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
            Section {
                ForEach(Array(templates.templates.enumerated()), id: \.offset) { ord, template in
                    NavigationLink {
                        CardTemplateEditor(model: templates, ord: ord)
                    } label: {
                        Text(template.name)
                    }
                    .accessibilityIdentifier("templates.card.\(template.name)")
                    .contextMenu {
                        Button("Remove…", systemImage: "trash", role: .destructive) { removingTemplate = ord }
                            .disabled(templates.templates.count <= 1)
                    }
                }
                Button("Add Card Type", systemImage: "plus") { Task { await templates.addTemplate() } }
                    .disabled(templates.isWorking || templates.templates.isEmpty)
                    .accessibilityIdentifier("templates.add")
                NavigationLink {
                    NotetypeStylingEditor(model: templates)
                } label: {
                    Label("Styling", systemImage: "paintbrush")
                }
                .accessibilityIdentifier("templates.styling")
            } header: {
                Text("Card Types")
            } footer: {
                Text("Each card type makes one card per note. Changes save as you type.")
            }
            if let error = templates.lastError {
                Section { Text(error).foregroundStyle(.red).accessibilityIdentifier("templates.error") }
            }
            Section("Note Type") {
                Button("Rename…", systemImage: "pencil") {
                    notetypeName = templates.name
                    notetypeAction = .rename
                }
                .accessibilityIdentifier("notetype.rename")
                Button("Clone…", systemImage: "plus.square.on.square") {
                    notetypeName = templates.name + " copy"
                    notetypeAction = .clone
                }
                .accessibilityIdentifier("notetype.clone")
                Button("Delete…", systemImage: "trash", role: .destructive) { confirmingDelete = true }
                    .accessibilityIdentifier("notetype.delete")
            }
        }
        .formStyle(.grouped)
        .navigationTitle(templates.name.isEmpty ? title : templates.name)
        .task {
            await model.load()
            await templates.load()
        }
        .onChange(of: model.edits) { onChange() }
        .onChange(of: templates.edits) { onChange() }
        .onChange(of: templates.deleted) { if templates.deleted != nil { dismiss() } }
        .alert(
            notetypeAction == .clone ? "Clone Note Type" : "Rename Note Type",
            isPresented: Binding(get: { notetypeAction != nil }, set: { if !$0 { notetypeAction = nil } })
        ) {
            TextField("Name", text: $notetypeName)
                .accessibilityIdentifier("notetype.nameText")
            Button("Cancel", role: .cancel) { notetypeAction = nil }
            Button(notetypeAction == .clone ? "Clone" : "Rename") {
                let (action, name) = (notetypeAction, notetypeName)
                notetypeAction = nil
                Task {
                    if action == .clone {
                        _ = await templates.clone(named: name)
                    } else {
                        await templates.rename(to: name)
                    }
                }
            }
            .accessibilityIdentifier("notetype.nameConfirm")
        } message: {
            Text(notetypeAction == .clone ? "The copy has the same fields, card types and styling, and no notes." : "")
        }
        .confirmationDialog(
            "Delete \(templates.name)?",
            isPresented: $confirmingDelete,
            titleVisibility: .visible
        ) {
            Button("Delete Note Type and Its Notes", role: .destructive) { Task { await templates.delete() } }
                .accessibilityIdentifier("notetype.deleteConfirm")
        } message: {
            Text("Every note of this type and all their cards are deleted.")
        }
        .confirmationDialog(
            "Remove \(removingTemplate.flatMap { templates.templates.indices.contains($0) ? templates.templates[$0].name : nil } ?? "card type")?",
            isPresented: Binding(get: { removingTemplate != nil }, set: { if !$0 { removingTemplate = nil } }),
            titleVisibility: .visible
        ) {
            Button("Remove Card Type", role: .destructive) {
                guard let ord = removingTemplate else { return }
                Task { await templates.removeTemplate(at: ord) }
                removingTemplate = nil
            }
        } message: {
            Text("Every card made from this card type is deleted, with its review history.")
        }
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

/// One card type's name, front and back templates, saved as they change.
struct CardTemplateEditor: View {
    let model: NotetypeTemplatesModel
    let ord: Int
    @State private var draft = TemplateSpec(name: "", qfmt: "", afmt: "")
    @State private var loaded = false
    @State private var confirmingRemove = false
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        Form {
            Section("Name") {
                TextField("Name", text: $draft.name)
                    .accessibilityIdentifier("template.name")
            }
            Section("Front Template") {
                TemplateTextEditor(text: $draft.qfmt)
                    .accessibilityIdentifier("template.front")
            }
            Section("Back Template") {
                TemplateTextEditor(text: $draft.afmt)
                    .accessibilityIdentifier("template.back")
            }
            if let error = model.lastError {
                Section { Text(error).foregroundStyle(.red).accessibilityIdentifier("template.error") }
            }
            Section {
                Button("Remove Card Type…", systemImage: "trash", role: .destructive) { confirmingRemove = true }
                    .disabled(model.templates.count <= 1)
            } footer: {
                Text("Fields go in double braces, like {{Front}}; {{FrontSide}} shows the front on the back.")
            }
        }
        .formStyle(.grouped)
        .navigationTitle(draft.name.isEmpty ? "Card Type" : draft.name)
        .onAppear {
            guard !loaded, model.templates.indices.contains(ord) else { return }
            draft = model.templates[ord]
            loaded = true
        }
        .task(id: draft) {
            guard loaded else { return }
            try? await Task.sleep(for: .milliseconds(600))
            guard !Task.isCancelled else { return }
            await model.save(draft, at: ord)
        }
        .onDisappear {
            guard loaded else { return }
            let (draft, ord) = (draft, ord)
            Task { await model.save(draft, at: ord) }
        }
        .confirmationDialog("Remove \(draft.name)?", isPresented: $confirmingRemove, titleVisibility: .visible) {
            Button("Remove Card Type", role: .destructive) {
                loaded = false
                Task {
                    if await model.removeTemplate(at: ord) { dismiss() }
                }
            }
        } message: {
            Text("Every card made from this card type is deleted, with its review history.")
        }
    }
}

/// The CSS every card type of the notetype shares, saved as it changes.
struct NotetypeStylingEditor: View {
    let model: NotetypeTemplatesModel
    @State private var draft = ""
    @State private var loaded = false

    var body: some View {
        Form {
            Section {
                TemplateTextEditor(text: $draft)
                    .accessibilityIdentifier("styling.css")
            } footer: {
                Text("Shared by every card type of this note type.")
            }
            if let error = model.lastError {
                Section { Text(error).foregroundStyle(.red) }
            }
        }
        .formStyle(.grouped)
        .navigationTitle("Styling")
        .onAppear {
            guard !loaded else { return }
            draft = model.css
            loaded = true
        }
        .task(id: draft) {
            guard loaded else { return }
            try? await Task.sleep(for: .milliseconds(600))
            guard !Task.isCancelled else { return }
            await model.saveCSS(draft)
        }
        .onDisappear {
            guard loaded else { return }
            let draft = draft
            Task { await model.saveCSS(draft) }
        }
    }
}

/// Monospaced, uncorrected text for template and CSS source.
private struct TemplateTextEditor: View {
    @Binding var text: String

    var body: some View {
        TextEditor(text: $text)
            .font(.system(.body, design: .monospaced))
            .autocorrectionDisabled()
            #if os(iOS)
            .textInputAutocapitalization(.never)
            #endif
            .frame(minHeight: 160)
    }
}
