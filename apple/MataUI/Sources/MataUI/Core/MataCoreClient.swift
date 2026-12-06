import Foundation

/// Everything the UI needs from the Rust core.
///
/// Each method maps to one `mata-ffi` export backed by `mata-core` /
/// `mata-scheduler` / `mata-sync`; the Rust side owns the collection on a dedicated
/// worker, so every call is `async` and the UI never blocks on SQLite.
public protocol MataCoreClient: Sendable {
    // Decks (`Collection::list_decks`, `create_deck`, `rename_deck`, `reparent_decks`,
    // `remove_decks`). Edits carry subdecks along, as in Anki.
    func decks() async throws -> [DeckSummary]
    func createDeck(named name: String) async throws -> DeckSummary
    func renameDeck(_ deckID: DeckID, to name: String) async throws
    /// Moves the decks under `parentID`, or to the top level for `nil`; returns how many moved.
    func moveDecks(_ deckIDs: [DeckID], under parentID: DeckID?) async throws -> Int
    /// Deletes the decks, their subdecks and all their cards. Default is emptied, not deleted.
    func deleteDecks(_ deckIDs: [DeckID]) async throws -> DeckDeletion
    /// Leaves a deck and its subdecks out of the collection study (`mata_state.db`, local
    /// to this device), or brings it back.
    func setDeckPaused(_ deckID: DeckID, _ paused: Bool) async throws
    /// The deck's own new cards per day, also capping its subdecks; synced like Anki's
    /// deck option.
    func setDeckNewLimit(_ deckID: DeckID, _ limit: Int) async throws

    // Notetypes (`Collection::list_notetypes`).
    func notetypes() async throws -> [Notetype]

    // Notetypes shown with their own HTML instead of the native view (`mata_state.db`,
    // local to this device).
    func htmlNotetypes() async throws -> Set<NotetypeID>
    func setNotetypeHTML(_ notetypeID: NotetypeID, _ html: Bool) async throws

    // Study (`mata-scheduler` queue + `Collection::commit_review` / `undo_last_review`).
    /// Next card to show in `scope`, or `nil` when done.
    func nextCard(in scope: StudyScope) async throws -> StudyCard?
    /// Today's counts for `scope` with a time estimate.
    func studyOverview(_ scope: StudyScope) async throws -> StudyOverview
    /// What `scope` holds when the next study day starts, if nothing more is studied today.
    func nextDayCounts(_ scope: StudyScope) async throws -> StudyCounts
    func answer(card cardID: CardID, rating: Rating, timeTakenMs: Int64) async throws -> AnswerOutcome
    func undoLastReview() async throws -> UndoOutcome

    // Card states, as Anki's Suspend, Bury and Flag; each returns how many cards changed.
    func suspendCards(_ cardIDs: [CardID]) async throws -> Int
    /// Until the next study day; suspended cards stay suspended.
    func buryCards(_ cardIDs: [CardID]) async throws -> Int
    /// Unsuspends and unburies.
    func restoreCards(_ cardIDs: [CardID]) async throws -> Int
    func setFlag(_ flag: CardFlag, on cardIDs: [CardID]) async throws -> Int

    // Browser (`Collection::find_cards` / `browse_cards` / `browse_notes`).
    func findCards(query: String) async throws -> [CardID]
    func browserRows(for cardIDs: [CardID]) async throws -> [BrowserRow]
    func browseCards(
        query: String,
        mode: BrowserSearchMode,
        sort: BrowserSortField,
        order: BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<BrowserRow>
    func browseNotes(
        query: String,
        mode: BrowserSearchMode,
        sort: BrowserSortField,
        order: BrowserSortOrder,
        offset: Int,
        limit: Int?
    ) async throws -> BrowseResult<NoteBrowserRow>

    // Notes & batch card ops.
    func note(id: NoteID) async throws -> Note
    func updateNoteFields(noteID: NoteID, fields: [String: String]) async throws
    func updateNote(noteID: NoteID, fields: [String: String], tags: [String]) async throws
    func deleteNotes(_ noteIDs: [NoteID]) async throws -> DeleteNotesResult
    func addTags(noteIDs: [NoteID], tags: [String]) async throws
    func removeTags(noteIDs: [NoteID], tags: [String]) async throws
    func tags() async throws -> [String]
    func changeDeck(cardIDs: [CardID], to deckID: DeckID) async throws -> Int
    func forgetCards(_ cardIDs: [CardID], restoreOriginalPosition: Bool) async throws -> Int
    func repositionNewCards(
        _ cardIDs: [CardID],
        start: Int64,
        step: Int64,
        randomize: Bool,
        shift: Bool
    ) async throws -> Int
    func findAndReplace(
        noteIDs: [NoteID],
        fieldName: String?,
        pattern: String,
        replacement: String,
        useRegex: Bool,
        ignoreCase: Bool
    ) async throws -> FindReplaceResult
    func cardDetail(cardID: CardID) async throws -> CardDetail
    func renderCard(cardID: CardID) async throws -> StudyCard
    func canAddNote(deckID: DeckID, notetypeID: NotetypeID, fields: [String], tags: [String]) async throws -> DuplicateCheckResult

    // Media (`MediaStore::get_media` / `store_media`); `nil` when the file is absent.
    func mediaData(named filename: String) async throws -> Data?
    func storeMedia(filename: String, data: Data) async throws

    // Sync (`mata-sync` client). The stream finishes after `.finished` or throws.
    func sync() -> AsyncThrowingStream<SyncProgress, Error>
    func fullSync(_ direction: FullSyncDirection) -> AsyncThrowingStream<SyncProgress, Error>
    /// What the sync server offers beyond Anki's protocol, as the last sync found.
    func serverFeatures() async throws -> ServerFeatures
    /// On logout: drops the account's study days and stops recording them.
    func forgetStudyDays() async throws
    /// The sync server's backup of this account; `nil` when the server has no backups
    /// (AnkiWeb, upstream's server) or no account is configured.
    func backupStatus() async throws -> BackupStatus?
    /// Decides on the snapshot the server holds for review.
    func resolveBackup(snapshotID: String, resolution: BackupResolution) async throws -> BackupDecision
}
