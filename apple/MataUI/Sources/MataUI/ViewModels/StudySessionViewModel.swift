import Foundation
import Observation

/// What the user asked the study screen to do, independent of input device.
public enum StudyCommand: Sendable, Hashable {
    case reveal
    case answer(Rating)
    case undo
    case edit
}

/// Review session state. Each phase carries only what it owns, so e.g. answering
/// without a revealed card is unrepresentable.
public enum StudyPhase: Sendable, Hashable {
    case idle
    case loading
    case question(StudyCard, shownAt: Date)
    case answer(StudyCard, shownAt: Date)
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
    public private(set) var remaining = StudyCounts()
    /// Set when the user asks to edit the current note; the view presents the editor.
    public var editingNoteID: NoteID?
    public var lastError: String?

    public let deckID: DeckID
    private let client: any MataCoreClient
    private let now: @Sendable () -> Date
    public weak var feedback: (any StudyFeedback)?

    public init(deckID: DeckID, client: any MataCoreClient, now: @escaping @Sendable () -> Date = { Date() }) {
        self.deckID = deckID
        self.client = client
        self.now = now
    }

    public var canUndo: Bool { reviewedCount > 0 }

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
        }
    }

    public func reveal() {
        guard case .question(let card, let shownAt) = phase else { return }
        phase = .answer(card, shownAt: shownAt)
    }

    public func answer(_ rating: Rating) async {
        guard case .answer(let card, let shownAt) = phase else { return }
        // Leave the answer phase before awaiting so a double key press cannot
        // answer the same card twice.
        phase = phase.held
        let elapsed = max(0, Int64(now().timeIntervalSince(shownAt) * 1000))
        do {
            _ = try await client.answer(card: card.id, rating: rating, timeTakenMs: elapsed)
            reviewedCount += 1
            feedback?.didAnswer(rating)
            await loadNext()
        } catch {
            lastError = String(describing: error)
            phase = .answer(card, shownAt: shownAt)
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
            feedback?.didUndo()
            await loadNext()
        } catch {
            lastError = String(describing: error)
            phase = previous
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
            if let card = try await client.nextCard(in: deckID) {
                remaining = card.remaining
                phase = .question(card, shownAt: now())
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
/// E edits — the same keys Anki desktop uses so muscle memory carries over. With two
/// buttons, 1 fails and 2/3 pass (the second button is Good).
public enum StudyKeyMap {
    public static func command(
        forKey key: String,
        command commandModifier: Bool,
        phase: StudyPhase,
        buttons: AnswerButtons = .four
    ) -> StudyCommand? {
        let key = key.lowercased()
        if commandModifier {
            return key == "z" ? .undo : nil
        }
        switch (key, phase) {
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
