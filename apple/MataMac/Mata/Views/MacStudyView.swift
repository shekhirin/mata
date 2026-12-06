import SwiftUI
import MataUI

/// Keyboard-first study screen. Reuses MataUI's session model, key map and card renderers,
/// and adds what only the Mac app has: the note editor sheet (E) and a way back (Esc).
struct MacStudyView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.mataTheme) private var theme
    @Environment(\.scenePhase) private var scenePhase
    @State private var session: StudySessionViewModel?
    @State private var audio: AudioPlaybackController?
    @FocusState private var focused: Bool
    let deckID: DeckID

    var body: some View {
        Group {
            if let session, let audio, let client = model.client {
                screen(session: session, client: client)
                    .environment(audio)
                    .stopsAudio(audio, when: session.phase)
            } else {
                ProgressView()
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(theme.palette.background)
        .onDisappear { Task { await model.syncAutomatically() } }
        .onChange(of: scenePhase) { _, phase in session?.setOnScreen(phase == .active) }
        .task {
            guard session == nil, let client = model.client else { return }
            let study = StudySessionViewModel(deckID: deckID, client: client)
            study.setOnScreen(scenePhase == .active)
            study.feedback = model
            session = study
            audio = AudioPlaybackController(client: client)
            await study.start()
            focused = true
        }
    }

    private func screen(session: StudySessionViewModel, client: any MataCoreClient) -> some View {
        @Bindable var session = session
        return VStack(spacing: 0) {
            card(session: session, client: client)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .overlay(alignment: .top) {
                    LeechNoticeView(notice: session.leechNotice)
                        .padding(.top, Spacing.s)
                }
            if model.preferences.showsStudyButtons {
                controls(session: session)
                    .padding(Spacing.m)
            }
            footer(session: session)
        }
        .focusable()
        .focused($focused)
        .focusEffectDisabled()
        .onKeyPress { press in
            if press.key == .escape {
                model.studyingDeckID = nil
                return .handled
            }
            let command = StudyKeyMap.command(
                forKey: press.characters,
                command: press.modifiers.contains(.command),
                phase: session.phase,
                buttons: model.preferences.answerButtons
            )
            guard let command else { return .ignored }
            Task { await session.handle(command) }
            return .handled
        }
        .sheet(item: editingNote(session)) { item in
            NoteEditorSheet(noteID: item.id) {
                // Re-render the current card with the edited fields.
                Task { await session.start() }
            }
            .environment(model)
        }
        .toolbar {
            ToolbarItem(placement: .navigation) {
                Button { model.studyingDeckID = nil } label: { Label("Decks", systemImage: "chevron.backward") }
                    .help("Back to the deck overview (Esc)")
            }
            ToolbarItem {
                Button { Task { await session.undo() } } label: { Label("Undo", systemImage: "arrow.uturn.backward") }
                    .disabled(!session.canUndo)
                    .help("Undo the last answer (⌘Z)")
                    .accessibilityIdentifier("study.undo")
            }
            if session.phase.shownCard != nil {
                ToolbarItem {
                    Button {
                        Task { await session.handle(.edit) }
                    } label: {
                        Label("Edit", systemImage: "pencil")
                    }
                    .help("Edit Note (E)")
                    .accessibilityIdentifier("study.edit")
                }
                ToolbarItem {
                    Menu {
                        Button("Bury Card (-)", systemImage: "eye.slash") {
                            Task { await session.handle(.bury) }
                        }
                        Button("Suspend Card (@)", systemImage: "pause.circle") {
                            Task { await session.handle(.suspend) }
                        }
                        Divider()
                        Menu("Flag") {
                            Button("No Flag") { Task { await session.handle(.flag(.none)) } }
                            ForEach(CardFlag.flags) { flag in
                                Button(flag.label) { Task { await session.handle(.flag(flag)) } }
                            }
                        }
                    } label: {
                        Label("Card", systemImage: "ellipsis.circle")
                    }
                    .accessibilityIdentifier("study.cardMenu")
                }
            }
        }
    }

    @ViewBuilder
    private func card(session: StudySessionViewModel, client: any MataCoreClient) -> some View {
        switch session.phase {
        case .idle, .loading:
            ProgressView()
        case .question(let card, _), .answer(let card, _), .advancing(let card, _):
            let side = session.phase.shownSide ?? .question
            // Same identity while `.advancing` holds the card, so it is not rebuilt.
            CardView(card: card, side: side, registry: model.rendering?.registry ?? CardRendererRegistry(), client: client)
                .id(side == .question ? "q\(card.id)" : "a\(card.id)")
                .accessibilityElement(children: .contain)
                .accessibilityIdentifier(side == .question ? "study.question" : "study.answer")
                .accessibilityValue("\(card.id)")
        case .finished:
            VStack(spacing: Spacing.s) {
                Image(systemName: "checkmark.circle").font(.system(size: 40))
                Text("Done for now").font(TypeScale.title)
            }
            .accessibilityIdentifier("study.finished")
        case .failed(let message):
            Text(message).foregroundStyle(theme.palette.secondaryText)
        }
    }

    @ViewBuilder
    private func controls(session: StudySessionViewModel) -> some View {
        // `.advancing` keeps the held side's controls (they do nothing until the next card).
        switch (session.phase.shownCard, session.phase.shownSide) {
        case (_, .question):
            Button("Show Answer") { session.reveal() }
                .buttonStyle(StudyButtonStyle(.reveal))
                .accessibilityIdentifier("study.reveal")
        case (let card?, .answer):
            HStack(spacing: Spacing.s) {
                let buttons = model.preferences.answerButtons
                ForEach(Array(buttons.ratings.enumerated()), id: \.element) { index, rating in
                    Button {
                        Task { await session.answer(rating) }
                    } label: {
                        // The key that answers with this button (1–2 or 1–4).
                        RatingLabel("\(rating.label) (\(buttons == .two ? index + 1 : rating.rawValue))", interval: card.nextIntervals[rating])
                    }
                    .buttonStyle(StudyButtonStyle(.rating(rating)))
                    .accessibilityIdentifier("study.rate.\(rating.rawValue)")
                }
            }
        default:
            EmptyView()
        }
    }

    private func footer(session: StudySessionViewModel) -> some View {
        HStack {
            StudyCountsView(session.remaining, join: session.reviewJoin)
            Text("\(session.reviewedCount) reviewed")
                .accessibilityIdentifier("study.reviewedCount")
            Spacer()
            if let error = session.lastError {
                Text(error).lineLimit(1)
            }
            Text("Space reveal · \(model.preferences.answerButtons.keyRangeHint) answer · ⌘Z undo · E edit · Esc decks")
                .accessibilityIdentifier("study.keyHints")
        }
        .font(.caption)
        .foregroundStyle(theme.palette.secondaryText)
        .padding(.horizontal, Spacing.m)
        .padding(.bottom, Spacing.s)
    }

    private func editingNote(_ session: StudySessionViewModel) -> Binding<EditedNote?> {
        Binding(
            get: { session.editingNoteID.map(EditedNote.init) },
            set: { session.editingNoteID = $0?.id }
        )
    }
}

struct EditedNote: Identifiable {
    let id: NoteID
}
