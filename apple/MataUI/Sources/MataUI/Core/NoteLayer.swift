import Foundation

// The Mata layer the apps edit beside Anki's tables (`mata_core::format`): note history,
// sync conflicts, typed notetype fields, note links, and how long history is kept.

/// A version of a note that was replaced or deleted.
public struct NoteRevision: Sendable, Hashable, Identifiable {
    public var id: Int64
    public var noteID: NoteID
    public var notetypeID: NotetypeID
    /// When this version was written, not when it was replaced.
    public var modified: Date
    public var fields: [String]
    public var tags: [String]
    /// The note was deleted; this is its last content.
    public var deleted: Bool
    /// This version had reached a sync server.
    public var synced: Bool

    public init(
        id: Int64, noteID: NoteID, notetypeID: NotetypeID, modified: Date, fields: [String], tags: [String],
        deleted: Bool = false, synced: Bool = false
    ) {
        self.id = id
        self.noteID = noteID
        self.notetypeID = notetypeID
        self.modified = modified
        self.fields = fields
        self.tags = tags
        self.deleted = deleted
        self.synced = synced
    }
}

/// What a sync merge had to decide between this device and the server.
public enum ConflictSubject: Sendable, Hashable {
    case noteField(ord: Int)
    /// The notetype or field count differed, so the whole note was decided at once.
    case wholeNote
    case cardSchedule
    case cardDeck
    /// Suspended or buried.
    case cardVisibility
    case cardFlag
}

/// One side of a conflict.
public enum ConflictValue: Sendable, Hashable {
    case field(String)
    case note(fields: [String], tags: [String])
    case schedule(due: Int64, intervalDays: Int64, reps: Int64, lapses: Int64)
    case deck(id: DeckID, name: String?)
    case visibility(CardVisibility)
    case flag(CardFlag)
    /// The note or card no longer exists.
    case gone
}

public struct SyncConflict: Sendable, Hashable, Identifiable {
    public var id: Int64
    public var subject: ConflictSubject
    /// The note the conflict is about (a card conflict's note); nil once deleted.
    public var noteID: NoteID?
    public var cardID: CardID?
    /// The merge kept this device's side (otherwise the server's).
    public var keptLocal: Bool
    /// What the collection holds now; later edits may have changed it since the sync.
    public var current: ConflictValue
    public var lost: ConflictValue
    public var modified: Date
    /// `takeLostValue` can bring `lost` back. A lost schedule cannot: the review log
    /// kept both sides' answers and the scheduler derives the due date from them.
    public var restorable: Bool

    public init(
        id: Int64, subject: ConflictSubject, noteID: NoteID?, cardID: CardID? = nil, keptLocal: Bool,
        current: ConflictValue, lost: ConflictValue, modified: Date, restorable: Bool
    ) {
        self.id = id
        self.subject = subject
        self.noteID = noteID
        self.cardID = cardID
        self.keptLocal = keptLocal
        self.current = current
        self.lost = lost
        self.modified = modified
        self.restorable = restorable
    }
}

/// What a notetype field holds. `html` is Anki's own (no Mata kind); the others are
/// Mata's, which Anki clients ignore.
public enum FieldKind: Sendable, Hashable {
    case text
    case html
    case audio
    case image
    case furigana
    case list(separator: String)

    /// The kinds the field editor offers; a list starts with the separator Anki decks
    /// most often use between items.
    public static let choices: [FieldKind] = [.html, .text, .furigana, .audio, .image, .list(separator: ",")]

    public var label: String {
        switch self {
        case .text: "Plain text"
        case .html: "Rich text"
        case .audio: "Audio"
        case .image: "Image"
        case .furigana: "Furigana"
        case .list: "List"
        }
    }

    /// Two lists are the same choice whatever their separators.
    public var choice: FieldKind {
        if case .list = self { return .list(separator: ",") }
        return self
    }
}

/// A field's content shape: one value of a kind, or a repeatable group of sub-fields,
/// which importers define and the field editor only shows.
public enum FieldContent: Sendable, Hashable {
    case single(FieldKind)
    case group(fields: [String])

    public var label: String {
        switch self {
        case .single(.list(let separator)): "List separated by \"\(separator)\""
        case .single(let kind): kind.label
        case .group(let fields): "Group: \(fields.joined(separator: ", "))"
        }
    }
}

public struct NotetypeField: Sendable, Hashable, Identifiable {
    /// Anki's stable field id, which renames and moves keep.
    public var id: Int64
    public var ord: Int
    public var name: String
    public var content: FieldContent

    public init(id: Int64, ord: Int, name: String, content: FieldContent = .single(.html)) {
        self.id = id
        self.ord = ord
        self.name = name
        self.content = content
    }
}

public enum NoteLinkKind: String, Sendable, Hashable, CaseIterable, Identifiable {
    /// This note mentions the other one.
    case reference
    /// Both notes study the same thing and bury each other. Symmetric.
    case sibling
    /// This note's new cards wait until the other note is learned.
    case prerequisite

    public var id: String { rawValue }

    public var isSymmetric: Bool { self == .sibling }

    public var label: String {
        switch self {
        case .reference: "Reference"
        case .sibling: "Sibling"
        case .prerequisite: "Prerequisite"
        }
    }

    /// How the link reads from one of its notes.
    public func label(outgoing: Bool) -> String {
        switch (self, outgoing) {
        case (.reference, true): "Refers to"
        case (.reference, false): "Referred to by"
        case (.sibling, _): "Sibling of"
        case (.prerequisite, true): "Learn after"
        case (.prerequisite, false): "Learn before"
        }
    }
}

public struct NoteLink: Sendable, Hashable, Identifiable {
    public var id: String
    public var kind: NoteLinkKind
    public var otherNoteID: NoteID
    /// The link points from this note to the other (meaningless for symmetric kinds).
    public var outgoing: Bool
    /// The other note's sort field as plain text.
    public var otherPreview: String

    public init(id: String, kind: NoteLinkKind, otherNoteID: NoteID, outgoing: Bool, otherPreview: String) {
        self.id = id
        self.kind = kind
        self.otherNoteID = otherNoteID
        self.outgoing = outgoing
        self.otherPreview = otherPreview
    }
}

/// How long this device keeps replaced and deleted note versions. A device setting: the
/// history replicates append-only, so each device may keep its own tail of it.
public enum HistoryRetention: Sendable, Hashable {
    case forever
    case days(Int)

    /// What the settings pickers offer; any positive day count is valid.
    public static let choices: [HistoryRetention] = [.forever, .days(365), .days(90), .days(30)]

    public var label: String {
        switch self {
        case .forever: "Forever"
        case .days(365): "1 year"
        case .days(let n): "\(n) days"
        }
    }
}

/// How notes move to another notetype (Browse ▸ Change Note Type): for each field of the
/// new notetype, the old field whose content it takes; for each new card type, the old
/// card type whose cards become its cards. `templates` is nil exactly when either
/// notetype is cloze: cloze cards keep their numbers.
public struct NotetypeChangeMap: Sendable, Hashable {
    public var fields: [Int?]
    public var templates: [Int?]?

    public init(fields: [Int?], templates: [Int?]?) {
        self.fields = fields
        self.templates = templates
    }
}

public struct ChangeNotetypeResult: Sendable, Hashable {
    public var changedNotes: Int
    public var removedCards: Int
    public var addedCards: Int

    public init(changedNotes: Int, removedCards: Int, addedCards: Int) {
        self.changedNotes = changedNotes
        self.removedCards = removedCards
        self.addedCards = addedCards
    }
}

/// The Mata layer on top of Anki's collection. Only Mata's own clients implement it;
/// screens that need it take `any MataLayerClient`.
public protocol MataLayerClient: MataCoreClient {
    // Note history (`Collection::note_history`, `deleted_notes`, `restore_note_revision`,
    // `undelete_note`). Restoring and undeleting are new edits, recorded and synced.
    /// Earlier versions of a note, oldest first.
    func noteHistory(_ noteID: NoteID) async throws -> [NoteRevision]
    /// Deleted notes with their last content, most recently deleted first.
    func deletedNotes() async throws -> [NoteRevision]
    func restoreRevision(_ revisionID: Int64) async throws
    /// Re-adds a deleted note as a new note with new cards in `deckID`.
    func undeleteNote(_ revisionID: Int64, into deckID: DeckID) async throws -> NoteID

    // Sync conflicts (`Collection::sync_conflicts`): what syncs merged with a collision.
    /// Newest first.
    func syncConflicts() async throws -> [SyncConflict]
    /// Brings the lost value back as a new edit and dismisses the conflict.
    func takeLostValue(_ conflictID: Int64) async throws
    func dismissConflict(_ conflictID: Int64) async throws

    // Notetype fields (`Collection::add_field` …). Each returns the fields afterwards.
    func notetypeFields(_ notetypeID: NotetypeID) async throws -> [NotetypeField]
    func addField(named name: String, at ord: Int, to notetypeID: NotetypeID) async throws -> [NotetypeField]
    func renameField(_ fieldID: Int64, to name: String, in notetypeID: NotetypeID) async throws -> [NotetypeField]
    func moveField(_ fieldID: Int64, to ord: Int, in notetypeID: NotetypeID) async throws -> [NotetypeField]
    func removeField(_ fieldID: Int64, from notetypeID: NotetypeID) async throws -> [NotetypeField]
    func setFieldKind(_ kind: FieldKind, of fieldID: Int64, in notetypeID: NotetypeID) async throws -> [NotetypeField]

    // Card types, styling and the notetype itself (`Collection::update_card_template`, …).
    // Like field edits these are schema changes: an Anki server's next sync is a full sync.
    func notetypeCSS(_ notetypeID: NotetypeID) async throws -> String
    func setNotetypeCSS(_ css: String, of notetypeID: NotetypeID) async throws
    /// Each card-type edit returns the notetype afterwards.
    func updateCardTemplate(_ template: TemplateSpec, at ord: Int, in notetypeID: NotetypeID) async throws -> Notetype
    func addCardTemplate(_ template: TemplateSpec, to notetypeID: NotetypeID) async throws -> Notetype
    /// Deletes the card type with every card made from it; refused for the last one.
    func removeCardTemplate(at ord: Int, from notetypeID: NotetypeID) async throws -> Notetype
    func renameNotetype(_ notetypeID: NotetypeID, to name: String) async throws -> Notetype
    /// A copy without notes.
    func cloneNotetype(_ notetypeID: NotetypeID, named name: String) async throws -> Notetype
    /// Deletes the notetype with its notes and cards; refused for the last notetype.
    func deleteNotetype(_ notetypeID: NotetypeID) async throws -> DeleteNotesResult
    /// Upstream's default map: same names first, then the unclaimed old ones in order.
    func defaultNotetypeChange(from oldID: NotetypeID, to newID: NotetypeID) async throws -> NotetypeChangeMap
    /// Moves notes, all of `oldID`, to `newID`: cards of unmapped card types are deleted
    /// and the notes get the cards their new notetype asks for. A schema change.
    func changeNotetype(
        of noteIDs: [NoteID], from oldID: NotetypeID, to newID: NotetypeID, map: NotetypeChangeMap
    ) async throws -> ChangeNotetypeResult

    // Note links (`Collection::note_links`, `link_notes`, `unlink_notes`).
    func noteLinks(_ noteID: NoteID) async throws -> [NoteLink]
    func linkNote(_ noteID: NoteID, to otherNoteID: NoteID, kind: NoteLinkKind) async throws -> NoteLink
    func removeLink(_ link: NoteLink, of noteID: NoteID) async throws

    // History retention (`Collection::history_retention`, local to this device).
    func historyRetention() async throws -> HistoryRetention
    func setHistoryRetention(_ retention: HistoryRetention) async throws
    /// Prunes what the setting no longer keeps; returns how many versions went.
    func applyHistoryRetention() async throws -> Int
}
