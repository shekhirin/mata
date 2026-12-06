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

private struct InspectedRow: Identifiable {
    let noteID: NoteID
    let cardID: CardID?
    var id: String { "\(noteID)-\(cardID ?? -1)" }
}

private struct IOSBatchTagsContext: Identifiable {
    let id = UUID()
    let noteIDs: [NoteID]
    let mode: BatchTagsSheet.Mode
}

public struct BrowserView: View {
    @State private var model: BrowserViewModel
    @State private var inspected: InspectedRow?
    @State private var deletingNoteIDs: [NoteID] = []
    @State private var isSelecting = false
    @State private var selectedCardIDs = Set<CardID>()
    @State private var selectedNoteIDs = Set<NoteID>()
    @State private var batchTagsSheet: IOSBatchTagsContext?
    @State private var findReplaceNoteIDs: [NoteID]?
    @State private var changeNotetypeNoteIDs: [NoteID]?
    @State private var repositionCardIDs: [CardID]?
    @State private var showingSaveSearch = false
    @State private var newSavedSearchName = ""
    @Environment(\.mataTheme) private var theme

    public init(client: any MataCoreClient) {
        self._model = State(initialValue: BrowserViewModel(client: client))
    }

    private var activeBatchNoteIDs: [NoteID] {
        switch model.displayMode {
        case .cards:
            var seen = Set<NoteID>()
            return model.rows.compactMap { row in
                guard selectedCardIDs.contains(row.id), seen.insert(row.noteID).inserted else { return nil }
                return row.noteID
            }
        case .notes:
            return selectedNoteIDs.sorted()
        }
    }

    private var hasSelection: Bool {
        model.displayMode == .cards ? !selectedCardIDs.isEmpty : !selectedNoteIDs.isEmpty
    }

    @ViewBuilder
    private var filterChipBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: Spacing.xs) {
                filterChip("All", active: model.query.trimmingCharacters(in: .whitespaces).isEmpty) {
                    model.query = ""
                    Task { await model.search() }
                }
                ForEach(BrowserQueryBuilder.stateFilters, id: \.term) { item in
                    filterChip(item.label, active: model.query.contains(item.term)) {
                        Task { await model.applyFilter(term: item.term) }
                    }
                }
                if !model.decks.isEmpty {
                    Menu {
                        ForEach(model.decks) { deck in
                            Button(deck.displayName) {
                                Task { await model.applyFilter(term: BrowserQueryBuilder.deckTerm(deck.name)) }
                            }
                        }
                    } label: {
                        chipLabel("Deck", systemImage: "folder")
                    }
                }
                if !model.tags.isEmpty {
                    Menu {
                        ForEach(model.tags, id: \.self) { tag in
                            Button(tag) {
                                Task { await model.applyFilter(term: BrowserQueryBuilder.tagTerm(tag)) }
                            }
                        }
                    } label: {
                        chipLabel("Tag", systemImage: "tag")
                    }
                }
            }
            .padding(.horizontal, Spacing.m)
            .padding(.vertical, Spacing.xs)
        }
    }

    private func filterChip(_ title: String, active: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(title)
                .font(TypeScale.caption)
                .padding(.horizontal, Spacing.s)
                .padding(.vertical, 6)
                .background(active ? theme.palette.accent.opacity(0.18) : theme.palette.surface)
                .foregroundStyle(active ? theme.palette.accent : theme.palette.text)
                .clipShape(Capsule())
        }
        .buttonStyle(.plain)
    }

    private func chipLabel(_ title: String, systemImage: String) -> some View {
        Label(title, systemImage: systemImage)
            .font(TypeScale.caption)
            .padding(.horizontal, Spacing.s)
            .padding(.vertical, 6)
            .background(theme.palette.surface)
            .foregroundStyle(theme.palette.text)
            .clipShape(Capsule())
    }

    @ViewBuilder
    private func cardRowView(_ row: BrowserRow) -> some View {
        Button {
            if isSelecting {
                if selectedCardIDs.contains(row.id) {
                    selectedCardIDs.remove(row.id)
                } else {
                    selectedCardIDs.insert(row.id)
                }
            } else {
                inspected = InspectedRow(noteID: row.noteID, cardID: row.id)
            }
        } label: {
            HStack(spacing: Spacing.s) {
                if isSelecting {
                    Image(systemName: selectedCardIDs.contains(row.id) ? "checkmark.circle.fill" : "circle")
                        .foregroundStyle(selectedCardIDs.contains(row.id) ? theme.palette.accent : theme.palette.secondaryText)
                }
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
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("browser.row.\(row.id)")
        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
            Button("Delete", systemImage: "trash", role: .destructive) {
                deletingNoteIDs = [row.noteID]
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
            Button("Edit / Preview", systemImage: "pencil") {
                inspected = InspectedRow(noteID: row.noteID, cardID: row.id)
            }
            Divider()
            CardStateMenuItems(rows: [row]) { action in
                Task { await model.apply(action, to: [row.id]) }
            }
            Divider()
            Button("Delete Note", systemImage: "trash", role: .destructive) {
                deletingNoteIDs = [row.noteID]
            }
        }
    }

    @ViewBuilder
    private func noteRowView(_ row: NoteBrowserRow) -> some View {
        Button {
            if isSelecting {
                if selectedNoteIDs.contains(row.id) {
                    selectedNoteIDs.remove(row.id)
                } else {
                    selectedNoteIDs.insert(row.id)
                }
            } else {
                inspected = InspectedRow(noteID: row.id, cardID: nil)
            }
        } label: {
            HStack(spacing: Spacing.s) {
                if isSelecting {
                    Image(systemName: selectedNoteIDs.contains(row.id) ? "checkmark.circle.fill" : "circle")
                        .foregroundStyle(selectedNoteIDs.contains(row.id) ? theme.palette.accent : theme.palette.secondaryText)
                }
                VStack(alignment: .leading, spacing: Spacing.xs) {
                    HStack {
                        Text(row.sortField)
                            .font(TypeScale.body)
                            .foregroundStyle(theme.palette.text)
                            .lineLimit(1)
                        Spacer()
                        Text("\(row.cardCount)c")
                            .font(TypeScale.caption)
                            .foregroundStyle(theme.palette.secondaryText)
                            .monospacedDigit()
                    }
                    Text("\(row.notetypeName) · \(row.deckNames.map(DeckSummary.displayName).joined(separator: ", "))")
                        .font(TypeScale.caption)
                        .foregroundStyle(theme.palette.secondaryText)
                        .lineLimit(1)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
            Button("Delete", systemImage: "trash", role: .destructive) {
                deletingNoteIDs = [row.id]
            }
        }
    }

    @ViewBuilder
    private var batchToolbarBar: some View {
        HStack {
            if model.displayMode == .cards {
                Menu {
                    ForEach(model.decks) { deck in
                        Button(deck.displayName) {
                            let ids = selectedCardIDs.sorted()
                            Task {
                                await model.changeDeck(cardIDs: ids, to: deck.id)
                                selectedCardIDs.removeAll()
                            }
                        }
                    }
                } label: {
                    Label("Deck", systemImage: "folder")
                }
                .disabled(!hasSelection || model.decks.isEmpty)
            }

            Spacer()

            Menu {
                Button("Add Tags…") {
                    batchTagsSheet = IOSBatchTagsContext(noteIDs: activeBatchNoteIDs, mode: .add)
                }
                Button("Remove Tags…") {
                    batchTagsSheet = IOSBatchTagsContext(noteIDs: activeBatchNoteIDs, mode: .remove)
                }
            } label: {
                Label("Tags", systemImage: "tag")
            }
            .disabled(!hasSelection)

            Spacer()

            Menu {
                if model.displayMode == .cards {
                    let chosen = model.rows.filter { selectedCardIDs.contains($0.id) }
                    CardStateMenuItems(rows: chosen) { action in
                        let ids = selectedCardIDs.sorted()
                        Task { await model.apply(action, to: ids) }
                    }
                    Button("Forget (Reset to New)") {
                        let ids = selectedCardIDs.sorted()
                        Task { await model.forgetCards(ids) }
                    }
                    Button("Reposition New Cards…") {
                        repositionCardIDs = selectedCardIDs.sorted()
                    }
                    Divider()
                }
                Button("Find and Replace…") {
                    findReplaceNoteIDs = activeBatchNoteIDs
                }
                if model.client is any MataLayerClient {
                    Button("Change Note Type…") {
                        changeNotetypeNoteIDs = activeBatchNoteIDs
                    }
                }
            } label: {
                Label("More", systemImage: "ellipsis.circle")
            }
            .disabled(!hasSelection)

            Spacer()

            Button(role: .destructive) {
                deletingNoteIDs = activeBatchNoteIDs
            } label: {
                Label("Delete", systemImage: "trash")
            }
            .disabled(!hasSelection)
        }
        .font(TypeScale.caption)
        .padding(.horizontal, Spacing.m)
        .padding(.vertical, Spacing.s)
        .background(.bar)
    }

    public var body: some View {
        VStack(spacing: 0) {
            filterChipBar
            Divider()
            List {
                if model.displayMode == .cards && !model.rows.isEmpty {
                    Section {
                        ForEach(model.rows) { row in
                            cardRowView(row)
                        }
                    } header: {
                        Text("\(model.totalCount) \(model.totalCount == 1 ? "card" : "cards")")
                            .accessibilityIdentifier("browser.count")
                    }
                } else if model.displayMode == .notes && !model.noteRows.isEmpty {
                    Section {
                        ForEach(model.noteRows) { row in
                            noteRowView(row)
                        }
                    } header: {
                        Text("\(model.totalCount) \(model.totalCount == 1 ? "note" : "notes")")
                            .accessibilityIdentifier("browser.count")
                    }
                }
            }
            if isSelecting {
                Divider()
                batchToolbarBar
            }
        }
        .searchable(text: $model.query, prompt: "Search text or deck:Japanese is:due")
        .searchSuggestions {
            ForEach(model.suggestions, id: \.self) { suggestion in
                Text(suggestion).searchCompletion(suggestion)
            }
        }
        .onSubmit(of: .search) { Task { await model.search() } }
        .onChange(of: model.query) { _, _ in model.scheduleSearch() }
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button(isSelecting ? "Done" : "Select") {
                    isSelecting.toggle()
                    if !isSelecting {
                        selectedCardIDs.removeAll()
                        selectedNoteIDs.removeAll()
                    }
                }
                .accessibilityIdentifier("browser.select")
            }
            ToolbarItem(placement: .primaryAction) {
                Menu {
                    Picker("Mode", selection: $model.displayMode) {
                        ForEach(BrowserDisplayMode.allCases) { mode in
                            Text(mode.rawValue).tag(mode)
                        }
                    }
                    Divider()
                    Menu("Sort By") {
                        sortOption("Sort Field", .sortField)
                        sortOption("Deck", .deck)
                        sortOption("Due", .due)
                        sortOption("Interval", .interval)
                        sortOption("Modified", .modified)
                        sortOption("Lapses", .lapses)
                        Divider()
                        Button(model.sortOrder == .ascending ? "Order: Ascending" : "Order: Descending") {
                            model.sortOrder = model.sortOrder == .ascending ? .descending : .ascending
                            Task { await model.search() }
                        }
                    }
                    if !model.query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        Button("Save Current Search…", systemImage: "bookmark") {
                            newSavedSearchName = model.query
                            showingSaveSearch = true
                        }
                    }
                    if !model.savedSearches.isEmpty {
                        Menu("Saved Searches") {
                            ForEach(model.savedSearches) { saved in
                                Button(saved.name) {
                                    model.query = saved.query
                                    Task { await model.search() }
                                }
                            }
                        }
                    }
                } label: {
                    Label("Options", systemImage: "line.3.horizontal.decrease.circle")
                }
                .accessibilityIdentifier("browser.options")
            }
        }
        .onChange(of: model.displayMode) { _, _ in
            selectedCardIDs.removeAll()
            selectedNoteIDs.removeAll()
            Task { await model.search() }
        }
        .overlay {
            if let error = model.lastError {
                ContentUnavailableView("Search failed", systemImage: "magnifyingglass", description: Text(error))
            } else if model.isSearching && model.rows.isEmpty && model.noteRows.isEmpty {
                ProgressView()
            } else if model.rows.isEmpty && model.noteRows.isEmpty {
                ContentUnavailableView.search(text: model.query)
            }
        }
        .sheet(item: $inspected) { item in
            NavigationStack {
                CardInspectorView(
                    noteID: item.noteID,
                    cardID: item.cardID,
                    client: model.client,
                    onChanged: { Task { await model.search() } },
                    onDeleted: {
                        inspected = nil
                        Task { await model.search() }
                    }
                )
                .navigationTitle("Card")
                .inlineNavigationTitle()
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Done") { inspected = nil }
                    }
                }
            }
        }
        .sheet(item: $batchTagsSheet) { ctx in
            BatchTagsSheet(noteIDs: ctx.noteIDs, mode: ctx.mode, client: model.client) {
                Task {
                    await model.loadMetadata()
                    await model.search()
                }
            }
        }
        .sheet(isPresented: Binding(
            get: { findReplaceNoteIDs != nil },
            set: { if !$0 { findReplaceNoteIDs = nil } }
        )) {
            if let ids = findReplaceNoteIDs {
                FindReplaceSheet(noteIDs: ids, fieldNames: model.allFieldNames, client: model.client) {
                    Task { await model.search() }
                }
            }
        }
        .sheet(isPresented: Binding(
            get: { changeNotetypeNoteIDs != nil },
            set: { if !$0 { changeNotetypeNoteIDs = nil } }
        )) {
            if let client = model.client as? any MataLayerClient, let ids = changeNotetypeNoteIDs {
                ChangeNotetypeSheet(noteIDs: ids, client: client) {
                    Task {
                        await model.loadMetadata()
                        await model.search()
                    }
                }
            }
        }
        .sheet(isPresented: Binding(
            get: { repositionCardIDs != nil },
            set: { if !$0 { repositionCardIDs = nil } }
        )) {
            if let ids = repositionCardIDs {
                RepositionCardsSheet(cardIDs: ids, client: model.client) {
                    Task { await model.search() }
                }
            }
        }
        .alert("Save Search", isPresented: $showingSaveSearch) {
            TextField("Name", text: $newSavedSearchName)
            Button("Save") { model.saveCurrentSearch(named: newSavedSearchName) }
            Button("Cancel", role: .cancel) {}
        }
        .alert(
            deletingNoteIDs.count > 1 ? "Delete \(deletingNoteIDs.count) Notes?" : "Delete Note?",
            isPresented: Binding(
                get: { !deletingNoteIDs.isEmpty },
                set: { if !$0 { deletingNoteIDs = [] } }
            )
        ) {
            Button("Delete", role: .destructive) {
                let ids = deletingNoteIDs
                deletingNoteIDs = []
                selectedCardIDs.removeAll()
                selectedNoteIDs.removeAll()
                Task { await model.deleteNotes(ids) }
            }
            Button("Cancel", role: .cancel) { deletingNoteIDs = [] }
        } message: {
            Text("The selected notes and their cards will be moved to Recently Deleted.")
        }
        .task {
            await model.loadMetadata()
            await model.search()
        }
    }

    private func sortOption(_ label: String, _ field: BrowserSortField) -> some View {
        Button {
            model.sortField = field
            Task { await model.search() }
        } label: {
            if model.sortField == field {
                Label(label, systemImage: "checkmark")
            } else {
                Text(label)
            }
        }
    }
}
