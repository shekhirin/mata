import Foundation
import Observation

/// What the user asked the study screen to do, independent of input device.
public enum StudyCommand: Sendable, Hashable {
    case reveal
    case answer(Rating)
    case undo
    case edit
    case bury
    case suspend
    /// Sets the flag, or clears it when the card already has it (Anki's toggle).
    case flag(CardFlag)
}

/// How long the shown card has been answered, which becomes Anki's `revlog.time` and an
/// input of the RWKV scheduler. Time with the study screen away (app in the background,
/// window minimized) is not spent answering, so the timer stops for it.
public enum AnswerTimer: Sendable, Hashable {
    case running(since: Date, counted: TimeInterval)
    case paused(counted: TimeInterval)

    static func started(at date: Date, onScreen: Bool) -> AnswerTimer {
        onScreen ? .running(since: date, counted: 0) : .paused(counted: 0)
    }

    /// A clock stepping backwards adds nothing rather than taking counted time away.
    func counted(at date: Date) -> TimeInterval {
        switch self {
        case .running(let since, let counted): counted + max(0, date.timeIntervalSince(since))
        case .paused(let counted): counted
        }
    }

    func onScreen(_ onScreen: Bool, at date: Date) -> AnswerTimer {
        switch (self, onScreen) {
        case (.running, false): .paused(counted: counted(at: date))
        case (.paused(let counted), true): .running(since: date, counted: counted)
        case (.running, true), (.paused, false): self
        }
    }
}

/// Review session state. Each phase carries only what it owns, so e.g. answering
/// without a revealed card is unrepresentable.
public enum StudyPhase: Sendable, Hashable {
    case idle
    case loading
    case question(StudyCard, timer: AnswerTimer)
    case answer(StudyCard, timer: AnswerTimer)
    /// An answer, undo or re-render is in flight. The card stays on screen exactly as it
    /// was until the next one is ready, so moving between cards never flashes a spinner
    /// or toggles the toolbar; no command applies to it meanwhile.
    case advancing(StudyCard, side: CardSide)
    case finished
    case failed(String)

    /// The card commands act on.
    public var card: StudyCard? {
        switch self {
        case .question(let card, _), .answer(let card, _): card
        case .idle, .loading, .advancing, .finished, .failed: nil
        }
    }

    /// The card on screen, including one being replaced.
    public var shownCard: StudyCard? {
        switch self {
        case .question(let card, _), .answer(let card, _), .advancing(let card, _): card
        case .idle, .loading, .finished, .failed: nil
        }
    }

    /// The on-screen side, which `.advancing` keeps.
    public var shownSide: CardSide? {
        switch self {
        case .question: .question
        case .answer: .answer
        case .advancing(_, let side): side
        case .idle, .loading, .finished, .failed: nil
        }
    }

    /// The same phase with its answer timer, if it has one, passed through `change`.
    func retimed(_ change: (AnswerTimer) -> AnswerTimer) -> StudyPhase {
        switch self {
        case .question(let card, let timer): .question(card, timer: change(timer))
        case .answer(let card, let timer): .answer(card, timer: change(timer))
        case .idle, .loading, .advancing, .finished, .failed: self
        }
    }

    /// What is on screen held still while the next card loads (`.loading` if nothing is).
    var held: StudyPhase {
        guard let card = shownCard, let side = shownSide else { return .loading }
        return .advancing(card, side: side)
    }
}

/// Platform hook for haptic feedback; iOS wires it to `UIImpactFeedbackGenerator`.
@MainActor
public protocol StudyFeedback: AnyObject {
    func didAnswer(_ rating: Rating)
    func didUndo()
}

@MainActor
@Observable
public final class StudySessionViewModel {
    public private(set) var phase: StudyPhase = .idle
    public private(set) var reviewedCount = 0
    /// What is left of today's queue (the shown card included); kept while the next card
    /// loads so the counts do not flicker.
    public private(set) var remaining: StudyCounts
    /// Reviews the last answer added to the queue, shown beside the review count.
    public private(set) var reviewJoin: ReviewJoin?
    /// Set when the last answer triggered a leech, shown briefly on screen.
    public private(set) var leechNotice: LeechNotice?
    /// Set when the user asks to edit the current note; the view presents the editor.
    public var editingNoteID: NoteID?
    public var lastError: String?

    public let scope: StudyScope
    private let client: any MataCoreClient
    private let now: @Sendable () -> Date
    public weak var feedback: (any StudyFeedback)?
    /// Whether the user can see the study screen; the answer timer runs only while so.
    private var onScreen = true

    /// `initialCounts` are shown until the first card arrives: the counts the screen that
    /// opened the session already showed. The iOS 26 toolbar sizes its subtitle for the
    /// counts it first lays out and keeps that size until the push transition ends, so
    /// starting from zeros clips "20 3 669" to "2 3 6" for the length of the transition.
    public init(
        scope: StudyScope,
        client: any MataCoreClient,
        initialCounts: StudyCounts = StudyCounts(),
        now: @escaping @Sendable () -> Date = { Date() }
    ) {
        self.scope = scope
        self.client = client
        self.remaining = initialCounts
        self.now = now
    }

    public convenience init(deckID: DeckID, client: any MataCoreClient, now: @escaping @Sendable () -> Date = { Date() }) {
        self.init(scope: .deck(deckID), client: client, now: now)
    }

    public var canUndo: Bool { reviewedCount > 0 }

    /// The view reports when the study screen leaves or returns (scene phase), so the
    /// answer timer counts only time the card could be seen.
    public func setOnScreen(_ onScreen: Bool) {
        guard onScreen != self.onScreen else { return }
        self.onScreen = onScreen
        phase = phase.retimed { $0.onScreen(onScreen, at: now()) }
    }

    /// `phase` as it was before a failed transition, its timer following the screen
    /// since then.
    private func restore(_ previous: StudyPhase) {
        phase = previous.retimed { $0.onScreen(onScreen, at: now()) }
    }

    public func start() async {
        phase = phase.held
        await loadNext()
    }

    public func handle(_ command: StudyCommand) async {
        switch command {
        case .reveal: reveal()
        case .answer(let rating): await answer(rating)
        case .undo: await undo()
        case .edit: editingNoteID = phase.card?.noteID
        case .bury: await hide { try await $0.buryCards($1) }
        case .suspend: await hide { try await $0.suspendCards($1) }
        case .flag(let flag): await toggleFlag(flag)
        }
    }

    /// Takes the shown card out of today's queue and moves on. Not an undoable review:
    /// undo still steps back through answers only.
    private func hide(_ action: (any MataCoreClient, [CardID]) async throws -> Int) async {
        guard let card = phase.card else { return }
        let previous = phase
        phase = phase.held
        do {
            _ = try await action(client, [card.id])
            await loadNext()
        } catch {
            lastError = String(describing: error)
            restore(previous)
        }
    }

    private func toggleFlag(_ flag: CardFlag) async {
        guard let card = phase.card else { return }
        let next = card.flag == flag ? CardFlag.none : flag
        do {
            _ = try await client.setFlag(next, on: [card.id])
        } catch {
            lastError = String(describing: error)
            return
        }
        // The card stays on screen; only its flag changed. The phase may have moved on
        // while the flag was written, so only the same card is updated.
        switch phase {
        case .question(var shown, let timer) where shown.id == card.id:
            shown.flag = next
            phase = .question(shown, timer: timer)
        case .answer(var shown, let timer) where shown.id == card.id:
            shown.flag = next
            phase = .answer(shown, timer: timer)
        default:
            break
        }
    }

    public func reveal() {
        guard case .question(let card, let timer) = phase else { return }
        phase = .answer(card, timer: timer)
    }

    public func answer(_ rating: Rating) async {
        guard case .answer(let card, let timer) = phase else { return }
        let previous = phase
        // Leave the answer phase before awaiting so a double key press cannot
        // answer the same card twice.
        phase = phase.held
        let elapsed = Int64(timer.counted(at: now()) * 1000)
        do {
            let outcome = try await client.answer(card: card.id, rating: rating, timeTakenMs: elapsed)
            reviewedCount += 1
            leechNotice = outcome.leech.map { LeechNotice(action: $0, answer: reviewedCount) }
            feedback?.didAnswer(rating)
            let before = remaining.reviewCount
            await loadNext()
            // The answered card leaves the review count whatever the rating (a lapse moves
            // it to learning), so anything above that joined.
            let joined = remaining.reviewCount - (before - (card.kind == .review ? 1 : 0))
            reviewJoin = joined > 0 ? ReviewJoin(count: joined, answer: reviewedCount) : nil
        } catch {
            lastError = String(describing: error)
            restore(previous)
        }
    }

    public func undo() async {
        // One transition at a time: an undo mid-answer would race the answer.
        if case .advancing = phase { return }
        guard canUndo else { return }
        let previous = phase
        phase = phase.held
        do {
            _ = try await client.undoLastReview()
            reviewedCount -= 1
            reviewJoin = nil
            leechNotice = nil
            feedback?.didUndo()
            await loadNext()
        } catch {
            lastError = String(describing: error)
            restore(previous)
        }
    }

    /// Re-renders after the note behind the shown card was edited. The card was not
    /// answered, so the queue still yields it first.
    public func reloadCurrent() async {
        guard phase.card != nil else { return }
        phase = phase.held
        await loadNext()
    }

    /// Replaces the held card (or spinner) with the next card; callers set `phase.held`.
    private func loadNext() async {
        do {
            if let card = try await client.nextCard(in: scope) {
                remaining = card.remaining
                phase = .question(card, timer: .started(at: now(), onScreen: onScreen))
            } else {
                remaining = StudyCounts()
                phase = .finished
            }
        } catch {
            phase = .failed(String(describing: error))
        }
    }
}

/// Keyboard mapping (macOS): Space reveals then answers Good, 1–4 rate, ⌘Z undoes,
/// E edits, - buries, @ suspends, ⌘1–⌘7 toggle a flag — the same keys Anki desktop uses
/// so muscle memory carries over. With two buttons, 1 fails and 2/3 pass (the second
/// button is Good).
public enum StudyKeyMap {
    public static func command(
        forKey key: String,
        command commandModifier: Bool,
        phase: StudyPhase,
        buttons: AnswerButtons = .four
    ) -> StudyCommand? {
        let key = key.lowercased()
        if commandModifier {
            if key == "z" { return .undo }
            guard phase.card != nil, let digit = Int(key), let flag = CardFlag(rawValue: digit), flag != .none
            else { return nil }
            return .flag(flag)
        }
        switch (key, phase) {
        case ("-", .question), ("-", .answer):
            return .bury
        case ("@", .question), ("@", .answer):
            return .suspend
        case (" ", .question), ("\r", .question):
            return .reveal
        case (" ", .answer), ("\r", .answer):
            return .answer(.good)
        case ("e", .question), ("e", .answer):
            return .edit
        case (_, .answer):
            guard let digit = Int(key) else { return nil }
            switch buttons {
            case .four:
                return Rating(rawValue: digit).map(StudyCommand.answer)
            case .two:
                switch digit {
                case 1: return .answer(.again)
                case 2, 3: return .answer(.good)
                default: return nil
                }
            }
        default:
            return nil
        }
    }
}

/// Tap zones (iOS), as in AnkiMobile: a tap anywhere on the question shows the answer;
/// on the answer the left half fails (Again) and the right half passes (Good).
/// `x` is the tap's horizontal position as a fraction of the card width.
public enum StudyTapZone {
    public static func command(x: Double, phase: StudyPhase) -> StudyCommand? {
        switch phase {
        case .question: .reveal
        case .answer: x < 0.5 ? .answer(.again) : .answer(.good)
        default: nil
        }
    }
}

/// Swipe mapping (iOS): horizontal swipes are the two most common answers.
public enum StudySwipe: Sendable, Hashable {
    case left
    case right
    case up
    case down

    public func command(phase: StudyPhase, buttons: AnswerButtons = .four) -> StudyCommand? {
        switch (self, phase) {
        case (_, .question): .reveal
        case (.left, .answer): .answer(.again)
        case (.right, .answer): .answer(.good)
        case (.up, .answer): buttons == .four ? .answer(.easy) : nil
        case (.down, .answer): buttons == .four ? .answer(.hard) : nil
        default: nil
        }
    }
}
