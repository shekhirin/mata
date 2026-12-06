import Foundation

// Value types mirror the public records of `mata-core`, `mata-scheduler` and
// `mata-ankiconnect` so the UniFFI bridge can map them field-for-field. Ids are
// `Int64` because Anki ids are epoch-millisecond `i64`s.

public typealias DeckID = Int64
public typealias NoteID = Int64
public typealias CardID = Int64
public typealias NotetypeID = Int64

/// Mirrors `mata_scheduler::Rating`; raw values are Anki's revlog `ease`.
public enum Rating: Int, Sendable, CaseIterable, Hashable, Codable {
    case again = 1
    case hard = 2
    case good = 3
    case easy = 4

    public var label: String {
        switch self {
        case .again: "Again"
        case .hard: "Hard"
        case .good: "Good"
        case .easy: "Easy"
        }
    }
}

/// Mirrors `mata_core::TemplateSpec`.
public struct TemplateSpec: Sendable, Hashable, Codable {
    public var name: String
    public var qfmt: String
    public var afmt: String

    public init(name: String, qfmt: String, afmt: String) {
        self.name = name
        self.qfmt = qfmt
        self.afmt = afmt
    }
}

/// Mirrors `mata_core::NotetypeRecord` plus the notetype CSS the web renderer needs.
public struct Notetype: Sendable, Hashable, Codable, Identifiable {
    public var id: NotetypeID
    public var name: String
    public var fields: [String]
    /// Anki's stable field ids, parallel to `fields`; nil for fields without one.
    public var fieldIDs: [Int64?]
    public var templates: [TemplateSpec]
    public var css: String
    /// The core's vocab reader for this notetype ("Lapis"), whose notes carry a `VocabNote`.
    public var vocabKind: String?

    public init(
        id: NotetypeID, name: String, fields: [String], fieldIDs: [Int64?]? = nil,
        templates: [TemplateSpec], css: String = "", vocabKind: String? = nil
    ) {
        self.vocabKind = vocabKind
        precondition(fieldIDs.map { $0.count == fields.count } ?? true, "fieldIDs must parallel fields")
        self.id = id
        self.name = name
        self.fields = fields
        self.fieldIDs = fieldIDs ?? Array(repeating: nil, count: fields.count)
        self.templates = templates
        self.css = css
    }

    /// The stable id of the field at `index`; nil when it has none.
    public func fieldID(at index: Int) -> Int64? {
        fieldIDs.indices.contains(index) ? fieldIDs[index] : nil
    }
}

/// A deck row for the deck list: `mata_core::DeckRecord` plus today's queue counts.
public struct DeckSummary: Sendable, Hashable, Codable, Identifiable {
    public var id: DeckID
    /// Full `Parent::Child` name, as stored by Anki.
    public var name: String
    public var newCount: Int
    public var learnCount: Int
    public var reviewCount: Int
    /// Cards in the deck and its subdecks.
    public var cardCount: Int
    /// This deck's own pause mark; subdecks follow it (see `isPaused(in:)`).
    public var isPaused: Bool
    /// New cards per day in force today; `nil` for filtered decks.
    public var newPerDay: Int?

    public init(
        id: DeckID,
        name: String,
        newCount: Int,
        learnCount: Int,
        reviewCount: Int,
        cardCount: Int = 0,
        isPaused: Bool = false,
        newPerDay: Int? = nil
    ) {
        self.id = id
        self.name = name
        self.newCount = newCount
        self.learnCount = learnCount
        self.reviewCount = reviewCount
        self.cardCount = cardCount
        self.isPaused = isPaused
        self.newPerDay = newPerDay
    }

    public var dueCount: Int { newCount + learnCount + reviewCount }

    public var counts: StudyCounts {
        StudyCounts(newCount: newCount, learnCount: learnCount, reviewCount: reviewCount)
    }

    /// The last path component, as shown inside its parent.
    public var title: String { pathComponents.last ?? name }

    /// Left out of today's collection study: paused itself or under a paused deck.
    public func isPaused(in decks: [DeckSummary]) -> Bool {
        decks.contains { $0.isPaused && isWithin($0) }
    }

    /// Direct subdecks, in Anki's order.
    public func children(in decks: [DeckSummary]) -> [DeckSummary] {
        let depth = pathComponents.count
        return decks
            .filter { $0.pathComponents.count == depth + 1 && $0.isWithin(self) }
            .sorted { $0.pathComponents.lexicographicallyPrecedes($1.pathComponents) }
    }

    /// Top-level decks, in Anki's order.
    public static func topLevel(in decks: [DeckSummary]) -> [DeckSummary] {
        decks.filter(\.isTopLevel).sorted { $0.pathComponents.lexicographicallyPrecedes($1.pathComponents) }
    }

    /// Anki separates deck hierarchy levels with `::`.
    public var pathComponents: [String] { name.components(separatedBy: "::") }

    /// The full path as people read it, `日本語 › 文法 › N3` for `日本語::文法::N3`.
    /// Typed names (rename, new deck) keep Anki's `::`.
    public var displayName: String { Self.displayName(name) }

    /// `displayName` for a raw Anki deck name, such as a browser row's.
    public static func displayName(_ name: String) -> String {
        name.components(separatedBy: "::").joined(separator: " › ")
    }

    /// The parents' path above `title`, or nil at the top level.
    public var parentDisplayName: String? {
        isTopLevel ? nil : pathComponents.dropLast().joined(separator: " › ")
    }

    /// Anki's built-in deck (id 1): deleting it empties it and restores its name instead;
    /// the deck list then hides it, as Anki's does, until cards land in it again.
    public var isDefault: Bool { id == 1 }

    public var isTopLevel: Bool { pathComponents.count == 1 }

    /// Whether `self` is `other` or one of its subdecks.
    public func isWithin(_ other: DeckSummary) -> Bool {
        pathComponents.starts(with: other.pathComponents)
    }

    /// Decks `self` can move under: not itself or its own subdecks (Anki refuses those),
    /// and not its current parent (nothing would change).
    public func moveTargets(in decks: [DeckSummary]) -> [DeckSummary] {
        let parent = Array(pathComponents.dropLast())
        return decks.filter { !$0.isWithin(self) && $0.pathComponents != parent }
    }
}

/// Mirrors `mata_core::RemoveDecksReport`.
public struct DeckDeletion: Sendable, Hashable {
    /// Subdecks included; an emptied Default deck is not counted.
    public var removedDecks: Int
    public var removedCards: Int

    public init(removedDecks: Int, removedCards: Int) {
        self.removedDecks = removedDecks
        self.removedCards = removedCards
    }
}

/// Mirrors `mata_core::NoteRecord` (fields are ordered like the notetype's fields).
public struct Note: Sendable, Hashable, Codable, Identifiable {
    public var id: NoteID
    public var notetypeID: NotetypeID
    public var fields: [String]
    public var tags: [String]

    public init(id: NoteID, notetypeID: NotetypeID, fields: [String], tags: [String]) {
        self.id = id
        self.notetypeID = notetypeID
        self.fields = fields
        self.tags = tags
    }
}

/// Today's study counts for a deck tree, as its queue would present them: under
/// RWKV-Instant reviews are the cards below their target recall now, so one answer can
/// move the count by more than one.
public struct StudyCounts: Sendable, Hashable, Codable {
    public var newCount: Int
    public var learnCount: Int
    public var reviewCount: Int

    public init(newCount: Int = 0, learnCount: Int = 0, reviewCount: Int = 0) {
        self.newCount = newCount
        self.learnCount = learnCount
        self.reviewCount = reviewCount
    }

    public var total: Int { newCount + learnCount + reviewCount }
}

/// Which of today's counts a queued card belongs to.
public enum StudyCardKind: Sendable, Hashable {
    case new, learning, review
}

/// Reviews that joined the queue with the last answer: RWKV-Instant re-ranks after every
/// answer, and an answer can pull related cards under their desired retention.
public struct ReviewJoin: Sendable, Hashable {
    public var count: Int
    /// The answer that caused it, so two equal joins in a row still read as new.
    public var answer: Int
}

/// Action taken when a card crosses its deck preset's leech threshold.
public enum LeechAction: Sendable, Hashable {
    case suspend
    case tagOnly
}

/// A card that just crossed its leech threshold, shown briefly on the study screen.
public struct LeechNotice: Sendable, Hashable {
    public var action: LeechAction
    /// The answer that caused it, so two leeches in a row still read as new.
    public var answer: Int

    public init(action: LeechAction, answer: Int) {
        self.action = action
        self.answer = answer
    }
}

/// "About how long" for a session, rounded to what an estimate can honestly claim: the
/// estimate is a snapshot (reviews join as the session runs), so minutes past ten round
/// to five and hours to ten minutes.
public enum StudyEstimate {
    public static func label(seconds: Int) -> String {
        let minutes = (seconds + 30) / 60
        switch minutes {
        case 0:
            return String(localized: "under a minute")
        case ..<10:
            return String(localized: "about \(minutes) min")
        case ..<58:
            return String(localized: "about \(rounded(minutes, to: 5)) min")
        default:
            let duration = Duration.seconds(rounded(minutes, to: 10) * 60)
            let text = duration.formatted(.units(allowed: [.hours, .minutes], width: .abbreviated))
            return String(localized: "about \(text)")
        }
    }

    private static func rounded(_ minutes: Int, to step: Int) -> Int {
        (minutes + step / 2) / step * step
    }
}

/// What a study session covers.
public enum StudyScope: Sendable, Hashable {
    /// Every deck not paused: Mata's daily study (Anki has no such session).
    case collection
    /// One deck and its subdecks, paused or not.
    case deck(DeckID)
}

/// Today's counts for a scope with a rough duration at the collection's mean answer time.
public struct StudyOverview: Sendable, Hashable {
    public var counts: StudyCounts
    /// `nil` before the first answer.
    public var estimatedSeconds: Int?

    public init(counts: StudyCounts, estimatedSeconds: Int?) {
        self.counts = counts
        self.estimatedSeconds = estimatedSeconds
    }
}

/// One card ready to study. `questionHTML`/`answerHTML` come from
/// `mata_core::render_template`; native renderers use `fields` instead.
/// Anki's user flag; raw values are Anki's flag numbers (the low bits of `cards.flags`).
public enum CardFlag: Int, Sendable, Hashable, CaseIterable, Identifiable {
    case none = 0
    case red
    case orange
    case green
    case blue
    case pink
    case turquoise
    case purple

    public var id: Int { rawValue }

    public var label: String {
        switch self {
        case .none: "No Flag"
        case .red: "Red"
        case .orange: "Orange"
        case .green: "Green"
        case .blue: "Blue"
        case .pink: "Pink"
        case .turquoise: "Turquoise"
        case .purple: "Purple"
        }
    }

    /// The flags a card can carry, in Anki's menu order (⌘1–⌘7).
    public static var flags: [CardFlag] { allCases.filter { $0 != .none } }
}

/// Whether a card is in its queue or hidden from study until restored (suspended) or
/// until the next study day (buried).
public enum CardVisibility: Sendable, Hashable {
    case active
    case suspended
    case buried
}

public struct StudyCard: Sendable, Hashable, Identifiable {
    public var id: CardID
    public var noteID: NoteID
    public var deckID: DeckID
    /// Template ordinal; for cloze notetypes this is the cloze number minus one.
    public var ord: Int
    public var notetype: Notetype
    public var fields: [String]
    public var tags: [String]
    public var questionHTML: String
    public var answerHTML: String
    /// Predicted interval label per rating ("10m", "4d"), as AnkiConnect `nextReviews`.
    public var nextIntervals: [Rating: String]
    /// What is left of today's queue, this card included.
    public var remaining: StudyCounts
    /// Which of the counts the card is drawn from.
    public var kind: StudyCardKind
    /// The note parsed by the core, for notes of a recognised vocab notetype.
    public var vocab: VocabNote?
    /// Why the template HTML could not be rendered (vocab notes still show natively).
    public var templateError: String?
    public var flag: CardFlag

    public init(
        id: CardID,
        noteID: NoteID,
        deckID: DeckID,
        ord: Int,
        notetype: Notetype,
        fields: [String],
        tags: [String] = [],
        questionHTML: String,
        answerHTML: String,
        nextIntervals: [Rating: String] = [:],
        remaining: StudyCounts = StudyCounts(),
        kind: StudyCardKind = .new,
        vocab: VocabNote? = nil,
        templateError: String? = nil,
        flag: CardFlag = .none
    ) {
        self.vocab = vocab
        self.templateError = templateError
        self.flag = flag
        self.id = id
        self.noteID = noteID
        self.deckID = deckID
        self.ord = ord
        self.notetype = notetype
        self.fields = fields
        self.tags = tags
        self.questionHTML = questionHTML
        self.answerHTML = answerHTML
        self.nextIntervals = nextIntervals
        self.remaining = remaining
        self.kind = kind
    }

    /// Field value by notetype field name.
    public func field(named name: String) -> String? {
        guard let index = notetype.fields.firstIndex(of: name), index < fields.count else { return nil }
        return fields[index]
    }

    /// Media files referenced by any field (`[sound:x]` and `<img src="x">`).
    public var mediaReferences: [MediaReference] {
        fields.flatMap(AnkiFieldText.mediaReferences(in:))
    }
}

public enum MediaReference: Sendable, Hashable {
    case sound(String)
    case image(String)

    public var filename: String {
        switch self {
        case .sound(let name), .image(let name): name
        }
    }
}

/// Result of committing an answer (`mata_core::ReviewLogRecord` essentials).
public struct AnswerOutcome: Sendable, Hashable {
    public var revlogID: Int64
    public var cardID: CardID
    public var rating: Rating
    /// New interval in days; negative values are seconds, as in Anki's revlog.
    public var interval: Int64
    /// Set when this answer triggered a leech on the card.
    public var leech: LeechAction?

    public init(
        revlogID: Int64,
        cardID: CardID,
        rating: Rating,
        interval: Int64,
        leech: LeechAction? = nil
    ) {
        self.revlogID = revlogID
        self.cardID = cardID
        self.rating = rating
        self.interval = interval
        self.leech = leech
    }
}

/// Result of `mata_core::Collection::undo_last_review`.
public struct UndoOutcome: Sendable, Hashable {
    public var restoredCardID: CardID
    public var removedRevlogID: Int64

    public init(restoredCardID: CardID, removedRevlogID: Int64) {
        self.restoredCardID = restoredCardID
        self.removedRevlogID = removedRevlogID
    }
}

/// Typed interpretation of Anki's overloaded `cards.due` integer.
public enum CardDueKind: Sendable, Hashable {
    case newPosition(Int64)
    case learning(Date)
    case reviewDay(daysSinceCrt: Int64, date: Date)

    public var displayText: String {
        switch self {
        case .newPosition(let pos):
            "New #\(pos)"
        case .learning(let date):
            date.formatted(date: .abbreviated, time: .shortened)
        case .reviewDay(_, let date):
            date.formatted(date: .abbreviated, time: .omitted)
        }
    }
}

/// How a browser query string is interpreted.
public enum BrowserSearchMode: Sendable, Hashable {
    case smart
    case anki
}

/// Column by which browser results are ordered.
public enum BrowserSortField: Sendable, Hashable {
    case relevance
    case sortField
    case deck
    case notetype
    case due
    case interval
    case lapses
    case reps
    case modified
    case created
    case flag
}

public enum BrowserSortOrder: Sendable, Hashable {
    case ascending
    case descending
}

public struct BrowseResult<Row: Sendable & Hashable>: Sendable, Hashable {
    public var rows: [Row]
    public var totalCount: Int

    public init(rows: [Row], totalCount: Int) {
        self.rows = rows
        self.totalCount = totalCount
    }
}

public struct DeleteNotesResult: Sendable, Hashable {
    public var deletedNotes: Int
    public var deletedCards: Int

    public init(deletedNotes: Int, deletedCards: Int) {
        self.deletedNotes = deletedNotes
        self.deletedCards = deletedCards
    }
}

public struct FindReplaceResult: Sendable, Hashable {
    public var updatedNotes: Int
    public var replacements: Int

    public init(updatedNotes: Int, replacements: Int) {
        self.updatedNotes = updatedNotes
        self.replacements = replacements
    }
}

/// Live check from `Collection::can_add_note` for empty-first-field or duplicate detection.
public struct DuplicateCheckResult: Sendable, Hashable {
    public var canAdd: Bool
    public var reason: String?

    public var isDuplicate: Bool {
        !canAdd && (reason?.localizedCaseInsensitiveContains("duplicate") ?? false)
    }

    public init(canAdd: Bool, reason: String? = nil) {
        self.canAdd = canAdd
        self.reason = reason
    }
}

/// One chronological review log entry from Anki's `revlog` table.
public struct CardReviewLogEntry: Sendable, Hashable, Identifiable {
    public var id: Int64
    public var cardID: CardID
    public var ease: Int64
    public var interval: Int64
    public var lastInterval: Int64
    public var easePermille: Int64
    public var timeMs: Int64
    public var reviewType: Int64

    public var date: Date {
        Date(timeIntervalSince1970: TimeInterval(id) / 1000.0)
    }

    public var ratingLabel: String {
        switch ease {
        case 1: "Again"
        case 2: "Hard"
        case 3: "Good"
        case 4: "Easy"
        default: "\(ease)"
        }
    }

    public var intervalLabel: String {
        if interval < 0 {
            let secs = -interval
            return secs < 60 ? "\(secs)s" : "\(secs / 60)m"
        } else if interval == 0 {
            return "—"
        } else {
            return "\(interval)d"
        }
    }

    public var durationLabel: String {
        let secs = Double(timeMs) / 1000.0
        return String(format: "%.1fs", secs)
    }

    public init(
        id: Int64,
        cardID: CardID,
        ease: Int64,
        interval: Int64,
        lastInterval: Int64,
        easePermille: Int64,
        timeMs: Int64,
        reviewType: Int64
    ) {
        self.id = id
        self.cardID = cardID
        self.ease = ease
        self.interval = interval
        self.lastInterval = lastInterval
        self.easePermille = easePermille
        self.timeMs = timeMs
        self.reviewType = reviewType
    }
}

/// Detailed card inspector data: state, names, typed due, and chronological `revlog`.
public struct CardDetail: Sendable, Hashable {
    public var cardID: CardID
    public var noteID: NoteID
    public var deckID: DeckID
    public var deckName: String
    public var notetypeName: String
    public var templateName: String
    public var dueKind: CardDueKind
    public var intervalDays: Int64
    public var easePermille: Int64
    public var reps: Int64
    public var lapses: Int64
    public var flag: CardFlag
    public var visibility: CardVisibility
    public var revlog: [CardReviewLogEntry]

    public init(
        cardID: CardID,
        noteID: NoteID,
        deckID: DeckID,
        deckName: String,
        notetypeName: String,
        templateName: String,
        dueKind: CardDueKind,
        intervalDays: Int64,
        easePermille: Int64,
        reps: Int64,
        lapses: Int64,
        flag: CardFlag,
        visibility: CardVisibility,
        revlog: [CardReviewLogEntry]
    ) {
        self.cardID = cardID
        self.noteID = noteID
        self.deckID = deckID
        self.deckName = deckName
        self.notetypeName = notetypeName
        self.templateName = templateName
        self.dueKind = dueKind
        self.intervalDays = intervalDays
        self.easePermille = easePermille
        self.reps = reps
        self.lapses = lapses
        self.flag = flag
        self.visibility = visibility
        self.revlog = revlog
    }
}

/// One note-browser row (Notes mode).
public struct NoteBrowserRow: Sendable, Hashable, Identifiable {
    public var id: NoteID
    public var notetypeID: NotetypeID
    public var notetypeName: String
    public var sortField: String
    public var tags: [String]
    public var cardCount: Int
    public var deckNames: [String]
    public var modifiedSecs: Int64
    public var createdSecs: Int64

    public init(
        id: NoteID,
        notetypeID: NotetypeID,
        notetypeName: String,
        sortField: String,
        tags: [String],
        cardCount: Int,
        deckNames: [String],
        modifiedSecs: Int64 = 0,
        createdSecs: Int64 = 0
    ) {
        self.id = id
        self.notetypeID = notetypeID
        self.notetypeName = notetypeName
        self.sortField = sortField
        self.tags = tags
        self.cardCount = cardCount
        self.deckNames = deckNames
        self.modifiedSecs = modifiedSecs
        self.createdSecs = createdSecs
    }
}

/// One card-browser row (subset of AnkiConnect `cardsInfo`).
public struct BrowserRow: Sendable, Hashable, Identifiable {
    public var id: CardID
    public var noteID: NoteID
    public var deckID: DeckID
    public var deckName: String
    public var notetypeID: NotetypeID
    public var notetypeName: String
    public var templateName: String
    /// Sort field with HTML stripped, as Anki's browser shows it.
    public var sortField: String
    public var due: Int64
    public var dueKind: CardDueKind?
    public var interval: Int64
    public var reps: Int64
    public var lapses: Int64
    public var modifiedSecs: Int64
    public var createdSecs: Int64
    public var tags: [String]
    public var flag: CardFlag
    public var visibility: CardVisibility

    public var dueDisplayText: String {
        dueKind?.displayText ?? "\(due)"
    }

    public var intervalDisplayText: String {
        interval <= 0 ? "—" : "\(interval)d"
    }

    public init(
        id: CardID,
        noteID: NoteID,
        deckID: DeckID = 0,
        deckName: String,
        notetypeID: NotetypeID = 0,
        notetypeName: String,
        templateName: String = "",
        sortField: String,
        due: Int64,
        dueKind: CardDueKind? = nil,
        interval: Int64,
        reps: Int64 = 0,
        lapses: Int64 = 0,
        modifiedSecs: Int64 = 0,
        createdSecs: Int64 = 0,
        tags: [String],
        flag: CardFlag = .none,
        visibility: CardVisibility = .active
    ) {
        self.id = id
        self.noteID = noteID
        self.deckID = deckID
        self.deckName = deckName
        self.notetypeID = notetypeID
        self.notetypeName = notetypeName
        self.templateName = templateName
        self.sortField = sortField
        self.due = due
        self.dueKind = dueKind
        self.interval = interval
        self.reps = reps
        self.lapses = lapses
        self.modifiedSecs = modifiedSecs
        self.createdSecs = createdSecs
        self.tags = tags
        self.flag = flag
        self.visibility = visibility
    }
}

/// Sync lifecycle as reported to the UI; each phase carries only what it owns.
public enum SyncProgress: Sendable, Hashable {
    case connecting
    case collection(sentChunks: Int, receivedChunks: Int)
    case media(transferred: Int, total: Int)
    case finished(SyncOutcome)
}

public enum SyncOutcome: Sendable, Hashable {
    case noChanges
    case synced
    /// Schemas diverged; the user must choose upload or download, as in Anki.
    case fullSyncRequired
}

public enum FullSyncDirection: Sendable, Hashable {
    case upload
    case download
}

/// Whether the sync server has something beyond Anki's protocol, as the last sync found.
public enum FeatureSupport: Sendable, Hashable {
    /// No sync has reached the server since login.
    case unknown
    case supported
    case unsupported
}

/// What the sync server offers beyond Anki's own protocol, which every server speaks.
public struct ServerFeatures: Sendable, Hashable {
    /// Sharing each day's cards left between devices (Mata sync server only).
    public var studyDays: FeatureSupport
    /// Why the last exchange of study days failed; the next sync retries.
    public var studyDaysError: String?

    public init(studyDays: FeatureSupport, studyDaysError: String? = nil) {
        self.studyDays = studyDays
        self.studyDaysError = studyDaysError
    }
}

/// What a backup compares (`mata_sync::backup::Counts`).
public struct BackupCounts: Sendable, Hashable {
    public var notes: Int
    public var cards: Int
    public var reviews: Int

    public init(notes: Int, cards: Int, reviews: Int) {
        self.notes = notes
        self.cards = cards
        self.reviews = reviews
    }
}

/// Why the server holds a snapshot back instead of replacing the backup with it.
public enum BackupFinding: Sendable, Hashable {
    /// The snapshot is empty and the backup is not.
    case emptiesCollection
    case reviewsLost(before: Int, after: Int)
    case notesShrank(before: Int, after: Int)
    case cardsShrank(before: Int, after: Int)
}

public struct BackupDeckShrink: Sendable, Hashable {
    public var deck: String
    public var before: Int
    /// 0 for a deck that is gone.
    public var after: Int

    public init(deck: String, before: Int, after: Int) {
        self.deck = deck
        self.before = before
        self.after = after
    }
}

/// A snapshot the server holds until someone decides whether it replaces the backup.
public struct BlockedBackup: Sendable, Hashable, Identifiable {
    /// Names exactly this snapshot: a decision applies to it and nothing newer.
    public var snapshotID: String
    public var snapshot: BackupCounts
    public var findings: [BackupFinding]
    public var shrunkDecks: [BackupDeckShrink]
    public var blockedAt: Date

    public var id: String { snapshotID }

    public init(
        snapshotID: String,
        snapshot: BackupCounts,
        findings: [BackupFinding],
        shrunkDecks: [BackupDeckShrink],
        blockedAt: Date
    ) {
        self.snapshotID = snapshotID
        self.snapshot = snapshot
        self.findings = findings
        self.shrunkDecks = shrunkDecks
        self.blockedAt = blockedAt
    }
}

public enum BackupPhase: Sendable, Hashable {
    /// The server backs this account up nowhere.
    case notConfigured
    case idle
    /// Uploads nothing until someone decides.
    case needsReview(BlockedBackup)
    /// Approved; the server's next run uploads it.
    case approved(BlockedBackup)
}

/// The sync server's backup of this account (Mata sync server only).
public struct BackupStatus: Sendable, Hashable {
    public var phase: BackupPhase
    /// The account the backup goes to (an AnkiWeb login).
    public var backupUser: String?
    /// What the backup holds, as of the last verified upload.
    public var backup: BackupCounts?
    public var lastSuccess: Date?
    public var lastFailure: String?
    public var nextRun: Date?
    public var running: Bool

    public init(
        phase: BackupPhase,
        backupUser: String? = nil,
        backup: BackupCounts? = nil,
        lastSuccess: Date? = nil,
        lastFailure: String? = nil,
        nextRun: Date? = nil,
        running: Bool = false
    ) {
        self.phase = phase
        self.backupUser = backupUser
        self.backup = backup
        self.lastSuccess = lastSuccess
        self.lastFailure = lastFailure
        self.nextRun = nextRun
        self.running = running
    }

    /// The snapshot waiting for a decision, if any.
    public var needsReview: BlockedBackup? {
        if case .needsReview(let blocked) = phase { return blocked }
        return nil
    }
}

public enum BackupResolution: Sendable, Hashable {
    /// Replace the backup with the snapshot anyway.
    case upload
    /// Leave the backup as it is.
    case keep
}

public enum BackupDecision: Sendable, Hashable {
    case accepted(BackupStatus)
    /// The snapshot is no longer the one waiting (a newer one replaced it, or another
    /// device decided first); nothing changed.
    case superseded
}

/// Who started a sync. Automatic syncs (on open, on close, after study, as in Anki) must
/// not take over the screen or the system's progress UI the way a tapped Sync may.
public enum SyncTrigger: Sendable, Hashable {
    case user
    case automatic
}

/// Typed errors surfaced from the core (mirrors `mata_core::MataError` categories).
public enum MataCoreError: Error, Sendable, Hashable {
    case notFound(String)
    case invalidInput(String)
    case boundExceeded(name: String, limit: Int)
    case storage(String)
    case sync(String)
    case nothingToUndo
}

/// Which answer buttons study shows. Two buttons (pass/fail) log only Again (ease 1) and
/// Good (ease 3) — clean failure/success signals for RWKV and FSRS that official Anki
/// clients read unchanged; four buttons expose Hard/Easy as in stock Anki.
public enum AnswerButtons: String, Sendable, CaseIterable, Hashable, Codable {
    case two
    case four

    public var ratings: [Rating] {
        switch self {
        case .two: [.again, .good]
        case .four: Rating.allCases
        }
    }

    public var label: String {
        switch self {
        case .two: "Again / Good"
        case .four: "Again / Hard / Good / Easy"
        }
    }
}
