import Foundation
import MataCore
import MataUI

/// `MataCoreClient` backed by the Rust core.
///
/// The Rust side owns the collection on its own worker thread, so this actor only keeps
/// UI-level state: sync settings and the open study session.
public actor MataCoreFFIClient: MataCoreClient {
    public let collection: MataCollection
    private let transport: any SyncHttpTransport
    let audioFetch: any AudioHttpFetch
    private var syncSettings: SyncSettings?
    private var session: (scope: MataUI.StudyScope, session: ReviewSession)?
    var notetypeCache: [NotetypeID: NotetypeInfo] = [:]
    /// What the background history replay is doing, for one consumer (the app model).
    /// Until a replay finishes, review counts follow calendar order, so screens reload
    /// them on `.finished`.
    public nonisolated let schedulerReplays: AsyncStream<SchedulerReplay>
    private nonisolated let replays: AsyncStream<SchedulerReplay>.Continuation

    public init(
        collection: MataCollection,
        transport: any SyncHttpTransport = URLSessionSyncTransport(),
        audioFetch: any AudioHttpFetch = URLSessionAudioFetch()
    ) {
        self.collection = collection
        self.transport = transport
        self.audioFetch = audioFetch
        // Only the latest state matters to a consumer that fell behind: a later
        // `.running` means another replay started, which ends in its own `.finished`.
        (schedulerReplays, replays) = AsyncStream.makeStream(bufferingPolicy: .bufferingNewest(1))
    }

    /// Opens (or creates) the collection in `directory` and reports the device time zone.
    public static func open(directory: URL, timeZone: TimeZone = .current) async throws -> MataCoreFFIClient {
        let collection = try MataCollection.open(directory: directory)
        let client = MataCoreFFIClient(collection: collection)
        try await client.setTimeZone(timeZone)
        return client
    }

    // MARK: Configuration

    /// Anki's day starts at the collection's rollover hour in this zone.
    public func setTimeZone(_ timeZone: TimeZone) async throws {
        try await mapped { try await collection.setUtcOffset(secondsEast: Int32(timeZone.secondsFromGMT())) }
        prepareSchedulerInBackground()
    }

    /// The built-in RWKV model (SM113) and whether it runs on Metal or the CPU.
    public func model() async throws -> ModelInfo {
        try await mapped { try await collection.model() }
    }

    /// Replays the review history through the model in the background (seconds after a
    /// full download or model change). The core slices the work so study calls interleave;
    /// until it finishes, review queues use calendar order instead of blocking, and
    /// `schedulerReplays` reports it.
    private func prepareSchedulerInBackground() {
        Task.detached(priority: .utility) { [collection, replays] in
            do {
                if try await collection.prepareScheduler(listener: ReplayProgress(replays)) {
                    replays.yield(.finished)
                }
            } catch {
                replays.yield(.failed(String(describing: MataCoreError(error))))
            }
        }
    }

    /// Logs in and remembers the host key (persist it, e.g. in the Keychain, via `hostKey`).
    public func login(endpoint: URL, username: String, password: String, syncMedia: Bool = true) async throws {
        let key = try await mapped {
            try await syncLogin(
                endpoint: endpoint.absoluteString, username: username, password: password, transport: transport
            )
        }
        syncSettings = SyncSettings(endpoint: endpoint.absoluteString, hostKey: key, syncMedia: syncMedia)
    }

    public func configureSync(endpoint: URL, hostKey: String, syncMedia: Bool = true) {
        syncSettings = SyncSettings(endpoint: endpoint.absoluteString, hostKey: hostKey, syncMedia: syncMedia)
    }

    public var hostKey: String? { syncSettings?.hostKey }

    /// The endpoint syncs currently use. It changes when the server moves the account to
    /// another sync host (AnkiWeb's 308 on `meta`): persist it after each sync, together
    /// with the host key, so later launches go straight there.
    public var syncEndpoint: URL? { syncSettings.flatMap { URL(string: $0.endpoint) } }

    private func adoptEndpoint(_ endpoint: String) {
        guard let settings = syncSettings else { return }
        syncSettings = SyncSettings(endpoint: endpoint, hostKey: settings.hostKey, syncMedia: settings.syncMedia)
    }

    // MARK: Statistics

    /// Answers and their time on each of the last `days` study days in `scope`, today
    /// last, with the streak over the whole history. Study days follow `calendar`'s time zone rules, DST
    /// changes included. A deck counts its own cards, and rebuilds every day's cards left
    /// from the review log (recorded days count the whole collection).
    public func reviewActivity(
        _ scope: MataUI.StudyScope = .collection, days: UInt32, now: Date = .now, calendar: Calendar = .current
    ) async throws -> MataUI.ReviewActivity {
        let days = Int(days)
        let rolloverHour = Int(try await mapped { try await collection.rolloverHour() })
        let study = StudyCalendar(calendar: calendar, rolloverHour: rolloverHour)
        let todayStart = try study.dayStart(containing: now)
        let window = try await dailyReviews(scope, study, days: days, endingWith: todayStart)
        var streak = 0
        var history = window.map(\.reviews).dropLast()
        var historyStart = try study.dayStart(todayStart, offsetBy: 1 - days)
        // Older history in windows of the same size until an unstudied day ends the streak;
        // every day before the first review is unstudied, so the walk ends.
        while true {
            let studied = history.reversed().prefix { $0 > 0 }.count
            streak += studied
            if studied < history.count { break }
            let previous = try study.dayStart(historyStart, offsetBy: -1)
            history = try await dailyReviews(scope, study, days: days, endingWith: previous).map(\.reviews)[...]
            historyStart = try study.dayStart(historyStart, offsetBy: -days)
        }
        return try MataUI.ReviewActivity(
            todayStart: todayStart,
            rolloverHour: rolloverHour,
            dailyReviews: window.map(\.reviews),
            dailyCardsLeft: try await cardsLeft(scope, study, days: days, endingWith: todayStart),
            dailyAnswerMs: try window.map { day in
                guard let ms = Int(exactly: day.answerMs) else {
                    throw MataCoreError.invalidInput("\(day.answerMs) ms of answers on one day")
                }
                return ms
            },
            streakBeforeToday: streak
        )
    }

    /// The answers concerning `scope` on the study day `daysAgo` days before today, each
    /// with the queue left after it where a Mata device recorded it.
    public func studyDay(
        _ scope: MataUI.StudyScope, daysAgo: Int, now: Date = .now, calendar: Calendar = .current
    ) async throws -> MataUI.StudyDay {
        guard daysAgo >= 0 else { throw MataCoreError.invalidInput("a study day \(daysAgo) days ago is in the future") }
        let rolloverHour = Int(try await mapped { try await collection.rolloverHour() })
        let study = StudyCalendar(calendar: calendar, rolloverHour: rolloverHour)
        let start = try study.dayStart(try study.dayStart(containing: now), offsetBy: -daysAgo)
        let end = try study.dayStart(start, offsetBy: 1)
        let steps = try await mapped {
            try await collection.studySteps(
                scope: Self.ffiScope(scope),
                fromMs: Int64(start.timeIntervalSince1970 * 1000),
                toMs: Int64(end.timeIntervalSince1970 * 1000)
            )
        }
        return MataUI.StudyDay(start: start, end: end, steps: try steps.map { step in
            guard let rating = MataUI.Rating(rawValue: Int(step.rating)) else {
                throw MataCoreError.invalidInput("answer \(step.answeredAtMs) has rating \(step.rating)")
            }
            return MataUI.StudyStep(
                answeredAt: Date(timeIntervalSince1970: Double(step.answeredAtMs) / 1000),
                rating: rating,
                inScope: step.inScope,
                left: step.left.map(Self.counts)
            )
        })
    }

    /// Cards left at the end of the `days` study days ending with the one starting at
    /// `lastStart`, each named by its start's local date as the core records days.
    private func cardsLeft(
        _ scope: MataUI.StudyScope, _ study: StudyCalendar, days: Int, endingWith lastStart: Date
    ) async throws -> [Int?] {
        let starts = try (0...days).map { day in try study.dayStart(lastStart, offsetBy: day + 1 - days) }
        let bounds = starts.map { Int64($0.timeIntervalSince1970) }
        if case .deck(let deckID) = scope {
            return try await mapped { try await collection.deckCardsLeft(deckId: deckID, dayStarts: bounds) }.map(Int.init)
        }
        var utc = Calendar(identifier: .gregorian)
        utc.timeZone = .gmt
        let civilDays = try starts.dropLast().map { start in
            let date = study.calendar.dateComponents([.year, .month, .day], from: start)
            guard let midnight = utc.date(from: date) else { throw MataCoreError.invalidInput("no date for \(start)") }
            return Int32(midnight.timeIntervalSince1970 / 86_400)
        }
        let left = try await mapped {
            try await collection.cardsLeft(dayStarts: bounds, civilDays: civilDays)
        }
        return left.map { $0.map(Int.init) }
    }

    /// Answers and their time on the `days` study days ending with the one starting at
    /// `lastStart`.
    private func dailyReviews(
        _ scope: MataUI.StudyScope, _ study: StudyCalendar, days: Int, endingWith lastStart: Date
    ) async throws -> [(reviews: Int, answerMs: UInt64)] {
        let starts = try (0...days).map { day in
            Int64(try study.dayStart(lastStart, offsetBy: day + 1 - days).timeIntervalSince1970)
        }
        let days = switch scope {
        case .collection:
            try await mapped { try await collection.dailyReviews(dayStarts: starts) }
        case .deck(let deckID):
            try await mapped { try await collection.deckDailyReviews(deckId: deckID, dayStarts: starts) }
        }
        return days.map { (reviews: Int($0.reviews), answerMs: $0.answerMs) }
    }

    // MARK: Decks & notetypes

    public func decks() async throws -> [DeckSummary] {
        try await mapped { try await collection.decks() }.map(DeckSummary.init)
    }

    public func createDeck(named name: String) async throws -> DeckSummary {
        let id = try await mapped { try await collection.createDeck(name: name) }
        guard let deck = try await decks().first(where: { $0.id == id }) else {
            throw MataCoreError.notFound("deck \(name)")
        }
        return deck
    }

    public func renameDeck(_ deckID: DeckID, to name: String) async throws {
        try await mapped { try await collection.renameDeck(deckId: deckID, name: name) }
    }

    public func moveDecks(_ deckIDs: [DeckID], under parentID: DeckID?) async throws -> Int {
        Int(try await mapped { try await collection.reparentDecks(deckIds: deckIDs, newParent: parentID) })
    }

    public func deleteDecks(_ deckIDs: [DeckID]) async throws -> DeckDeletion {
        let summary = try await mapped { try await collection.removeDecks(deckIds: deckIDs) }
        return DeckDeletion(removedDecks: Int(summary.removedDecks), removedCards: Int(summary.removedCards))
    }

    public func setDeckPaused(_ deckID: DeckID, _ paused: Bool) async throws {
        try await mapped { try await collection.setDeckPaused(deckId: deckID, paused: paused) }
    }

    public func setDeckNewLimit(_ deckID: DeckID, _ limit: Int) async throws {
        guard let limit = UInt32(exactly: limit) else {
            throw MataCoreError.invalidInput("new cards per day must be 0…\(UInt32.max), got \(limit)")
        }
        try await mapped { try await collection.setDeckNewLimit(deckId: deckID, limit: limit) }
    }

    public func notetypes() async throws -> [Notetype] {
        try await loadNotetypes().values.sorted { $0.name < $1.name }.map { Notetype(info: $0, css: "") }
    }

    // MARK: Rendering choices

    /// The core and MataUI share the vocab model's shape; a mismatch is a bug to surface, not
    /// to paper over with the HTML.
    static func decodeVocab(_ json: String) throws -> VocabNote {
        do {
            return try VocabNote.decode(json: json)
        } catch {
            throw MataCoreError.invalidInput("vocab model does not decode: \(error)")
        }
    }

    /// Parses notes whose stored vocab model is missing or stale, a bounded batch per
    /// worker call so study and sync are never held up for long.
    public func refreshVocabModels() async throws {
        while try await mapped({ try await collection.refreshVocabModels(maxParsed: 200) }).remaining {}
    }

    public func htmlNotetypes() async throws -> Set<NotetypeID> {
        Set(try await mapped { try await collection.htmlNotetypes() })
    }

    public func setNotetypeHTML(_ notetypeID: NotetypeID, _ html: Bool) async throws {
        try await mapped { try await collection.setNotetypeHtml(notetypeId: notetypeID, html: html) }
    }

    private func loadNotetypes() async throws -> [NotetypeID: NotetypeInfo] {
        let all = try await mapped { try await collection.notetypes() }
        notetypeCache = Dictionary(uniqueKeysWithValues: all.map { ($0.id, $0) })
        return notetypeCache
    }

    private func notetype(_ id: NotetypeID) async throws -> NotetypeInfo {
        if let cached = notetypeCache[id] { return cached }
        guard let info = try await loadNotetypes()[id] else { throw MataCoreError.notFound("notetype \(id)") }
        return info
    }

    // MARK: Study

    private func studySession(for scope: MataUI.StudyScope) async throws -> ReviewSession {
        if let current = session, current.scope == scope {
            return current.session
        }
        let new = try await mapped { try await collection.studySession(scope: Self.ffiScope(scope)) }
        session = (scope, new)
        return new
    }

    private static func ffiScope(_ scope: MataUI.StudyScope) -> MataCore.StudyScope {
        switch scope {
        case .collection: .collection
        case .deck(let id): .deck(deckId: id)
        }
    }

    private static func counts(_ counts: QueueCounts) -> StudyCounts {
        StudyCounts(newCount: Int(counts.newCount), learnCount: Int(counts.learnCount), reviewCount: Int(counts.reviewCount))
    }

    public func studyOverview(_ scope: MataUI.StudyScope) async throws -> MataUI.StudyOverview {
        let overview = try await mapped { try await collection.studyOverview(scope: Self.ffiScope(scope)) }
        return MataUI.StudyOverview(
            counts: Self.counts(overview.counts),
            estimatedSeconds: try overview.estimatedSecs.map { secs in
                guard let seconds = Int(exactly: secs) else {
                    throw MataCoreError.invalidInput("estimate \(secs)s exceeds Int")
                }
                return seconds
            }
        )
    }

    public func nextDayCounts(_ scope: MataUI.StudyScope) async throws -> StudyCounts {
        Self.counts(try await mapped { try await collection.nextDayCounts(scope: Self.ffiScope(scope)) })
    }

    public func nextCard(in scope: MataUI.StudyScope) async throws -> StudyCard? {
        let study = try await studySession(for: scope)
        // One worker round trip for the card, its render, previews and counts.
        guard let next = try await mapped({ try await study.nextCard() }) else { return nil }
        let (rendered, card, preview, counts) = (next.rendered, next.card, next.preview, next.counts)
        let info = try await notetype(rendered.notetypeId)
        return StudyCard(
            id: card.id,
            noteID: card.noteId,
            deckID: card.deckId,
            ord: Int(card.ordinal),
            notetype: Notetype(info: info, css: rendered.css),
            fields: rendered.fields.map(\.value),
            tags: rendered.tags,
            questionHTML: rendered.questionHtml,
            answerHTML: rendered.answerHtml,
            nextIntervals: [
                .again: IntervalLabel.format(seconds: preview.againSecs),
                .hard: IntervalLabel.format(seconds: preview.hardSecs),
                .good: IntervalLabel.format(seconds: preview.goodSecs),
                .easy: IntervalLabel.format(seconds: preview.easySecs),
            ],
            remaining: Self.counts(counts),
            kind: Self.kind(next.queued.kind),
            vocab: try rendered.vocabJson.map(Self.decodeVocab),
            templateError: rendered.templateError,
            flag: Self.flag(of: card)
        )
    }

    private static func kind(_ kind: QueueKind) -> StudyCardKind {
        switch kind {
        case .new: .new
        case .learning: .learning
        case .review: .review
        }
    }

    public func answer(card cardID: CardID, rating: MataUI.Rating, timeTakenMs: Int64) async throws -> AnswerOutcome {
        let study: ReviewSession
        if let current = session {
            study = current.session
        } else {
            guard let card = try await mapped({ try await collection.card(cardId: cardID) }) else {
                throw MataCoreError.notFound("card \(cardID)")
            }
            study = try await studySession(for: .deck(card.deckId))
        }
        let ms = UInt32(clamping: max(0, timeTakenMs))
        let result = try await mapped {
            try await study.answer(cardId: cardID, rating: MataCore.Rating(rating), answerTimeMs: ms)
        }
        // Anki's revlog convention: days for review cards, negative seconds for steps.
        let interval = result.queue == .review ? result.intervalSecs / 86_400 : -result.intervalSecs
        let leech: MataUI.LeechAction? = result.leech.map {
            switch $0 {
            case .suspend: .suspend
            case .tagOnly: .tagOnly
            }
        }
        return AnswerOutcome(
            revlogID: result.revlogId,
            cardID: cardID,
            rating: rating,
            interval: interval,
            leech: leech
        )
    }

    public func undoLastReview() async throws -> UndoOutcome {
        // Undo is collection-wide (LIFO); any session can perform it.
        let study: ReviewSession
        if let current = session {
            study = current.session
        } else {
            study = try await studySession(for: .collection)
        }
        do {
            let undo = try await study.undo()
            prepareSchedulerInBackground()
            return UndoOutcome(restoredCardID: undo.card.id, removedRevlogID: undo.removedRevlogId)
        } catch MataFfiError.NotFound {
            throw MataCoreError.nothingToUndo
        } catch {
            throw MataCoreError(error)
        }
    }

    // MARK: Card states

    public func suspendCards(_ cardIDs: [CardID]) async throws -> Int {
        Int(try await mapped { try await collection.suspendCards(cardIds: cardIDs) })
    }

    public func buryCards(_ cardIDs: [CardID]) async throws -> Int {
        Int(try await mapped { try await collection.buryCards(cardIds: cardIDs) })
    }

    public func restoreCards(_ cardIDs: [CardID]) async throws -> Int {
        Int(try await mapped { try await collection.restoreCards(cardIds: cardIDs) })
    }

    public func setFlag(_ flag: MataUI.CardFlag, on cardIDs: [CardID]) async throws -> Int {
        let core: MataCore.CardFlag = switch flag {
        case .none: .none
        case .red: .red
        case .orange: .orange
        case .green: .green
        case .blue: .blue
        case .pink: .pink
        case .turquoise: .turquoise
        case .purple: .purple
        }
        return Int(try await mapped { try await collection.setCardFlag(cardIds: cardIDs, flag: core) })
    }

    /// The low three bits of `cards.flags` are the user flag, so every value names one.
    static func flag(of card: MataCore.CardInfo) -> MataUI.CardFlag {
        MataUI.CardFlag(rawValue: Int(card.flags & 0b111)) ?? .none
    }

    static func visibility(of queue: MataCore.CardQueue) -> CardVisibility {
        switch queue {
        case .suspended: .suspended
        case .userBuried, .schedulerBuried: .buried
        case .new, .learning, .review, .dayLearning, .preview: .active
        }
    }

    static func visibility(of card: MataCore.CardInfo) -> CardVisibility {
        visibility(of: card.queue)
    }

    static func mapFlag(_ flag: MataCore.CardFlag) -> MataUI.CardFlag {
        switch flag {
        case .none: .none
        case .red: .red
        case .orange: .orange
        case .green: .green
        case .blue: .blue
        case .pink: .pink
        case .turquoise: .turquoise
        case .purple: .purple
        }
    }

    static func mapDueKind(_ kind: MataCore.DueKind) -> MataUI.CardDueKind {
        switch kind {
        case .newPosition(let position):
            .newPosition(position)
        case .learningEpochSecs(let epochSecs):
            .learning(Date(timeIntervalSince1970: TimeInterval(epochSecs)))
        case .reviewDay(let daysSinceCrt, let epochSecs):
            .reviewDay(daysSinceCrt: daysSinceCrt, date: Date(timeIntervalSince1970: TimeInterval(epochSecs)))
        }
    }

    static func mapSearchMode(_ mode: MataUI.BrowserSearchMode) -> MataCore.SearchMode {
        switch mode {
        case .smart: .smart
        case .anki: .anki
        }
    }

    static func mapSortField(_ sort: MataUI.BrowserSortField) -> MataCore.BrowserSortField {
        switch sort {
        case .relevance: .relevance
        case .sortField: .sortField
        case .deck: .deck
        case .notetype: .notetype
        case .due: .due
        case .interval: .interval
        case .lapses: .lapses
        case .reps: .reps
        case .modified: .modified
        case .created: .created
        case .flag: .flag
        }
    }

    static func mapSortOrder(_ order: MataUI.BrowserSortOrder) -> MataCore.SortOrder {
        switch order {
        case .ascending: .asc
        case .descending: .desc
        }
    }

    // MARK: Browser & notes

    public func findCards(query: String) async throws -> [CardID] {
        try await mapped { try await collection.findCards(query: query) }
    }

    public func browserRows(for cardIDs: [CardID]) async throws -> [BrowserRow] {
        guard !cardIDs.isEmpty else { return [] }
        let query = "cid:" + cardIDs.map(String.init).joined(separator: ",")
        let page = try await browseCards(
            query: query,
            mode: .anki,
            sort: .sortField,
            order: .ascending,
            offset: 0,
            limit: nil
        )
        let byID = Dictionary(uniqueKeysWithValues: page.rows.map { ($0.id, $0) })
        return cardIDs.compactMap { byID[$0] }
    }

    public func browseCards(
        query: String,
        mode: MataUI.BrowserSearchMode,
        sort: MataUI.BrowserSortField,
        order: MataUI.BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<BrowserRow> {
        let page = try await mapped {
            try await collection.browseCards(
                query: query,
                mode: Self.mapSearchMode(mode),
                sort: Self.mapSortField(sort),
                order: Self.mapSortOrder(order),
                offset: UInt64(max(0, offset)),
                limit: limit.map { UInt64(max(0, $0)) }
            )
        }
        let rows = page.rows.map { row in
            BrowserRow(
                id: row.cardId,
                noteID: row.noteId,
                deckID: row.deckId,
                deckName: row.deckName,
                notetypeID: row.notetypeId,
                notetypeName: row.notetypeName,
                templateName: row.templateName,
                sortField: row.sortField,
                due: row.due,
                dueKind: Self.mapDueKind(row.dueKind),
                interval: row.intervalDays,
                reps: row.reps,
                lapses: row.lapses,
                modifiedSecs: row.modifiedSecs,
                createdSecs: row.createdSecs,
                tags: row.tags,
                flag: Self.mapFlag(row.flag),
                visibility: Self.visibility(of: row.queue)
            )
        }
        return BrowseResult(rows: rows, totalCount: Int(page.totalCount))
    }

    public func browseNotes(
        query: String,
        mode: MataUI.BrowserSearchMode,
        sort: MataUI.BrowserSortField,
        order: MataUI.BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<NoteBrowserRow> {
        let page = try await mapped {
            try await collection.browseNotes(
                query: query,
                mode: Self.mapSearchMode(mode),
                sort: Self.mapSortField(sort),
                order: Self.mapSortOrder(order),
                offset: UInt64(max(0, offset)),
                limit: limit.map { UInt64(max(0, $0)) }
            )
        }
        let rows = page.rows.map { row in
            NoteBrowserRow(
                id: row.noteId,
                notetypeID: row.notetypeId,
                notetypeName: row.notetypeName,
                sortField: row.sortField,
                tags: row.tags,
                cardCount: Int(row.cardCount),
                deckNames: row.deckNames,
                modifiedSecs: row.modifiedSecs,
                createdSecs: row.createdSecs
            )
        }
        return BrowseResult(rows: rows, totalCount: Int(page.totalCount))
    }

    public func note(id: NoteID) async throws -> Note {
        guard let note = try await mapped({ try await collection.note(noteId: id) }) else {
            throw MataCoreError.notFound("note \(id)")
        }
        return Note(id: note.id, notetypeID: note.notetypeId, fields: note.fields, tags: note.tags)
    }

    public func updateNoteFields(noteID: NoteID, fields: [String: String]) async throws {
        let current = try await note(id: noteID)
        let names = try await notetype(current.notetypeID).fields
        let unknown = Set(fields.keys).subtracting(names)
        guard unknown.isEmpty else {
            throw MataCoreError.invalidInput("unknown fields: \(unknown.sorted().joined(separator: ", "))")
        }
        let ordered = names.enumerated().map { index, name in fields[name] ?? current.fields[index] }
        _ = try await mapped { try await collection.updateNoteFields(noteId: noteID, fields: ordered) }
    }

    public func updateNote(noteID: NoteID, fields: [String: String], tags: [String]) async throws {
        let current = try await note(id: noteID)
        let names = try await notetype(current.notetypeID).fields
        let unknown = Set(fields.keys).subtracting(names)
        guard unknown.isEmpty else {
            throw MataCoreError.invalidInput("unknown fields: \(unknown.sorted().joined(separator: ", "))")
        }
        let ordered = names.enumerated().map { index, name in fields[name] ?? current.fields[index] }
        _ = try await mapped {
            try await collection.updateNote(noteId: noteID, fields: ordered, tags: tags)
        }
    }

    public func deleteNotes(_ noteIDs: [NoteID]) async throws -> DeleteNotesResult {
        let summary = try await mapped { try await collection.deleteNotes(noteIds: noteIDs) }
        return DeleteNotesResult(
            deletedNotes: Int(summary.deletedNotes),
            deletedCards: Int(summary.deletedCards)
        )
    }

    public func addTags(noteIDs: [NoteID], tags: [String]) async throws {
        try await mapped { try await collection.addTags(noteIds: noteIDs, tags: tags) }
    }

    public func removeTags(noteIDs: [NoteID], tags: [String]) async throws {
        try await mapped { try await collection.removeTags(noteIds: noteIDs, tags: tags) }
    }

    public func tags() async throws -> [String] {
        try await mapped { try await collection.tags() }
    }

    public func changeDeck(cardIDs: [CardID], to deckID: DeckID) async throws -> Int {
        Int(try await mapped { try await collection.changeDeck(cardIds: cardIDs, targetDeckId: deckID) })
    }

    public func forgetCards(_ cardIDs: [CardID], restoreOriginalPosition: Bool) async throws -> Int {
        Int(try await mapped {
            try await collection.forgetCards(cardIds: cardIDs, restoreOriginalPosition: restoreOriginalPosition)
        })
    }

    public func repositionNewCards(
        _ cardIDs: [CardID],
        start: Int64,
        step: Int64,
        randomize: Bool,
        shift: Bool
    ) async throws -> Int {
        Int(try await mapped {
            try await collection.repositionNewCards(
                cardIds: cardIDs,
                start: start,
                step: step,
                randomize: randomize,
                shift: shift
            )
        })
    }

    public func findAndReplace(
        noteIDs: [NoteID],
        fieldName: String?,
        pattern: String,
        replacement: String,
        useRegex: Bool,
        ignoreCase: Bool
    ) async throws -> FindReplaceResult {
        let summary = try await mapped {
            try await collection.findAndReplace(
                noteIds: noteIDs,
                fieldName: fieldName,
                pattern: pattern,
                replacement: replacement,
                useRegex: useRegex,
                ignoreCase: ignoreCase
            )
        }
        return FindReplaceResult(
            updatedNotes: Int(summary.updatedNotes),
            replacements: Int(summary.replacements)
        )
    }

    public func cardDetail(cardID: CardID) async throws -> CardDetail {
        let info = try await mapped { try await collection.cardDetail(cardId: cardID) }
        return CardDetail(
            cardID: info.card.id,
            noteID: info.card.noteId,
            deckID: info.card.deckId,
            deckName: info.deckName,
            notetypeName: info.notetypeName,
            templateName: info.templateName,
            dueKind: Self.mapDueKind(info.dueKind),
            intervalDays: info.card.intervalDays,
            easePermille: info.card.easePermille,
            reps: info.card.reps,
            lapses: info.card.lapses,
            flag: Self.flag(of: info.card),
            visibility: Self.visibility(of: info.card),
            revlog: info.revlog.map {
                CardReviewLogEntry(
                    id: $0.id,
                    cardID: $0.cardId,
                    ease: $0.ease,
                    interval: $0.interval,
                    lastInterval: $0.lastInterval,
                    easePermille: $0.easePermille,
                    timeMs: $0.timeMs,
                    reviewType: $0.reviewType
                )
            }
        )
    }

    public func renderCard(cardID: CardID) async throws -> StudyCard {
        guard let card = try await mapped({ try await collection.card(cardId: cardID) }) else {
            throw MataCoreError.notFound("card \(cardID)")
        }
        let rendered = try await mapped { try await collection.renderCard(cardId: cardID) }
        let info = try await notetype(rendered.notetypeId)
        let studyKind: StudyCardKind = switch card.kind {
        case .new: .new
        case .learning, .relearning: .learning
        case .review: .review
        }
        return StudyCard(
            id: card.id,
            noteID: card.noteId,
            deckID: card.deckId,
            ord: Int(card.ordinal),
            notetype: Notetype(info: info, css: rendered.css),
            fields: rendered.fields.map(\.value),
            tags: rendered.tags,
            questionHTML: rendered.questionHtml,
            answerHTML: rendered.answerHtml,
            nextIntervals: [:],
            remaining: StudyCounts(),
            kind: studyKind,
            vocab: try rendered.vocabJson.map(Self.decodeVocab),
            templateError: rendered.templateError,
            flag: Self.flag(of: card)
        )
    }

    public func canAddNote(
        deckID: DeckID,
        notetypeID: NotetypeID,
        fields: [String],
        tags: [String]
    ) async throws -> DuplicateCheckResult {
        let status = try await mapped {
            try await collection.canAddNote(input: NewNoteInput(
                deckId: deckID,
                notetypeId: notetypeID,
                fields: fields,
                tags: tags,
                allowDuplicate: false
            ))
        }
        return DuplicateCheckResult(canAdd: status.canAdd, reason: status.reason)
    }

    public func mediaData(named filename: String) async throws -> Data? {
        try await mapped { try await collection.media(filename: filename) }
    }

    public func storeMedia(filename: String, data: Data) async throws {
        try await mapped { try await collection.storeMedia(filename: filename, data: data) }
    }

    // MARK: Sync

    public func serverFeatures() async throws -> MataUI.ServerFeatures {
        let features = try await mapped { try await collection.serverFeatures() }
        let studyDays: MataUI.FeatureSupport = switch features.studyDays {
        case .unknown: .unknown
        case .supported: .supported
        case .unsupported: .unsupported
        }
        return MataUI.ServerFeatures(studyDays: studyDays, studyDaysError: features.studyDaysError)
    }

    public func forgetStudyDays() async throws {
        try await mapped { try await collection.forgetStudyDays() }
    }

    public func backupStatus() async throws -> MataUI.BackupStatus? {
        guard let settings = syncSettings else { return nil }
        let report = try await mapped { try await syncBackupStatus(settings: settings, transport: transport) }
        guard case .status(let info) = report else { return nil }
        return Self.backup(info)
    }

    public func resolveBackup(
        snapshotID: String, resolution: MataUI.BackupResolution
    ) async throws -> MataUI.BackupDecision {
        guard let settings = syncSettings else { throw MataCoreError.sync("not logged in") }
        let ffiResolution: MataCore.BackupResolution = resolution == .upload ? .upload : .keep
        let decision = try await mapped {
            try await syncResolveBackup(
                settings: settings, snapshotId: snapshotID, resolution: ffiResolution, transport: transport
            )
        }
        switch decision {
        case .accepted(let info): return .accepted(Self.backup(info))
        case .superseded: return .superseded
        }
    }

    private static func date(_ ms: Int64?) -> Date? {
        ms.map { Date(timeIntervalSince1970: Double($0) / 1000) }
    }

    private static func counts(_ c: MataCore.BackupCounts) -> MataUI.BackupCounts {
        MataUI.BackupCounts(notes: Int(clamping: c.notes), cards: Int(clamping: c.cards), reviews: Int(clamping: c.reviews))
    }

    private static func blocked(_ b: MataCore.BlockedBackup) -> MataUI.BlockedBackup {
        MataUI.BlockedBackup(
            snapshotID: b.snapshotId,
            snapshot: counts(b.snapshot),
            findings: b.findings.map { finding in
                switch finding {
                case .emptiesCollection: .emptiesCollection
                case .reviewsLost(let before, let after): .reviewsLost(before: Int(clamping: before), after: Int(clamping: after))
                case .notesShrank(let before, let after): .notesShrank(before: Int(clamping: before), after: Int(clamping: after))
                case .cardsShrank(let before, let after): .cardsShrank(before: Int(clamping: before), after: Int(clamping: after))
                }
            },
            shrunkDecks: b.shrunkDecks.map {
                MataUI.BackupDeckShrink(deck: $0.deck, before: Int(clamping: $0.before), after: Int(clamping: $0.after))
            },
            blockedAt: Date(timeIntervalSince1970: Double(b.blockedAtMs) / 1000)
        )
    }

    private static func backup(_ info: MataCore.BackupInfo) -> MataUI.BackupStatus {
        let phase: MataUI.BackupPhase = switch info.phase {
        case .notConfigured: .notConfigured
        case .idle: .idle
        case .needsReview(let b): .needsReview(blocked(b))
        case .approved(let b): .approved(blocked(b))
        }
        return MataUI.BackupStatus(
            phase: phase,
            backupUser: info.backupUser,
            backup: info.backup.map(counts),
            lastSuccess: date(info.lastSuccessMs),
            lastFailure: info.lastFailure,
            nextRun: date(info.nextRunMs),
            running: info.running
        )
    }

    public nonisolated func sync() -> AsyncThrowingStream<MataUI.SyncProgress, Error> {
        stream { client, settings, listener, cancel in
            try await client.collection.sync(
                settings: settings, transport: client.transport, listener: listener, cancellation: cancel
            )
        }
    }

    public nonisolated func fullSync(_ direction: MataUI.FullSyncDirection) -> AsyncThrowingStream<MataUI.SyncProgress, Error> {
        let ffiDirection: MataCore.FullSyncDirection = direction == .upload ? .upload : .download
        return stream { client, settings, listener, cancel in
            try await client.collection.fullSync(
                settings: settings,
                direction: ffiDirection,
                transport: client.transport,
                listener: listener,
                cancellation: cancel
            )
        }
    }

    private nonisolated func stream(
        _ run: @escaping @Sendable (MataCoreFFIClient, SyncSettings, ProgressRelay, SyncCancellation) async throws -> SyncReport
    ) -> AsyncThrowingStream<MataUI.SyncProgress, Error> {
        AsyncThrowingStream { continuation in
            let cancel = SyncCancellation()
            let relay = ProgressRelay(continuation)
            let task = Task {
                do {
                    guard let settings = await self.syncSettings else {
                        throw MataCoreError.sync("not logged in: call login or configureSync first")
                    }
                    continuation.yield(.connecting)
                    let report = try await run(self, settings, relay, cancel)
                    if let moved = report.newEndpoint {
                        await self.adoptEndpoint(moved)
                    }
                    await self.invalidateAfterSync()
                    continuation.yield(.finished(SyncOutcome(report.collection)))
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: MataCoreError(error))
                }
            }
            continuation.onTermination = { _ in
                cancel.cancel()
                task.cancel()
            }
        }
    }

    private func invalidateAfterSync() {
        notetypeCache = [:]
        session = nil
        prepareSchedulerInBackground()
    }

    // MARK: Errors

    func mapped<T: Sendable>(_ body: () async throws -> T) async throws -> T {
        do {
            return try await body()
        } catch {
            throw MataCoreError(error)
        }
    }
}

/// Forwards Rust's progress (on the collection worker thread) into the stream.
final class ProgressRelay: SyncProgressListener, Sendable {
    private let continuation: AsyncThrowingStream<MataUI.SyncProgress, Error>.Continuation

    init(_ continuation: AsyncThrowingStream<MataUI.SyncProgress, Error>.Continuation) {
        self.continuation = continuation
    }

    func onProgress(progress: MataCore.SyncProgress) {
        switch progress.stage {
        case .connecting, .finished:
            break
        case .changes, .fullUpload, .fullDownload:
            continuation.yield(.collection(
                sentChunks: Int(progress.chunksSent), receivedChunks: Int(progress.chunksReceived)
            ))
        case .media:
            continuation.yield(.media(transferred: Int(progress.completed), total: Int(progress.total ?? 0)))
        }
    }
}

// MARK: - Mapping

extension DeckSummary {
    init(_ deck: DeckInfo) {
        self.init(
            id: deck.id,
            name: deck.name,
            newCount: Int(deck.newCount),
            learnCount: Int(deck.learnCount),
            reviewCount: Int(deck.reviewCount),
            cardCount: Int(deck.cardCount),
            isPaused: deck.paused,
            newPerDay: deck.newPerDay.map(Int.init)
        )
    }
}

extension Notetype {
    init(info: NotetypeInfo, css: String) {
        self.init(
            id: info.id,
            name: info.name,
            fields: info.fields,
            fieldIDs: info.fieldIds,
            templates: info.templates.map {
                TemplateSpec(name: $0.name, qfmt: $0.questionFormat, afmt: $0.answerFormat)
            },
            css: css,
            vocabKind: info.vocabNotetype
        )
    }
}

extension MataCore.Rating {
    init(_ rating: MataUI.Rating) {
        switch rating {
        case .again: self = .again
        case .hard: self = .hard
        case .good: self = .good
        case .easy: self = .easy
        }
    }
}

extension SyncOutcome {
    init(_ outcome: CollectionSyncOutcome) {
        switch outcome {
        case .noChanges: self = .noChanges
        case .synced, .fullSynced: self = .synced
        case .fullSyncRequired: self = .fullSyncRequired
        }
    }
}

extension MataCoreError {
    init(_ error: Error) {
        if let error = error as? MataCoreError {
            self = error
            return
        }
        guard let ffi = error as? MataFfiError else {
            self = .storage(String(describing: error))
            return
        }
        switch ffi {
        case .NotFound(let message): self = .notFound(message)
        case .InvalidInput(let message), .Duplicate(let message): self = .invalidInput(message)
        case .BoundExceeded(let message): self = .boundExceeded(name: message, limit: 0)
        case .Template(let message), .Storage(let message), .Io(let message): self = .storage(message)
        case .Unavailable(let message), .Unsupported(let message), .Network(let message),
             .Auth(let message), .Sync(let message), .Cancelled(let message):
            self = .sync(message)
        }
    }
}

/// Short interval labels as Anki shows them on answer buttons ("10m", "4d", "1.5mo").
enum IntervalLabel {
    static func format(seconds: Int64) -> String {
        let s = Double(seconds)
        switch s {
        case ..<60: return "\(max(seconds, 1))s"
        case ..<3_600: return "\(Int((s / 60).rounded()))m"
        case ..<86_400: return "\(Int((s / 3_600).rounded()))h"
        case ..<(30 * 86_400): return "\(Int((s / 86_400).rounded()))d"
        case ..<(365 * 86_400): return trimmed(s / (30 * 86_400)) + "mo"
        default: return trimmed(s / (365 * 86_400)) + "y"
        }
    }

    private static func trimmed(_ value: Double) -> String {
        let rounded = (value * 10).rounded() / 10
        return rounded == rounded.rounded() ? "\(Int(rounded))" : "\(rounded)"
    }
}

/// The background replay that brings the RWKV model in sync with the review history.
public enum SchedulerReplay: Sendable, Equatable {
    /// `replayed` of `total` reviews are through the model; counts follow the calendar.
    case running(replayed: UInt64, total: UInt64)
    /// The model ranks reviews again: counts read before now are stale.
    case finished
    /// The replay stopped; counts keep following the calendar until the next attempt
    /// (after a sync, an undo or a time-zone change).
    case failed(String)
}

private final class ReplayProgress: SchedulerPrepareListener {
    private let replays: AsyncStream<SchedulerReplay>.Continuation

    init(_ replays: AsyncStream<SchedulerReplay>.Continuation) {
        self.replays = replays
    }

    func onProgress(replayed: UInt64, total: UInt64) {
        replays.yield(.running(replayed: replayed, total: total))
    }
}
