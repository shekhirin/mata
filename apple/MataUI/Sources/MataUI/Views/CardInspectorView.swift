import SwiftUI

/// Inline browser inspector / detail view with three tabs:
/// - **Edit**: fields, tags, Word Audio, links, history, and Delete with debounced auto-save.
/// - **Preview**: live rendered Front / Back via `CardView`.
/// - **Info**: card scheduling metadata and chronological `revlog` history.
public struct CardInspectorView: View {
    public enum Tab: String, CaseIterable, Identifiable {
        case edit = "Edit"
        case preview = "Preview"
        case info = "Info"

        public var id: String { rawValue }
    }

    private let noteID: NoteID
    private let cardID: CardID?
    private let client: any MataCoreClient
    private let registry: CardRendererRegistry
    private let onChanged: @MainActor () -> Void
    private let onDeleted: @MainActor () -> Void

    @State private var tab: Tab = .edit
    @State private var editor: NoteEditorViewModel
    @State private var links: NoteLinksModel?
    @State private var audioPick: InspectorAudioPick?
    @State private var confirmingDelete = false
    @State private var showingHistory = false

    @State private var previewCard: StudyCard?
    @State private var previewSide: CardSide = .question
    @State private var previewError: String?
    @State private var audioController: AudioPlaybackController

    @State private var detail: CardDetail?
    @State private var detailError: String?

    @AppStorage(WordAudioSources.key) private var audioSources = WordAudioSources()
    @Environment(\.mataTheme) private var theme

    public init(
        noteID: NoteID,
        cardID: CardID?,
        client: any MataCoreClient,
        registry: CardRendererRegistry = CardRendererRegistry(),
        onChanged: @MainActor @escaping () -> Void = {},
        onDeleted: @MainActor @escaping () -> Void = {}
    ) {
        self.noteID = noteID
        self.cardID = cardID
        self.client = client
        self.registry = registry
        self.onChanged = onChanged
        self.onDeleted = onDeleted
        let vm = NoteEditorViewModel(target: .existing(noteID), client: client)
        self._editor = State(initialValue: vm)
        self._links = State(initialValue: vm.layer.map { NoteLinksModel(noteID: $0.noteID, client: $0.client) })
        self._audioController = State(initialValue: AudioPlaybackController(client: client))
    }

    public var body: some View {
        VStack(spacing: 0) {
            if cardID != nil {
                Picker("Inspector", selection: $tab) {
                    ForEach(Tab.allCases) { item in
                        Text(item.rawValue).tag(item)
                    }
                }
                .pickerStyle(.segmented)
                .padding(.horizontal, Spacing.m)
                .padding(.vertical, Spacing.s)
                .accessibilityIdentifier("inspector.tab")
                Divider()
            }

            switch tab {
            case .edit:
                editTab
            case .preview:
                previewTab
            case .info:
                infoTab
            }
        }
        .task(id: noteID) {
            await editor.load()
            if tab == .preview { await loadPreview() }
            if tab == .info { await loadDetail() }
        }
        .onChange(of: tab) { _, next in
            Task {
                await editor.flushAutoSave(onSaved: onChanged)
                if next == .preview { await loadPreview() }
                if next == .info { await loadDetail() }
            }
        }
        .onDisappear {
            Task { await editor.flushAutoSave(onSaved: onChanged) }
        }
        .sheet(item: $audioPick) { pick in
            NavigationStack {
                WordAudioPickerView(model: pick.model) { value in
                    editor.setAudio(value, forField: pick.field)
                    audioPick = nil
                    editor.scheduleAutoSave(debounceMs: 250, onSaved: onChanged)
                } onCancel: {
                    audioPick = nil
                }
            }
        }
        #if os(macOS)
        .sheet(isPresented: $showingHistory) {
            if let layer = editor.layer {
                NavigationStack {
                    NoteHistoryView(model: NoteHistoryModel(noteID: layer.noteID, client: layer.client)) {
                        Task {
                            await editor.load()
                            onChanged()
                        }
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
        .alert("Delete Note?", isPresented: $confirmingDelete) {
            Button("Delete", role: .destructive) {
                Task {
                    if await editor.deleteNote() {
                        onDeleted()
                    }
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("The note and its cards will be moved to Recently Deleted.")
        }
    }

    @ViewBuilder
    private var editTab: some View {
        Form {
            Section {
                ForEach(Array($editor.fields.enumerated()), id: \.element.id) { index, $field in
                    VStack(alignment: .leading, spacing: Spacing.xs) {
                        HStack {
                            Text(field.name)
                                .font(TypeScale.caption)
                                .foregroundStyle(theme.palette.secondaryText)
                            if editor.audioFields.contains(index) {
                                Spacer()
                                Button {
                                    Task {
                                        if let picker = await editor.audioPicker(forField: index, sources: audioSources.sources) {
                                            audioPick = InspectorAudioPick(field: index, model: picker)
                                        }
                                    }
                                } label: {
                                    Label("Find Audio", systemImage: "waveform.badge.magnifyingglass")
                                        .font(TypeScale.caption)
                                }
                                .buttonStyle(.borderless)
                            }
                        }
                        TextField(field.name, text: $field.value, axis: .vertical)
                            .lineLimit(1...8)
                            .accessibilityIdentifier("inspector.field.\(field.name)")
                            .onChange(of: field.value) { _, _ in
                                editor.scheduleAutoSave(onSaved: onChanged)
                            }
                            .onSubmit {
                                Task { await editor.flushAutoSave(onSaved: onChanged) }
                            }
                    }
                }
            } header: {
                HStack {
                    Text("Fields")
                    Spacer()
                    autoSaveBadge
                }
            }

            Section("Tags") {
                TextField("space separated", text: $editor.tagsText)
                    .accessibilityIdentifier("inspector.tags")
                    #if os(iOS)
                    .textInputAutocapitalization(.never)
                    #endif
                    .autocorrectionDisabled()
                    .onChange(of: editor.tagsText) { _, _ in
                        editor.scheduleAutoSave(onSaved: onChanged)
                    }
                    .onSubmit {
                        Task { await editor.flushAutoSave(onSaved: onChanged) }
                    }
            }

            if let links {
                NoteLinksSection(model: links)
            }

            if let layer = editor.layer {
                Section {
                    #if os(macOS)
                    Button {
                        showingHistory = true
                    } label: {
                        Label("History…", systemImage: "clock.arrow.circlepath")
                    }
                    #else
                    NavigationLink {
                        NoteHistoryView(model: NoteHistoryModel(noteID: layer.noteID, client: layer.client)) {
                            Task {
                                await editor.load()
                                onChanged()
                            }
                        }
                    } label: {
                        Label("History", systemImage: "clock.arrow.circlepath")
                    }
                    #endif
                }
            }

            Section {
                Button("Delete Note", systemImage: "trash", role: .destructive) {
                    confirmingDelete = true
                }
                .accessibilityIdentifier("inspector.delete")
            }

            if let error = editor.lastError {
                Section {
                    Text(error).foregroundStyle(.red).font(TypeScale.caption)
                }
            }
        }
        #if os(macOS)
        .formStyle(.grouped)
        #endif
        .overlay {
            if case .loading = editor.phase {
                ProgressView()
            } else if case .failed(let message) = editor.phase {
                Text(message).foregroundStyle(theme.palette.secondaryText).padding()
            }
        }
    }

    @ViewBuilder
    private var autoSaveBadge: some View {
        switch editor.autoSaveStatus {
        case .idle:
            EmptyView()
        case .saving:
            Text("Saving…").font(TypeScale.caption).foregroundStyle(theme.palette.secondaryText)
        case .saved:
            Text("Saved").font(TypeScale.caption).foregroundStyle(theme.palette.secondaryText)
        case .error:
            Text("Save failed").font(TypeScale.caption).foregroundStyle(.red)
        }
    }

    @ViewBuilder
    private var previewTab: some View {
        VStack(spacing: 0) {
            Picker("Side", selection: $previewSide) {
                Text("Front").tag(CardSide.question)
                Text("Back").tag(CardSide.answer)
            }
            .pickerStyle(.segmented)
            .padding(.horizontal, Spacing.m)
            .padding(.vertical, Spacing.s)
            Divider()
            if let previewCard {
                CardView(card: previewCard, side: previewSide, registry: registry, client: client)
                    .environment(audioController)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if let previewError {
                ContentUnavailableView("Preview unavailable", systemImage: "exclamationmark.triangle", description: Text(previewError))
            } else {
                ProgressView()
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
    }

    @ViewBuilder
    private var infoTab: some View {
        if let detail {
            List {
                Section("Card") {
                    infoRow("Deck", DeckSummary.displayName(detail.deckName))
                    infoRow("Note Type", detail.notetypeName)
                    infoRow("Template", detail.templateName)
                    infoRow("Due", detail.dueKind.displayText)
                    infoRow("Interval", detail.intervalDays <= 0 ? "—" : "\(detail.intervalDays)d")
                    infoRow("Ease", detail.easePermille > 0 ? "\(detail.easePermille / 10)%" : "—")
                    infoRow("Reviews", "\(detail.reps)")
                    infoRow("Lapses", "\(detail.lapses)")
                    if detail.flag != .none {
                        infoRow("Flag", detail.flag.label)
                    }
                    if detail.visibility != .active {
                        infoRow("State", detail.visibility == .suspended ? "Suspended" : "Buried")
                    }
                }
                Section("Review History (\(detail.revlog.count))") {
                    if detail.revlog.isEmpty {
                        Text("No reviews yet")
                            .foregroundStyle(theme.palette.secondaryText)
                    } else {
                        ForEach(detail.revlog.reversed()) { entry in
                            HStack {
                                Text(entry.date.formatted(date: .abbreviated, time: .shortened))
                                    .font(TypeScale.caption)
                                    .foregroundStyle(theme.palette.secondaryText)
                                Spacer()
                                Text(entry.ratingLabel)
                                    .font(TypeScale.caption.weight(.medium))
                                Text(entry.intervalLabel)
                                    .font(TypeScale.caption)
                                    .monospacedDigit()
                                    .frame(minWidth: 40, alignment: .trailing)
                                Text(entry.durationLabel)
                                    .font(TypeScale.caption)
                                    .foregroundStyle(theme.palette.secondaryText)
                                    .monospacedDigit()
                                    .frame(minWidth: 44, alignment: .trailing)
                            }
                        }
                    }
                }
            }
        } else if let detailError {
            ContentUnavailableView("Info unavailable", systemImage: "info.circle", description: Text(detailError))
        } else {
            ProgressView()
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func infoRow(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label).foregroundStyle(theme.palette.secondaryText)
            Spacer()
            Text(value).monospacedDigit()
        }
    }

    private func loadPreview() async {
        guard let cardID else { return }
        do {
            previewCard = try await client.renderCard(cardID: cardID)
            previewError = nil
        } catch {
            previewCard = nil
            previewError = String(describing: error)
        }
    }

    private func loadDetail() async {
        guard let cardID else { return }
        do {
            detail = try await client.cardDetail(cardID: cardID)
            detailError = nil
        } catch {
            detail = nil
            detailError = String(describing: error)
        }
    }
}

private struct InspectorAudioPick: Identifiable {
    let field: Int
    let model: WordAudioPickerModel
    var id: Int { field }
}
