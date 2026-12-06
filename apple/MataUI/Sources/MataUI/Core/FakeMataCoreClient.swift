import Foundation

/// In-memory `MataCoreClient` for previews and tests.
///
/// Scheduling is deliberately trivial (each answered card leaves the queue; Again
/// re-queues it at the back) — real scheduling lives in `mata-scheduler`.
public actor FakeMataCoreClient: MataCoreClient {
    public private(set) var deckList: [DeckSummary]
    public internal(set) var notetypeList: [Notetype]
    private var queues: [DeckID: [StudyCard]]
    var notes: [NoteID: Note]
    /// The Mata layer (`FakeMataCoreClient+Layer.swift`); actors keep stored state here.
    var layer = FakeLayerState()
    var media: [String: Data]
    private var answered: [(card: StudyCard, deckID: DeckID, revlogID: Int64)] = []
    /// Cards out of their queue, by id; restoring puts them back at its end.
    private var hidden: [CardID: (card: StudyCard, visibility: CardVisibility)] = [:]
    private var flags: [CardID: CardFlag] = [:]
    private var nextRevlogID: Int64 = 1_700_000_000_000
    public private(set) var answerLog: [(CardID, Rating, timeTakenMs: Int64)] = []
    private var leechOnAgain: [CardID: LeechAction] = [:]
    public var syncScript: [SyncProgress] = [.connecting, .collection(sentChunks: 1, receivedChunks: 1), .finished(.synced)]

    public func setLeechOnAgain(_ action: LeechAction?, for cardID: CardID) {
        leechOnAgain[cardID] = action
    }

    public init(decks: [DeckSummary], notetypes: [Notetype], cards: [StudyCard], notes: [Note] = [], media: [String: Data] = [:]) {
        self.deckList = decks
        self.notetypeList = notetypes
        self.queues = Dictionary(grouping: cards, by: \.deckID)
        self.notes = Dictionary(uniqueKeysWithValues: notes.map { ($0.id, $0) })
        self.media = media
    }

    public func decks() async throws -> [DeckSummary] { deckList }

    public func createDeck(named name: String) async throws -> DeckSummary {
        let trimmed = name.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty else { throw MataCoreError.invalidInput("deck name cannot be empty") }
        if let existing = deckList.first(where: { $0.name == trimmed }) {
            return existing
        }
        let deck = DeckSummary(id: (deckList.map(\.id).max() ?? 1) + 1, name: trimmed, newCount: 0, learnCount: 0, reviewCount: 0)
        deckList.append(deck)
        return deck
    }

    /// Plain renames only: no `+` suffixes or parent creation, which the core owns.
    public func renameDeck(_ deckID: DeckID, to name: String) async throws {
        guard let deck = deckList.first(where: { $0.id == deckID }) else { throw MataCoreError.notFound("deck \(deckID)") }
        let trimmed = name.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty else { throw MataCoreError.invalidInput("deck name cannot be empty") }
        replacePrefix(of: deck, with: trimmed.components(separatedBy: "::"))
    }

    public func moveDecks(_ deckIDs: [DeckID], under parentID: DeckID?) async throws -> Int {
        let parent = parentID.flatMap { id in deckList.first { $0.id == id } }
        var moved = 0
        for id in deckIDs {
            guard let deck = deckList.first(where: { $0.id == id }), parent.map({ !$0.isWithin(deck) }) ?? true else { continue }
            replacePrefix(of: deck, with: (parent?.pathComponents ?? []) + [deck.pathComponents.last ?? deck.name])
            moved += 1
        }
        return moved
    }

    public func deleteDecks(_ deckIDs: [DeckID]) async throws -> DeckDeletion {
        var deletion = DeckDeletion(removedDecks: 0, removedCards: 0)
        for id in deckIDs {
            guard let deck = deckList.first(where: { $0.id == id }) else { continue }
            for removed in deckList.filter({ $0.isWithin(deck) }) {
                deletion.removedCards += queues.removeValue(forKey: removed.id)?.count ?? 0
                if removed.isDefault { continue }
                deckList.removeAll { $0.id == removed.id }
                deletion.removedDecks += 1
            }
        }
        return deletion
    }

    private func replacePrefix(of deck: DeckSummary, with path: [String]) {
        let depth = deck.pathComponents.count
        for (index, other) in deckList.enumerated() where other.isWithin(deck) {
            deckList[index].name = (path + other.pathComponents.dropFirst(depth)).joined(separator: "::")
        }
    }

    public func notetypes() async throws -> [Notetype] { notetypeList }

    private var htmlNotetypeIDs: Set<NotetypeID> = []

    public func htmlNotetypes() async throws -> Set<NotetypeID> { htmlNotetypeIDs }

    public func setNotetypeHTML(_ notetypeID: NotetypeID, _ html: Bool) async throws {
        guard notetypeList.contains(where: { $0.id == notetypeID }) else {
            throw MataCoreError.notFound("notetype \(notetypeID)")
        }
        if html { htmlNotetypeIDs.insert(notetypeID) } else { htmlNotetypeIDs.remove(notetypeID) }
    }

    public func setDeckPaused(_ deckID: DeckID, _ paused: Bool) async throws {
        guard let index = deckList.firstIndex(where: { $0.id == deckID }) else { throw MataCoreError.notFound("deck \(deckID)") }
        deckList[index].isPaused = paused
    }

    public func setDeckNewLimit(_ deckID: DeckID, _ limit: Int) async throws {
        guard let index = deckList.firstIndex(where: { $0.id == deckID }) else { throw MataCoreError.notFound("deck \(deckID)") }
        guard limit >= 0 else { throw MataCoreError.invalidInput("new cards per day must not be negative") }
        deckList[index].newPerDay = limit
    }

    /// Decks a scope studies: the deck itself (queues are per exact deck here), or every
    /// deck not paused.
    private func studied(_ scope: StudyScope) -> [DeckID] {
        switch scope {
        case .deck(let id): [id]
        case .collection: deckList.filter { !$0.isPaused(in: deckList) }.map(\.id).sorted()
        }
    }

    /// Counts come from the deck list, which the fake keeps as given.
    public func studyOverview(_ scope: StudyScope) async throws -> StudyOverview {
        let ids = Set(studied(scope))
        let counts = deckList.filter { ids.contains($0.id) }.reduce(into: StudyCounts()) { sum, deck in
            sum.newCount += deck.newCount
            sum.learnCount += deck.learnCount
            sum.reviewCount += deck.reviewCount
        }
        return StudyOverview(counts: counts, estimatedSeconds: nil)
    }

    public func nextDayCounts(_ scope: StudyScope) async throws -> StudyCounts { StudyCounts() }

    public func nextCard(in scope: StudyScope) async throws -> StudyCard? {
        guard let queue = studied(scope).lazy.compactMap({ self.queues[$0] }).first(where: { !$0.isEmpty }),
              var card = queue.first else { return nil }
        card.remaining = StudyCounts(reviewCount: queue.count)
        card.kind = .review
        card.flag = flags[card.id] ?? .none
        return card
    }

    /// Adds cards to their deck's queue mid-session, as RWKV-Instant re-ranking does.
    public func enqueue(_ cards: [StudyCard]) {
        for card in cards {
            queues[card.deckID, default: []].append(card)
        }
    }

    public func suspendCards(_ cardIDs: [CardID]) async throws -> Int {
        hide(cardIDs, as: .suspended)
    }

    public func buryCards(_ cardIDs: [CardID]) async throws -> Int {
        hide(cardIDs, as: .buried)
    }

    private func hide(_ cardIDs: [CardID], as visibility: CardVisibility) -> Int {
        var changed = 0
        for id in Set(cardIDs) {
            if let entry = hidden[id] {
                guard entry.visibility == .buried, visibility == .suspended else { continue }
                hidden[id] = (entry.card, visibility)
            } else {
                guard let (deckID, index) = locate(id) else { continue }
                hidden[id] = (queues[deckID]!.remove(at: index), visibility)
            }
            changed += 1
        }
        return changed
    }

    public func restoreCards(_ cardIDs: [CardID]) async throws -> Int {
        var changed = 0
        for id in Set(cardIDs) {
            guard let entry = hidden.removeValue(forKey: id) else { continue }
            queues[entry.card.deckID, default: []].append(entry.card)
            changed += 1
        }
        return changed
    }

    public func setFlag(_ flag: CardFlag, on cardIDs: [CardID]) async throws -> Int {
        let known = Set(allCards.map(\.id))
        var changed = 0
        for id in Set(cardIDs) where known.contains(id) && (flags[id] ?? .none) != flag {
            flags[id] = flag
            changed += 1
        }
        return changed
    }

    public func answer(card cardID: CardID, rating: Rating, timeTakenMs: Int64) async throws -> AnswerOutcome {
        guard let (deckID, index) = locate(cardID) else { throw MataCoreError.notFound("card \(cardID)") }
        let card = queues[deckID]!.remove(at: index)
        let leech = rating == .again ? leechOnAgain[cardID] : nil
        if rating == .again && leech != .suspend {
            queues[deckID]!.append(card)
        }
        nextRevlogID += 1
        answered.append((card, deckID, nextRevlogID))
        answerLog.append((cardID, rating, timeTakenMs))
        return AnswerOutcome(
            revlogID: nextRevlogID,
            cardID: cardID,
            rating: rating,
            interval: rating == .again ? -600 : Int64(rating.rawValue),
            leech: leech
        )
    }

    public func undoLastReview() async throws -> UndoOutcome {
        guard let last = answered.popLast() else { throw MataCoreError.nothingToUndo }
        queues[last.deckID, default: []].removeAll { $0.id == last.card.id }
        queues[last.deckID, default: []].insert(last.card, at: 0)
        answerLog.removeLast()
        return UndoOutcome(restoredCardID: last.card.id, removedRevlogID: last.revlogID)
    }

    public func findCards(query: String) async throws -> [CardID] {
        let needle = query.trimmingCharacters(in: .whitespaces).lowercased()
        return allCards
            .filter { needle.isEmpty || $0.fields.joined(separator: " ").lowercased().contains(needle) }
            .map(\.id)
            .sorted()
    }

    public func browserRows(for cardIDs: [CardID]) async throws -> [BrowserRow] {
        let cards = Dictionary(allCards.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        return cardIDs.compactMap { id in
            guard let card = cards[id] else { return nil }
            let deckName = deckList.first { $0.id == card.deckID }?.name ?? ""
            return BrowserRow(
                id: id,
                noteID: card.noteID,
                deckName: deckName,
                notetypeName: card.notetype.name,
                sortField: AnkiFieldText.plainText(card.fields.first ?? ""),
                due: 0,
                interval: 0,
                tags: card.tags,
                flag: flags[id] ?? .none,
                visibility: hidden[id]?.visibility ?? .active
            )
        }
    }

    public func browseCards(
        query: String,
        mode: BrowserSearchMode,
        sort: BrowserSortField,
        order: BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<BrowserRow> {
        let ids = try await findCards(query: query)
        var rows = try await browserRows(for: ids)
        rows.sort { a, b in
            let asc: Bool = switch sort {
            case .relevance, .sortField: a.sortField.localizedCaseInsensitiveCompare(b.sortField) == .orderedAscending
            case .deck: a.deckName.localizedCaseInsensitiveCompare(b.deckName) == .orderedAscending
            case .notetype: a.notetypeName.localizedCaseInsensitiveCompare(b.notetypeName) == .orderedAscending
            case .due: a.due < b.due
            case .interval: a.interval < b.interval
            case .lapses: a.lapses < b.lapses
            case .reps: a.reps < b.reps
            case .modified: a.modifiedSecs < b.modifiedSecs
            case .created: a.createdSecs < b.createdSecs
            case .flag: a.flag.rawValue < b.flag.rawValue
            }
            return order == .ascending ? asc : !asc
        }
        let total = rows.count
        guard offset < total else { return BrowseResult(rows: [], totalCount: total) }
        let end = limit.map { min(total, offset + $0) } ?? total
        return BrowseResult(rows: Array(rows[offset..<end]), totalCount: total)
    }

    public func browseNotes(
        query: String,
        mode: BrowserSearchMode,
        sort: BrowserSortField,
        order: BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<NoteBrowserRow> {
        let cards = try await browseCards(query: query, mode: mode, sort: .sortField, order: order, offset: 0, limit: nil).rows
        var grouped: [NoteID: [BrowserRow]] = [:]
        for c in cards { grouped[c.noteID, default: []].append(c) }
        let rows: [NoteBrowserRow] = grouped.keys.sorted().compactMap { nid in
            guard let list = grouped[nid], let first = list.first else { return nil }
            return NoteBrowserRow(
                id: nid,
                notetypeID: first.notetypeID,
                notetypeName: first.notetypeName,
                sortField: first.sortField,
                tags: first.tags,
                cardCount: list.count,
                deckNames: Array(Set(list.map(\.deckName))).sorted()
            )
        }
        let total = rows.count
        guard offset < total else { return BrowseResult(rows: [], totalCount: total) }
        let end = limit.map { min(total, offset + $0) } ?? total
        return BrowseResult(rows: Array(rows[offset..<end]), totalCount: total)
    }

    public func note(id: NoteID) async throws -> Note {
        guard let note = notes[id] else { throw MataCoreError.notFound("note \(id)") }
        return note
    }

    public func updateNoteFields(noteID: NoteID, fields: [String: String]) async throws {
        guard var note = notes[noteID],
              let notetype = notetypeList.first(where: { $0.id == note.notetypeID })
        else { throw MataCoreError.notFound("note \(noteID)") }
        for (name, value) in fields {
            guard let index = notetype.fields.firstIndex(of: name) else {
                throw MataCoreError.invalidInput("unknown field \(name)")
            }
            note.fields[index] = value
        }
        if let previous = notes[noteID], previous != note { layer.record(previous) }
        notes[noteID] = note
    }

    public func updateNote(noteID: NoteID, fields: [String: String], tags: [String]) async throws {
        guard var note = notes[noteID],
              let notetype = notetypeList.first(where: { $0.id == note.notetypeID })
        else { throw MataCoreError.notFound("note \(noteID)") }
        for (name, value) in fields {
            guard let index = notetype.fields.firstIndex(of: name) else {
                throw MataCoreError.invalidInput("unknown field \(name)")
            }
            note.fields[index] = value
        }
        note.tags = Array(Set(tags)).sorted()
        if let previous = notes[noteID], previous != note { layer.record(previous) }
        notes[noteID] = note
    }

    public func deleteNotes(_ noteIDs: [NoteID]) async throws -> DeleteNotesResult {
        var deletedNotes = 0
        var deletedCards = 0
        let idSet = Set(noteIDs)
        for nid in idSet where notes[nid] != nil {
            if let existing = notes.removeValue(forKey: nid) {
                layer.record(existing)
            }
            deletedNotes += 1
        }
        for (deckID, list) in queues {
            let kept = list.filter { !idSet.contains($0.noteID) }
            deletedCards += list.count - kept.count
            queues[deckID] = kept
        }
        let prevAnswered = answered.count
        answered.removeAll { idSet.contains($0.card.noteID) }
        deletedCards += prevAnswered - answered.count
        for (cid, entry) in hidden where idSet.contains(entry.card.noteID) {
            hidden.removeValue(forKey: cid)
            deletedCards += 1
        }
        return DeleteNotesResult(deletedNotes: deletedNotes, deletedCards: deletedCards)
    }

    public func addTags(noteIDs: [NoteID], tags: [String]) async throws {
        for id in noteIDs {
            guard var note = notes[id] else { throw MataCoreError.notFound("note \(id)") }
            note.tags = Array(Set(note.tags).union(tags)).sorted()
            notes[id] = note
        }
    }

    public func removeTags(noteIDs: [NoteID], tags: [String]) async throws {
        for id in noteIDs {
            guard var note = notes[id] else { throw MataCoreError.notFound("note \(id)") }
            note.tags.removeAll { tags.contains($0) }
            notes[id] = note
        }
    }

    public func tags() async throws -> [String] {
        Array(Set(notes.values.flatMap(\.tags))).sorted()
    }

    public func changeDeck(cardIDs: [CardID], to deckID: DeckID) async throws -> Int {
        guard deckList.contains(where: { $0.id == deckID }) else {
            throw MataCoreError.notFound("deck \(deckID)")
        }
        var moved = 0
        let idSet = Set(cardIDs)
        for (srcDeck, var cards) in queues where srcDeck != deckID {
            let toMove = cards.filter { idSet.contains($0.id) }
            guard !toMove.isEmpty else { continue }
            cards.removeAll { idSet.contains($0.id) }
            queues[srcDeck] = cards
            queues[deckID, default: []].append(contentsOf: toMove)
            moved += toMove.count
        }
        return moved
    }

    public func forgetCards(_ cardIDs: [CardID], restoreOriginalPosition: Bool) async throws -> Int {
        let idSet = Set(cardIDs)
        var reset = 0
        for cid in idSet {
            if let idx = answered.firstIndex(where: { $0.card.id == cid }) {
                let entry = answered.remove(at: idx)
                queues[entry.deckID, default: []].append(entry.card)
                reset += 1
            }
        }
        return reset
    }

    public func repositionNewCards(
        _ cardIDs: [CardID],
        start: Int64,
        step: Int64,
        randomize: Bool,
        shift: Bool
    ) async throws -> Int {
        cardIDs.count
    }

    public func findAndReplace(
        noteIDs: [NoteID],
        fieldName: String?,
        pattern: String,
        replacement: String,
        useRegex: Bool,
        ignoreCase: Bool
    ) async throws -> FindReplaceResult {
        var updatedNotes = 0
        var replacements = 0
        for nid in Set(noteIDs) {
            guard var note = notes[nid],
                  let nt = notetypeList.first(where: { $0.id == note.notetypeID })
            else { continue }
            var changed = false
            for (idx, name) in nt.fields.enumerated() where idx < note.fields.count {
                if let fieldName, fieldName != name { continue }
                let options: String.CompareOptions = {
                    var o: String.CompareOptions = []
                    if useRegex { o.insert(.regularExpression) }
                    if ignoreCase { o.insert(.caseInsensitive) }
                    return o
                }()
                let next = note.fields[idx].replacingOccurrences(of: pattern, with: replacement, options: options)
                if next != note.fields[idx] {
                    note.fields[idx] = next
                    changed = true
                    replacements += 1
                }
            }
            if changed {
                notes[nid] = note
                updatedNotes += 1
            }
        }
        return FindReplaceResult(updatedNotes: updatedNotes, replacements: replacements)
    }

    public func cardDetail(cardID: CardID) async throws -> CardDetail {
        guard let card = allCards.first(where: { $0.id == cardID }) else {
            throw MataCoreError.notFound("card \(cardID)")
        }
        let deckName = deckList.first { $0.id == card.deckID }?.name ?? "Default"
        let templateName = card.notetype.templates.indices.contains(card.ord)
            ? card.notetype.templates[card.ord].name
            : "Card \(card.ord + 1)"
        return CardDetail(
            cardID: card.id,
            noteID: card.noteID,
            deckID: card.deckID,
            deckName: deckName,
            notetypeName: card.notetype.name,
            templateName: templateName,
            dueKind: .newPosition(1),
            intervalDays: 0,
            easePermille: 2500,
            reps: 0,
            lapses: 0,
            flag: flags[cardID] ?? .none,
            visibility: hidden[cardID]?.visibility ?? .active,
            revlog: []
        )
    }

    public func renderCard(cardID: CardID) async throws -> StudyCard {
        guard let card = allCards.first(where: { $0.id == cardID }) else {
            throw MataCoreError.notFound("card \(cardID)")
        }
        return card
    }

    public func canAddNote(
        deckID: DeckID,
        notetypeID: NotetypeID,
        fields: [String],
        tags: [String]
    ) async throws -> DuplicateCheckResult {
        let first = (fields.first ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        if first.isEmpty {
            return DuplicateCheckResult(canAdd: false, reason: "cannot create note because it is empty")
        }
        let hasDup = notes.values.contains {
            $0.notetypeID == notetypeID
                && ($0.fields.first ?? "").trimmingCharacters(in: .whitespacesAndNewlines) == first
        }
        if hasDup {
            return DuplicateCheckResult(canAdd: false, reason: "cannot create note because it is a duplicate")
        }
        return DuplicateCheckResult(canAdd: true)
    }

    public func mediaData(named filename: String) async throws -> Data? {
        guard MediaURL.isValidFilename(filename) else { throw MataCoreError.invalidInput("unsafe media filename") }
        return media[filename]
    }

    public func storeMedia(filename: String, data: Data) async throws {
        guard MediaURL.isValidFilename(filename) else { throw MataCoreError.invalidInput("unsafe media filename") }
        media[filename] = data
    }

    public nonisolated func sync() -> AsyncThrowingStream<SyncProgress, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                for step in await self.syncScript {
                    continuation.yield(step)
                }
                continuation.finish()
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    public nonisolated func fullSync(_ direction: FullSyncDirection) -> AsyncThrowingStream<SyncProgress, Error> {
        sync()
    }

    public func serverFeatures() async throws -> ServerFeatures { ServerFeatures(studyDays: .supported) }
    public func forgetStudyDays() async throws {}

    /// What `backupStatus()` answers; `nil` acts as a server without backups.
    public var backup: BackupStatus?

    public func setBackup(_ status: BackupStatus?) { backup = status }

    public func backupStatus() async throws -> BackupStatus? { backup }

    public func resolveBackup(snapshotID: String, resolution: BackupResolution) async throws -> BackupDecision {
        guard var status = backup, let blocked = status.needsReview, blocked.snapshotID == snapshotID else {
            return .superseded
        }
        status.phase = resolution == .upload ? .approved(blocked) : .idle
        backup = status
        return .accepted(status)
    }

    private var allCards: [StudyCard] {
        queues.values.flatMap { $0 } + answered.map(\.card) + hidden.values.map(\.card)
    }

    private func locate(_ cardID: CardID) -> (DeckID, Int)? {
        for (deckID, cards) in queues {
            if let index = cards.firstIndex(where: { $0.id == cardID }) {
                return (deckID, index)
            }
        }
        return nil
    }
}

extension FakeMataCoreClient {
    /// A small Japanese-mining collection for SwiftUI previews.
    public static func preview() -> FakeMataCoreClient {
        let lapis = Notetype(
            id: 1_700_000_002_001,
            name: "Lapis",
            fields: ["Expression", "ExpressionReading", "ExpressionFurigana", "Sentence", "SentenceAudio", "WordAudio", "Picture", "Glossary", "PitchPosition"],
            templates: [TemplateSpec(name: "Lapis Card", qfmt: "{{Expression}}", afmt: "{{FrontSide}}<hr id=answer>{{Glossary}}")]
        )
        let basic = Notetype(
            id: 1_700_000_003_001,
            name: "Basic",
            fields: ["Front", "Back"],
            templates: [TemplateSpec(name: "Card 1", qfmt: "{{Front}}", afmt: "{{FrontSide}}<hr id=answer>{{Back}}")]
        )
        let deck = DeckSummary(id: 1, name: "Japanese::Mining", newCount: 2, learnCount: 0, reviewCount: 0)
        let cards = [
            StudyCard(
                id: 10, noteID: 100, deckID: 1, ord: 0, notetype: lapis,
                fields: ["読書", "どくしょ", "読[どく]書[しょ]", "休日は静かなカフェで<b>読書</b>をする。", "", "[sound:dokusho.mp3]", "", "<ol><li>reading (a book)</li></ol>", "1"],
                questionHTML: "読書", answerHTML: "読書<hr id=answer>reading"
            ),
            StudyCard(
                id: 11, noteID: 101, deckID: 1, ord: 0, notetype: basic,
                fields: ["猫", "cat"], questionHTML: "猫", answerHTML: "猫<hr id=answer>cat"
            ),
        ]
        return FakeMataCoreClient(decks: [deck], notetypes: [lapis, basic], cards: cards)
    }
}
