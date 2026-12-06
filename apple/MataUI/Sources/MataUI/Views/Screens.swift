import SwiftUI

// MARK: - Deck list

public struct DeckListView: View {
    @State private var model: DeckListViewModel
    var onStudy: (DeckSummary) -> Void
    @Environment(\.mataTheme) private var theme

    public init(client: any MataCoreClient, onStudy: @escaping (DeckSummary) -> Void) {
        self._model = State(initialValue: DeckListViewModel(client: client))
        self.onStudy = onStudy
    }

    public var body: some View {
        List(model.rows) { row in
            Button { onStudy(row.deck) } label: {
                HStack {
                    Text(row.title)
                        .font(TypeScale.body)
                        .padding(.leading, CGFloat(row.depth) * Spacing.m)
                    Spacer()
                    CountBadge(count: row.deck.newCount, color: theme.palette.accent)
                    CountBadge(count: row.deck.learnCount, color: theme.palette.pitchHigh)
                    CountBadge(count: row.deck.reviewCount, color: .green)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
        }
        .overlay {
            if model.rows.isEmpty {
                Text("No decks yet").foregroundStyle(theme.palette.secondaryText)
            }
        }
        .toolbar {
            ToolbarItem {
                Button {
                    Task { await model.sync() }
                } label: {
                    Label("Sync", systemImage: model.isSyncing ? "arrow.triangle.2.circlepath.circle" : "arrow.triangle.2.circlepath")
                }
                .disabled(model.isSyncing)
            }
        }
        .task { await model.load() }
        .refreshable { await model.sync() }
    }
}

/// New, learning and review counts in the deck list's colors.
public struct StudyCountsView: View {
    var counts: StudyCounts
    var join: ReviewJoin?
    @Environment(\.mataTheme) private var theme
    @State private var shownJoin: ReviewJoin?

    /// How long "+N" stays beside the review count: long enough to read after answering.
    private static let joinVisible = Duration.seconds(2.5)

    public init(_ counts: StudyCounts, join: ReviewJoin? = nil) {
        self.counts = counts
        self.join = join
    }

    public var body: some View {
        // Centred with no columns to align with, so spacing alone separates the counts.
        HStack(spacing: Spacing.m) {
            count(counts.newCount, theme.palette.accent)
            count(counts.learnCount, theme.palette.pitchHigh)
            // "+N" takes its own space rather than overlaying past the count's edge: the
            // iOS 26 toolbar subtitle ignores an overlay's alignment guide and clips to the
            // counts' bounds, which drew "+880" on top of the review count.
            HStack(spacing: Spacing.xs) {
                count(counts.reviewCount, .green)
                if let shownJoin {
                    Text(verbatim: "+\(shownJoin.count)")
                        .font(TypeScale.caption.monospacedDigit())
                        .foregroundStyle(.green.opacity(0.7))
                        .fixedSize()
                        .transition(.opacity)
                        .accessibilityIdentifier("study.reviewJoin")
                }
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(accessibilityText)
        .accessibilityIdentifier("study.remaining")
        .task(id: join) {
            guard let join else {
                shownJoin = nil
                return
            }
            withAnimation { shownJoin = join }
            try? await Task.sleep(for: Self.joinVisible)
            withAnimation { shownJoin = nil }
        }
    }

    private var accessibilityText: String {
        let counts = String(localized: "\(counts.newCount) new, \(counts.learnCount) learning, \(counts.reviewCount) to review")
        guard let shownJoin else { return counts }
        return counts + ", " + String(localized: "\(shownJoin.count) more joined")
    }

    private func count(_ value: Int, _ color: Color) -> some View {
        Text(verbatim: String(value))
            .font(TypeScale.caption.monospacedDigit())
            .foregroundStyle(value == 0 ? Color.secondary.opacity(0.4) : color)
            // The iOS 26 toolbar subtitle animates content changes; a plain Text would
            // crossfade old and new numbers on top of each other mid-transition, while a
            // numeric transition rolls only the digits that changed.
            .contentTransition(.numericText(value: Double(value)))
            .animation(.snappy, value: value)
    }
}

/// One deck-list count column. Each column reserves four digits at the current Dynamic
/// Type size, so counts line up across rows and a three-digit count never runs into its
/// neighbour; larger counts widen the column instead of clipping.
public struct CountBadge: View {
    var count: Int
    var color: Color

    public init(count: Int, color: Color) {
        self.count = count
        self.color = color
    }

    public var body: some View {
        ZStack(alignment: .trailing) {
            Text("0000").hidden()
            Text(verbatim: String(count))
                .foregroundStyle(count == 0 ? Color.secondary.opacity(0.4) : color)
        }
        .font(TypeScale.caption.monospacedDigit())
        .padding(.leading, Spacing.xs)
    }
}

/// Brief non-blocking notice shown when an answered card crosses its leech threshold.
public struct LeechNoticeView: View {
    var notice: LeechNotice?
    @State private var shown: LeechNotice?

    /// Long enough to read after answering without lingering over the next card.
    private static let visibleDuration = Duration.seconds(3)

    public init(notice: LeechNotice?) {
        self.notice = notice
    }

    public var body: some View {
        Group {
            if let shown {
                Label(
                    Self.message(for: shown.action),
                    systemImage: shown.action == .suspend ? "pause.circle" : "tag"
                )
                .font(TypeScale.caption)
                .padding(.horizontal, Spacing.m)
                .padding(.vertical, Spacing.xs)
                .background(.regularMaterial, in: Capsule())
                .transition(.opacity.combined(with: .move(edge: .top)))
                .accessibilityIdentifier("study.leechNotice")
            }
        }
        .allowsHitTesting(false)
        .task(id: notice) {
            guard let notice else {
                withAnimation { shown = nil }
                return
            }
            withAnimation { shown = notice }
            try? await Task.sleep(for: Self.visibleDuration)
            withAnimation { shown = nil }
        }
    }

    public static func message(for action: LeechAction) -> String {
        switch action {
        case .tagOnly: String(localized: "Card is a leech")
        case .suspend: String(localized: "Card is a leech — suspended")
        }
    }
}

// MARK: - Study

public struct StudyView: View {
    @State private var model: StudySessionViewModel
    @State private var audio: AudioPlaybackController
    var registry: CardRendererRegistry
    var client: any MataCoreClient
    /// Held strongly here because the view model only keeps a weak reference.
    @State private var feedback: (any StudyFeedback)?
    @Environment(\.mataTheme) private var theme
    @Environment(\.answerButtons) private var answerButtons
    @Environment(\.showsStudyButtons) private var showsStudyButtons
    @Environment(\.scenePhase) private var scenePhase

    public init(
        deckID: DeckID,
        client: any MataCoreClient,
        registry: CardRendererRegistry = CardRendererRegistry(),
        feedback: (any StudyFeedback)? = nil
    ) {
        self.init(scope: .deck(deckID), client: client, registry: registry, feedback: feedback)
    }

    /// `initialCounts`: what the opening screen showed for `scope`, held until the first card
    /// brings the queue's own counts (see `StudySessionViewModel.init`).
    public init(
        scope: StudyScope,
        client: any MataCoreClient,
        initialCounts: StudyCounts = StudyCounts(),
        registry: CardRendererRegistry = CardRendererRegistry(),
        feedback: (any StudyFeedback)? = nil
    ) {
        self._model = State(initialValue: StudySessionViewModel(scope: scope, client: client, initialCounts: initialCounts))
        self._audio = State(initialValue: AudioPlaybackController(client: client))
        self._feedback = State(initialValue: feedback)
        self.registry = registry
        self.client = client
    }

    /// On iOS the deck screens are stock grouped lists, so study takes their background
    /// too: opening a card must not jump from the system's grey to the theme's warm white.
    private var studyBackground: Color {
        #if os(iOS)
        Color(uiColor: .systemGroupedBackground)
        #else
        theme.palette.background
        #endif
    }

    public var body: some View {
        VStack(spacing: 0) {
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .overlay(alignment: .top) {
                    LeechNoticeView(notice: model.leechNotice)
                        .padding(.top, Spacing.s)
                }
                .gesture(swipe)
            if let error = audio.lastError {
                Text(error)
                    .font(TypeScale.caption)
                    .foregroundStyle(theme.palette.secondaryText)
                    .padding(.horizontal, Spacing.m)
                    .accessibilityIdentifier("study.audioError")
            }
            if !countsInBar {
                StudyCountsView(model.remaining, join: model.reviewJoin)
                    .padding(.top, Spacing.s)
            }
            if showsStudyButtons {
                controls
                    .padding(Spacing.m)
            }
        }
        .background(studyBackground)
        .environment(audio)
        .stopsAudio(audio, when: model.phase)
        .toolbar {
            #if os(iOS)
            if #available(iOS 26, *) {
                // In the bar, so the card and the answer buttons have the screen to themselves.
                ToolbarItem(placement: .subtitle) {
                    StudyCountsView(model.remaining, join: model.reviewJoin)
                }
            }
            #endif
            ToolbarItem {
                Button {
                    Task { await model.undo() }
                } label: {
                    Label("Undo", systemImage: "arrow.uturn.backward")
                }
                .disabled(!model.canUndo)
                .accessibilityIdentifier("study.undo")
            }
            ToolbarItem {
                Button {
                    Task { await model.handle(.edit) }
                } label: {
                    Label("Edit", systemImage: "pencil")
                }
                // The card on screen, so the button holds still while the next one loads.
                .disabled(model.phase.shownCard == nil)
                .accessibilityIdentifier("study.edit")
            }
            ToolbarItem {
                cardMenu
            }
        }
        .sheet(item: Binding(
            get: { model.editingNoteID.map(EditingNote.init) },
            set: { model.editingNoteID = $0?.id }
        )) { editing in
            NavigationStack {
                NoteEditorView(
                    model: NoteEditorViewModel(target: .existing(editing.id), client: client)
                ) { saved in
                    model.editingNoteID = nil
                    if saved != nil { Task { await model.reloadCurrent() } }
                }
            }
        }
        .onChange(of: scenePhase, initial: true) { _, phase in model.setOnScreen(phase == .active) }
        .task {
            model.feedback = feedback
            await model.start()
        }
        .focusable()
        .focusEffectDisabled()
        .onKeyPress { press in
            let commandDown = press.modifiers.contains(.command)
            guard let command = StudyKeyMap.command(
                forKey: press.characters, command: commandDown, phase: model.phase, buttons: answerButtons
            ) else {
                return .ignored
            }
            Task { await model.handle(command) }
            return .handled
        }
    }

    private var countsInBar: Bool {
        #if os(iOS)
        if #available(iOS 26, *) { return true }
        #endif
        return false
    }

    /// Bury, Suspend and Flag for the shown card. The label shows the card's flag when it
    /// has one, so a flag set here stays visible while studying.
    private var cardMenu: some View {
        let flag = model.phase.shownCard?.flag ?? .none
        return Menu {
            Button("Bury Card", systemImage: "arrow.down.to.line") { Task { await model.handle(.bury) } }
                .accessibilityIdentifier("study.bury")
            Button("Suspend Card", systemImage: "pause.circle") { Task { await model.handle(.suspend) } }
                .accessibilityIdentifier("study.suspend")
            Menu("Flag") {
                ForEach(CardFlag.flags) { option in
                    Button {
                        Task { await model.handle(.flag(option)) }
                    } label: {
                        Label(option.label, systemImage: option == flag ? "checkmark" : "flag")
                    }
                }
            }
        } label: {
            if let color = flag.color {
                Label("Card", systemImage: "flag.fill").foregroundStyle(color)
            } else {
                Label("Card", systemImage: "ellipsis.circle")
            }
        }
        .disabled(model.phase.card == nil)
        .accessibilityIdentifier("study.cardMenu")
    }

    @ViewBuilder private var content: some View {
        switch model.phase {
        case .idle, .loading:
            ProgressView()
        case .question(let card, _), .answer(let card, _), .advancing(let card, _):
            let side = model.phase.shownSide ?? .question
            // Same identity while `.advancing` holds the card, so it is not rebuilt.
            CardView(card: card, side: side, registry: registry, client: client, onTap: tap)
                .id(side == .question ? "q\(card.id)" : "a\(card.id)")
        case .finished:
            VStack(spacing: Spacing.s) {
                Image(systemName: "checkmark.circle").font(.system(size: 40))
                Text("Done for now").font(TypeScale.title)
                Text("\(model.reviewedCount) reviewed").foregroundStyle(theme.palette.secondaryText)
            }
        case .failed(let message):
            Text(message).foregroundStyle(theme.palette.secondaryText)
        }
    }

    @ViewBuilder private var controls: some View {
        // `.advancing` keeps the held side's controls (they do nothing until the next card).
        switch (model.phase.shownCard, model.phase.shownSide) {
        case (_, .question):
            // No keyboardShortcut: Space is routed through StudyKeyMap via onKeyPress,
            // and binding it twice would reveal and then immediately answer Good.
            Button("Show Answer") { model.reveal() }
                .buttonStyle(StudyButtonStyle(.reveal))
        case (let card?, .answer):
            HStack(spacing: Spacing.s) {
                ForEach(answerButtons.ratings, id: \.self) { rating in
                    Button {
                        Task { await model.answer(rating) }
                    } label: {
                        RatingLabel(rating.label, interval: card.nextIntervals[rating])
                    }
                    .buttonStyle(StudyButtonStyle(.rating(rating)))
                }
            }
        default:
            EmptyView()
        }
    }

    /// AnkiMobile-style tap zones; see `StudyTapZone`.
    private func tap(_ x: Double) {
        guard let command = StudyTapZone.command(x: x, phase: model.phase) else { return }
        Task { await model.handle(command) }
    }

    private var swipe: some Gesture {
        DragGesture(minimumDistance: 40).onEnded { value in
            let dx = value.translation.width
            let dy = value.translation.height
            let direction: StudySwipe = abs(dx) > abs(dy) ? (dx < 0 ? .left : .right) : (dy < 0 ? .up : .down)
            guard let command = direction.command(phase: model.phase, buttons: answerButtons) else { return }
            Task { await model.handle(command) }
        }
    }
}

private struct EditingNote: Identifiable {
    var id: NoteID
}

// MARK: - Browser

public struct BrowserView: View {
    @State private var model: BrowserViewModel
    @State private var editingNote: EditingNote?
    @State private var deletingNote: EditingNote?
    @Environment(\.mataTheme) private var theme

    public init(client: any MataCoreClient) {
        self._model = State(initialValue: BrowserViewModel(client: client))
    }

    @ViewBuilder
    private func rowView(_ row: BrowserRow) -> some View {
        Button {
            editingNote = EditingNote(id: row.noteID)
        } label: {
            VStack(alignment: .leading, spacing: Spacing.xs) {
                HStack(alignment: .firstTextBaseline) {
                    Text(row.sortField)
                        .font(TypeScale.body)
                        .foregroundStyle(theme.palette.text)
                        .lineLimit(1)
                    Spacer(minLength: Spacing.s)
                    Text(row.dueDisplayText)
                        .font(TypeScale.caption)
                        .foregroundStyle(theme.palette.secondaryText)
                        .monospacedDigit()
                }
                HStack(spacing: Spacing.s) {
                    Text("\(DeckSummary.displayName(row.deckName)) · \(row.notetypeName)")
                        .font(TypeScale.caption)
                        .foregroundStyle(theme.palette.secondaryText)
                        .lineLimit(1)
                    if row.interval > 0 {
                        Text(row.intervalDisplayText)
                            .font(TypeScale.caption)
                            .foregroundStyle(theme.palette.secondaryText)
                            .monospacedDigit()
                    }
                    CardStateBadge(flag: row.flag, visibility: row.visibility)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("browser.row.\(row.id)")
        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
            Button("Delete", systemImage: "trash", role: .destructive) {
                deletingNote = EditingNote(id: row.noteID)
            }
            Button(
                row.visibility == .suspended ? "Unsuspend" : "Suspend",
                systemImage: row.visibility == .suspended ? "play.circle" : "pause.circle"
            ) {
                let action: CardStateAction = row.visibility == .suspended ? .restore : .suspend
                Task { await model.apply(action, to: [row.id]) }
            }
            .tint(.orange)
        }
        .contextMenu {
            Button("Edit Note", systemImage: "pencil") {
                editingNote = EditingNote(id: row.noteID)
            }
            Divider()
            CardStateMenuItems(rows: [row]) { action in
                Task { await model.apply(action, to: [row.id]) }
            }
            Divider()
            Button("Delete Note", systemImage: "trash", role: .destructive) {
                deletingNote = EditingNote(id: row.noteID)
            }
        }
    }

    public var body: some View {
        List {
            if !model.rows.isEmpty {
                Section {
                    ForEach(model.rows) { row in
                        rowView(row)
                    }
                } header: {
                    Text("\(model.totalCount) \(model.totalCount == 1 ? "card" : "cards")")
                        .accessibilityIdentifier("browser.count")
                }
            }
        }
        .searchable(text: $model.query, prompt: "Search text or deck:Japanese is:due")
        .onSubmit(of: .search) { Task { await model.search() } }
        .overlay {
            if let error = model.lastError {
                ContentUnavailableView("Search failed", systemImage: "magnifyingglass", description: Text(error))
            } else if model.isSearching && model.rows.isEmpty {
                ProgressView()
            } else if model.rows.isEmpty {
                ContentUnavailableView.search(text: model.query)
            }
        }
        .sheet(item: $editingNote) { note in
            NavigationStack {
                NoteEditorView(
                    model: NoteEditorViewModel(target: .existing(note.id), client: model.client),
                    onDelete: {
                        editingNote = nil
                        Task { await model.search() }
                    }
                ) { saved in
                    editingNote = nil
                    if saved != nil {
                        Task { await model.search() }
                    }
                }
            }
        }
        .alert("Delete Note?", isPresented: Binding(
            get: { deletingNote != nil },
            set: { if !$0 { deletingNote = nil } }
        )) {
            Button("Delete", role: .destructive) {
                if let note = deletingNote {
                    deletingNote = nil
                    Task { await model.deleteNotes([note.id]) }
                }
            }
            Button("Cancel", role: .cancel) { deletingNote = nil }
        } message: {
            Text("The note and its cards will be moved to Recently Deleted.")
        }
        .task { await model.search() }
    }
}
