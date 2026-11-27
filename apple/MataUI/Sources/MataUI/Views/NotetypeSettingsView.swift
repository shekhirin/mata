import SwiftUI

// MARK: - Note type list

/// Settings › Note Types: how each card type of each note type renders.
public struct NotetypeSettingsView: View {
    var client: any MataCoreClient
    var settings: RenderingSettings
    @State private var notetypes: [Notetype] = []
    @State private var error: String?

    public init(client: any MataCoreClient, settings: RenderingSettings) {
        self.client = client
        self.settings = settings
    }

    public var body: some View {
        List {
            if let error = error ?? settings.loadError {
                Label(error, systemImage: "exclamationmark.triangle").foregroundStyle(.orange)
            }
            ForEach(notetypes) { notetype in
                NavigationLink {
                    NotetypeDetailView(notetype: notetype, client: client, settings: settings)
                } label: {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(notetype.name)
                        Text(summary(notetype))
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }
                .accessibilityIdentifier("notetypes.\(notetype.name)")
            }
        }
        .navigationTitle("Note Types")
        .task {
            await settings.load()
            do {
                notetypes = try await client.notetypes()
            } catch {
                self.error = String(describing: error)
            }
        }
    }

    private func summary(_ notetype: Notetype) -> String {
        let labels = notetype.templates.indices.map {
            settings.registry.renderer(for: notetype, templateIndex: $0).label
        }
        let unique = labels.reduce(into: [String]()) { if !$0.contains($1) { $0.append($1) } }
        return unique.joined(separator: " · ")
    }
}

extension CardRenderer {
    /// Short description of how a template renders, for lists.
    var label: String {
        switch self {
        case .native(_, .preset(let name)): "\(name) layout"
        case .native(_, .custom): "Custom layout"
        case .web(.missingFields): "Custom layout needs fixing"
        case .web: "HTML"
        }
    }
}

// MARK: - One note type

/// What the user picks per card type; `automatic` stores nothing.
enum RenderingMode: String, CaseIterable, Identifiable {
    case automatic, custom, html
    var id: Self { self }

    var title: String {
        switch self {
        case .automatic: "Automatic"
        case .custom: "Custom layout"
        case .html: "Note type HTML"
        }
    }

    init(_ rendering: TemplateRendering?) {
        switch rendering {
        case nil: self = .automatic
        case .native: self = .custom
        case .web: self = .html
        }
    }
}

struct NotetypeDetailView: View {
    var notetype: Notetype
    var client: any MataCoreClient
    var settings: RenderingSettings
    @State private var error: String?

    var body: some View {
        Form {
            if let error {
                Label(error, systemImage: "exclamationmark.triangle").foregroundStyle(.orange)
            }
            ForEach(notetype.templates.indices, id: \.self) { index in
                templateSection(index)
            }
            Section("Fields") {
                ForEach(notetype.fields, id: \.self) { Text($0) }
            }
        }
        .formStyle(.grouped)
        .navigationTitle(notetype.name)
    }

    private func key(_ index: Int) -> TemplateKey {
        TemplateKey(notetypeID: notetype.id, templateIndex: index)
    }

    @ViewBuilder private func templateSection(_ index: Int) -> some View {
        let key = key(index)
        let stored = settings.rendering(for: key)
        let renderer = settings.registry.renderer(for: notetype, templateIndex: index)
        Section {
            Picker("Renderer", selection: Binding(
                get: { RenderingMode(stored) },
                set: { mode in Task { await select(mode, for: key) } }
            )) {
                ForEach(RenderingMode.allCases) { Text($0.title).tag($0) }
            }
            .accessibilityIdentifier("notetype.renderer.\(index)")
            Text(status(renderer, mode: RenderingMode(stored)))
                .font(.footnote)
                .foregroundStyle(.secondary)
            if case .native(let layout)? = stored {
                NavigationLink("Edit Layout") {
                    LayoutEditorView(notetype: notetype, templateIndex: index, layout: layout,
                                     client: client, settings: settings)
                }
                .accessibilityIdentifier("notetype.editLayout.\(index)")
            }
            NavigationLink("Preview") {
                LayoutPreviewScreen(key: key, client: client, settings: settings)
            }
        } header: {
            Text(notetype.templates[index].name)
        }
    }

    private func status(_ renderer: CardRenderer, mode: RenderingMode) -> String {
        switch renderer {
        case .native(_, .preset(let name)):
            "Uses the built-in \(name) layout. Choose Custom layout to start editing a copy."
        case .native(_, .custom):
            "Uses your layout. Cards whose fields hold markup it can't show use the note type's HTML."
        case .web(let reason):
            reason.explanation
        }
    }

    private func select(_ mode: RenderingMode, for key: TemplateKey) async {
        let rendering: TemplateRendering?
        switch mode {
        case .automatic:
            rendering = nil
        case .html:
            rendering = .web
        case .custom:
            if case .native? = settings.rendering(for: key) { return }
            // Start from what automatic shows, so switching changes nothing until edited.
            let preset = LayoutPresets.preset(for: notetype, templateIndex: key.templateIndex)?.layout
            rendering = .native(preset ?? .starter(for: notetype, templateIndex: key.templateIndex))
        }
        do {
            try await settings.set(rendering, for: key)
            error = nil
        } catch {
            self.error = String(describing: error)
        }
    }
}

// MARK: - Preview

/// A real card of the template, either side, rendered as study shows it.
struct LayoutPreview: View {
    var card: StudyCard
    var registry: CardRendererRegistry
    var client: any MataCoreClient
    @State private var side: CardSide = .question
    @State private var audio: AudioPlaybackController

    init(card: StudyCard, registry: CardRendererRegistry, client: any MataCoreClient) {
        self.card = card
        self.registry = registry
        self.client = client
        self._audio = State(initialValue: AudioPlaybackController(client: client))
    }

    var body: some View {
        VStack(spacing: Spacing.s) {
            Picker("Side", selection: $side) {
                Text("Question").tag(CardSide.question)
                Text("Answer").tag(CardSide.answer)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            if case .web(let reason) = registry.renderer(for: card) {
                Text(reason.explanation)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            CardView(card: card, side: side, registry: registry, client: client)
                .environment(audio)
        }
    }
}

struct LayoutPreviewScreen: View {
    var key: TemplateKey
    var client: any MataCoreClient
    var settings: RenderingSettings
    @State private var card: StudyCard?
    @State private var loaded = false

    var body: some View {
        Group {
            if let card {
                LayoutPreview(card: card, registry: settings.registry, client: client)
                    .padding()
            } else if loaded {
                ContentUnavailableView("No cards yet", systemImage: "rectangle.on.rectangle.slash",
                                       description: Text("Add a note of this type to preview its cards."))
            } else {
                ProgressView()
            }
        }
        .navigationTitle("Preview")
        .task {
            card = try? await client.sampleCard(for: key)
            loaded = true
        }
    }
}

// MARK: - Layout editor

struct LayoutEditorView: View {
    var notetype: Notetype
    var templateIndex: Int
    var client: any MataCoreClient
    var settings: RenderingSettings
    @State private var draft: TemplateLayout
    @State private var saved: TemplateLayout
    @State private var sample: StudyCard?
    @State private var error: String?

    init(notetype: Notetype, templateIndex: Int, layout: TemplateLayout,
         client: any MataCoreClient, settings: RenderingSettings) {
        self.notetype = notetype
        self.templateIndex = templateIndex
        self.client = client
        self.settings = settings
        self._draft = State(initialValue: layout)
        self._saved = State(initialValue: layout)
    }

    private var key: TemplateKey { TemplateKey(notetypeID: notetype.id, templateIndex: templateIndex) }

    private var draftRegistry: CardRendererRegistry {
        var registry = settings.registry
        registry.renderings[key] = .native(draft)
        return registry
    }

    var body: some View {
        Form {
            if let error {
                Label(error, systemImage: "exclamationmark.triangle").foregroundStyle(.orange)
            }
            if let sample {
                Section("Preview") {
                    LayoutPreview(card: sample, registry: draftRegistry, client: client)
                        .frame(height: 360)
                }
            }
            if case .web(.missingFields(let names)) = draftRegistry.renderer(for: notetype, templateIndex: templateIndex) {
                Label("Pick new fields for blocks that used \(names.joined(separator: ", ")).",
                      systemImage: "exclamationmark.triangle")
                    .foregroundStyle(.orange)
            }
            Section {
                NodeListEditor(nodes: $draft.base.nodes, notetype: notetype)
            } header: {
                Text(draft.variants.isEmpty ? "Blocks" : "Default blocks")
            }
            variantsSection
            Section {
                Picker("Show HTML instead when a field has", selection: $draft.markup) {
                    Text("Markup Mata can't draw").tag(MarkupTolerance.rich)
                    Text("Any formatting").tag(MarkupTolerance.simple)
                }
            } footer: {
                Text("Cards with such fields use the note type's HTML so nothing is lost.")
            }
        }
        .formStyle(.grouped)
        .navigationTitle("Layout")
        .toolbar {
            ToolbarItem(placement: .confirmationAction) {
                Button("Save") { Task { await save() } }
                    .disabled(draft == saved)
                    .accessibilityIdentifier("layout.save")
            }
            #if os(iOS)
            ToolbarItem(placement: .primaryAction) { EditButton() }
            #endif
        }
        .task { sample = try? await client.sampleCard(for: key) }
    }

    @ViewBuilder private var variantsSection: some View {
        Section {
            ForEach($draft.variants.indices, id: \.self) { index in
                NavigationLink {
                    VariantEditor(variant: $draft.variants[index], notetype: notetype)
                } label: {
                    LabeledContent(draft.variants[index].name, value: "when \(draft.variants[index].when.name)")
                }
            }
            .onDelete { draft.variants.remove(atOffsets: $0) }
            .onMove { draft.variants.move(fromOffsets: $0, toOffset: $1) }
            Button("Add Variant") {
                draft.variants.append(LayoutVariant(name: "Variant \(draft.variants.count + 1)",
                                                    when: FieldRef(notetype, 0), layout: draft.base))
            }
        } header: {
            Text("Variants")
        } footer: {
            Text("A variant replaces the default blocks while its field is filled, like Lapis' IsSentenceCard. The first matching variant wins.")
        }
    }

    private func save() async {
        do {
            try await settings.set(.native(draft), for: key)
            saved = draft
            error = nil
        } catch {
            self.error = String(describing: error)
        }
    }
}

struct VariantEditor: View {
    @Binding var variant: LayoutVariant
    var notetype: Notetype

    var body: some View {
        Form {
            Section {
                TextField("Name", text: $variant.name)
                FieldPicker(title: "Use while filled", selection: $variant.when, notetype: notetype)
            }
            Section("Blocks") {
                NodeListEditor(nodes: $variant.layout.nodes, notetype: notetype)
            }
        }
        .formStyle(.grouped)
        .navigationTitle(variant.name)
    }
}

/// Blocks of one container: open to edit, swipe to delete, drag to reorder.
struct NodeListEditor: View {
    @Binding var nodes: [LayoutNode]
    var notetype: Notetype

    var body: some View {
        ForEach(nodes.indices, id: \.self) { index in
            NavigationLink {
                NodeEditor(node: $nodes[index], notetype: notetype)
            } label: {
                NodeRow(node: nodes[index])
            }
        }
        .onDelete { nodes.remove(atOffsets: $0) }
        .onMove { nodes.move(fromOffsets: $0, toOffset: $1) }
        Menu {
            ForEach(LayoutElementKind.allCases) { kind in
                Button {
                    nodes.append(LayoutNode(kind.make(field: FieldRef(notetype, 0))))
                } label: {
                    Label(kind.title, systemImage: kind.symbol)
                }
            }
        } label: {
            Label("Add Block", systemImage: "plus")
        }
        .accessibilityIdentifier("layout.addBlock")
    }
}

struct NodeRow: View {
    var node: LayoutNode

    var body: some View {
        let kind = node.element.kind
        HStack {
            Label {
                VStack(alignment: .leading, spacing: 2) {
                    Text(kind.title)
                    let detail = [node.element.summary, sidesLabel, node.condition == nil ? "" : "conditional"]
                        .filter { !$0.isEmpty }
                        .joined(separator: " · ")
                    if !detail.isEmpty {
                        Text(detail).font(.footnote).foregroundStyle(.secondary)
                    }
                }
            } icon: {
                Image(systemName: kind.symbol)
            }
        }
    }

    private var sidesLabel: String {
        switch node.sides {
        case .both: ""
        case .question: "question only"
        case .answer: "answer only"
        }
    }
}

// MARK: - One block

struct NodeEditor: View {
    @Binding var node: LayoutNode
    var notetype: Notetype

    var body: some View {
        Form {
            Section {
                Picker("Show on", selection: $node.sides) {
                    Text("Both sides").tag(SideFilter.both)
                    Text("Question only").tag(SideFilter.question)
                    Text("Answer only").tag(SideFilter.answer)
                }
                ConditionEditor(condition: $node.condition, notetype: notetype)
            }
            ElementEditor(element: $node.element, notetype: notetype)
        }
        .formStyle(.grouped)
        .navigationTitle(node.element.kind.title)
    }
}

struct ConditionEditor: View {
    @Binding var condition: LayoutCondition?
    var notetype: Notetype

    private enum Mode: Hashable { case always, anyFilled, allEmpty }

    var body: some View {
        Picker("Show", selection: Binding<Mode>(
            get: {
                switch condition {
                case nil: .always
                case .anyFilled: .anyFilled
                case .allEmpty: .allEmpty
                }
            },
            set: { mode in
                let fields = condition?.fields ?? [FieldRef(notetype, 0)]
                switch mode {
                case .always: condition = nil
                case .anyFilled: condition = .anyFilled(fields)
                case .allEmpty: condition = .allEmpty(fields)
                }
            }
        )) {
            Text("Always").tag(Mode.always)
            Text("When any field is filled").tag(Mode.anyFilled)
            Text("When all fields are empty").tag(Mode.allEmpty)
        }
        if let condition {
            ForEach(notetype.fields.indices, id: \.self) { index in
                let ref = FieldRef(notetype, index)
                Toggle(notetype.fields[index], isOn: Binding(
                    get: { condition.fields.contains(ref) },
                    set: { on in
                        var fields = condition.fields.filter { $0 != ref }
                        if on { fields.append(ref) }
                        switch condition {
                        case .anyFilled: self.condition = .anyFilled(fields)
                        case .allEmpty: self.condition = .allEmpty(fields)
                        }
                    }
                ))
            }
        }
    }
}

/// Options of one block. Each case rebuilds the element from its edited parts.
struct ElementEditor: View {
    @Binding var element: LayoutElement
    var notetype: Notetype

    var body: some View {
        switch element {
        case .headword(let text, let furigana, let furiganaOn):
            Section {
                FieldPicker(title: "Field", selection: bind(text) { .headword(text: $0, furigana: furigana, furiganaOn: furiganaOn) }, notetype: notetype)
                OptionalFieldPicker(title: "Furigana", selection: bind(furigana) { .headword(text: text, furigana: $0, furiganaOn: furiganaOn) }, notetype: notetype)
                sidePicker("Furigana on", bind(furiganaOn) { .headword(text: text, furigana: furigana, furiganaOn: $0) })
            }
        case .sentence(let text, let furigana, let furiganaOn, let hideTarget):
            Section {
                FieldPicker(title: "Field", selection: bind(text) { .sentence(text: $0, furigana: furigana, furiganaOn: furiganaOn, hideTarget: hideTarget) }, notetype: notetype)
                OptionalFieldPicker(title: "Furigana", selection: bind(furigana) { .sentence(text: text, furigana: $0, furiganaOn: furiganaOn, hideTarget: hideTarget) }, notetype: notetype)
                sidePicker("Furigana on", bind(furiganaOn) { .sentence(text: text, furigana: furigana, furiganaOn: $0, hideTarget: hideTarget) })
                Toggle("Hide the bold target word on the question", isOn: bind(hideTarget) { .sentence(text: text, furigana: furigana, furiganaOn: furiganaOn, hideTarget: $0) })
            }
        case .text(let field, let font, let tone, let alignment):
            Section {
                FieldPicker(title: "Field", selection: bind(field) { .text(field: $0, font: font, tone: tone, alignment: alignment) }, notetype: notetype)
                fontPicker(bind(font) { .text(field: field, font: $0, tone: tone, alignment: alignment) })
                Picker("Colour", selection: bind(tone) { .text(field: field, font: font, tone: $0, alignment: alignment) }) {
                    Text("Primary").tag(CardTone.primary)
                    Text("Secondary").tag(CardTone.secondary)
                }
                alignmentPicker(bind(alignment) { .text(field: field, font: font, tone: tone, alignment: $0) })
            }
        case .rich(let field, let font):
            Section {
                FieldPicker(title: "Field", selection: bind(field) { .rich(field: $0, font: font) }, notetype: notetype)
                fontPicker(bind(font) { .rich(field: field, font: $0) })
            }
        case .section(let title, let expanded, let field, let font):
            Section {
                TextField("Title", text: bind(title) { .section(title: $0, expanded: expanded, field: field, font: font) })
                Toggle("Starts expanded", isOn: bind(expanded) { .section(title: title, expanded: $0, field: field, font: font) })
                FieldPicker(title: "Field", selection: bind(field) { .section(title: title, expanded: expanded, field: $0, font: font) }, notetype: notetype)
                fontPicker(bind(font) { .section(title: title, expanded: expanded, field: field, font: $0) })
            }
        case .pitch(let pitch, let reading):
            Section {
                FieldPicker(title: "Pitch positions", selection: bind(pitch) { .pitch(pitch: $0, reading: reading) }, notetype: notetype)
                FieldPicker(title: "Reading (kana)", selection: bind(reading) { .pitch(pitch: pitch, reading: $0) }, notetype: notetype)
            }
        case .audio(let field):
            Section { FieldPicker(title: "Field", selection: bind(field) { .audio(field: $0) }, notetype: notetype) }
        case .images(let field, let maxHeight):
            Section {
                FieldPicker(title: "Field", selection: bind(field) { .images(field: $0, maxHeight: maxHeight) }, notetype: notetype)
                Stepper("Maximum height \(Int(maxHeight)) pt", value: bind(maxHeight) { .images(field: field, maxHeight: $0) }, in: 80...800, step: 20)
            }
        case .frequency(let rank, let entries):
            Section {
                OptionalFieldPicker(title: "Rank", selection: bind(rank) { .frequency(rank: $0, entries: entries) }, notetype: notetype)
                OptionalFieldPicker(title: "Per-dictionary list", selection: bind(entries) { .frequency(rank: rank, entries: $0) }, notetype: notetype)
            }
        case .source(let field):
            Section { FieldPicker(title: "Field", selection: bind(field) { .source(field: $0) }, notetype: notetype) }
        case .cloze(let field):
            Section { FieldPicker(title: "Field", selection: bind(field) { .cloze(field: $0) }, notetype: notetype) }
        case .divider:
            EmptyView()
        case .column(let alignment, let spacing, let fill, let children):
            Section {
                alignmentPicker(bind(alignment) { .column(alignment: $0, spacing: spacing, fill: fill, children: children) })
                spacingPicker(bind(spacing) { .column(alignment: alignment, spacing: $0, fill: fill, children: children) })
                Toggle("Full width", isOn: bind(fill) { .column(alignment: alignment, spacing: spacing, fill: $0, children: children) })
            }
            Section("Blocks") { NodeListEditor(nodes: childrenBinding, notetype: notetype) }
        case .row(let spacing, let children):
            Section {
                spacingPicker(bind(spacing) { .row(spacing: $0, children: children) })
            }
            Section("Blocks") { NodeListEditor(nodes: childrenBinding, notetype: notetype) }
        }
    }

    /// A binding to one associated value; writing rebuilds the whole element.
    private func bind<Value>(_ value: Value, _ rebuild: @escaping (Value) -> LayoutElement) -> Binding<Value> {
        Binding(get: { value }, set: { element = rebuild($0) })
    }

    private var childrenBinding: Binding<[LayoutNode]> {
        Binding(get: { element.children ?? [] }, set: { element = element.withChildren($0) })
    }

    private func fontPicker(_ selection: Binding<CardFont>) -> some View {
        Picker("Size", selection: selection) {
            Text("Headword").tag(CardFont.headword)
            Text("Title").tag(CardFont.title)
            Text("Sentence").tag(CardFont.sentence)
            Text("Body").tag(CardFont.body)
            Text("Caption").tag(CardFont.caption)
            Text("Footnote").tag(CardFont.footnote)
        }
    }

    private func alignmentPicker(_ selection: Binding<CardAlignment>) -> some View {
        Picker("Alignment", selection: selection) {
            Text("Centered").tag(CardAlignment.center)
            Text("Leading").tag(CardAlignment.leading)
        }
    }

    private func spacingPicker(_ selection: Binding<CardSpacing>) -> some View {
        Picker("Spacing", selection: selection) {
            Text("Small").tag(CardSpacing.s)
            Text("Medium").tag(CardSpacing.m)
            Text("Large").tag(CardSpacing.l)
        }
    }

    private func sidePicker(_ title: String, _ selection: Binding<SideFilter>) -> some View {
        Picker(title, selection: selection) {
            Text("Answer only").tag(SideFilter.answer)
            Text("Both sides").tag(SideFilter.both)
            Text("Never").tag(SideFilter.question)
        }
    }
}

struct FieldPicker: View {
    var title: String
    @Binding var selection: FieldRef
    var notetype: Notetype

    var body: some View {
        Picker(title, selection: $selection) {
            // A field the notetype lost stays listed so the picker shows what is broken.
            if selection.index(in: notetype) == nil {
                Text("\(selection.name) (removed)").tag(selection)
            }
            ForEach(notetype.fields.indices, id: \.self) { index in
                Text(notetype.fields[index]).tag(FieldRef(notetype, index))
            }
        }
    }
}

struct OptionalFieldPicker: View {
    var title: String
    @Binding var selection: FieldRef?
    var notetype: Notetype

    var body: some View {
        Picker(title, selection: $selection) {
            Text("None").tag(FieldRef?.none)
            if let selection, selection.index(in: notetype) == nil {
                Text("\(selection.name) (removed)").tag(FieldRef?.some(selection))
            }
            ForEach(notetype.fields.indices, id: \.self) { index in
                Text(notetype.fields[index]).tag(FieldRef?.some(FieldRef(notetype, index)))
            }
        }
    }
}
