import Foundation

/// Everything the UI needs from the Rust core.
///
/// Each method maps to one `mata-ffi` export backed by `mata-core` /
/// `mata-scheduler` / `mata-sync`; the Rust side owns the collection on a dedicated
/// worker, so every call is `async` and the UI never blocks on SQLite.
public protocol MataCoreClient: Sendable {
    // Decks (`Collection::list_decks`, `create_deck`).
    func decks() async throws -> [DeckSummary]
    func createDeck(named name: String) async throws -> DeckSummary

    // Notetypes (`Collection::list_notetypes`).
    func notetypes() async throws -> [Notetype]

    // Per-template rendering choices (`mata_state.db`, local to this device).
    func templateRenderings() async throws -> [TemplateKey: TemplateRendering]
    /// Stores `rendering`, or reverts the template to automatic when nil.
    func setTemplateRendering(_ rendering: TemplateRendering?, for key: TemplateKey) async throws
    /// A rendered card of the template to preview layouts with; nil when it has none.
    func sampleCard(for key: TemplateKey) async throws -> StudyCard?

    // Study (`mata-scheduler` queue + `Collection::commit_review` / `undo_last_review`).
    /// Next card to show in `deckID` (including child decks), or `nil` when done.
    func nextCard(in deckID: DeckID) async throws -> StudyCard?
    func answer(card cardID: CardID, rating: Rating, timeTakenMs: Int64) async throws -> AnswerOutcome
    func undoLastReview() async throws -> UndoOutcome

    // Browser (`Collection::find_cards` with Anki search syntax + card info).
    func findCards(query: String) async throws -> [CardID]
    func browserRows(for cardIDs: [CardID]) async throws -> [BrowserRow]

    // Notes (`get_note`, `update_note_fields`, `add_tags`, `remove_tags`).
    func note(id: NoteID) async throws -> Note
    func updateNoteFields(noteID: NoteID, fields: [String: String]) async throws
    func addTags(noteIDs: [NoteID], tags: [String]) async throws
    func removeTags(noteIDs: [NoteID], tags: [String]) async throws

    // Media (`MediaStore::get_media`); `nil` when the file is absent.
    func mediaData(named filename: String) async throws -> Data?

    // Sync (`mata-sync` client). The stream finishes after `.finished` or throws.
    func sync() -> AsyncThrowingStream<SyncProgress, Error>
    func fullSync(_ direction: FullSyncDirection) -> AsyncThrowingStream<SyncProgress, Error>
}
