import Foundation
import Observation

/// What the editor works on: an existing note, or a new one of a chosen notetype/deck.
public enum NoteEditorTarget: Sendable, Hashable {
    case existing(NoteID)
    case new(notetypeID: NotetypeID?, deckID: DeckID?)
}

/// Creates a note; injected because adding notes is not part of `MataCoreClient`
/// (the macOS/iOS apps call the core directly so duplicate handling stays explicit).
public typealias NoteAdder = @Sendable (
    _ notetypeID: NotetypeID, _ deckID: DeckID, _ fields: [String], _ tags: [String]
) async throws -> NoteID

public struct EditableField: Sendable, Hashable, Identifiable {
    public var name: String
    public var value: String
    public var id: String { name }

    public init(name: String, value: String) {
        self.name = name
        self.value = value
    }
}

@MainActor
@Observable
public final class NoteEditorViewModel {
    public enum Phase: Sendable, Hashable {
        case loading
        case editing
        case saving
        case saved(NoteID)
        case failed(String)
    }

    public enum AutoSaveStatus: Sendable, Hashable {
        case idle
        case saving
        case saved
        case error(String)
    }

    public private(set) var phase: Phase = .loading
    public private(set) var autoSaveStatus: AutoSaveStatus = .idle
    public var fields: [EditableField] = []
    /// Space-separated, as Anki's tag editor.
    public var tagsText = ""
    public private(set) var notetypes: [Notetype] = []
    public private(set) var decks: [DeckSummary] = []
    public var lastError: String?

    public private(set) var notetypeID: NotetypeID?
    public var deckID: DeckID?
    /// Fields offering "Find Audio", by index. Empty when the client cannot look up audio.
    public private(set) var audioFields: Set<Int> = []
    /// Existing collection tags for autocomplete in `TagChipsEditor`.
    public private(set) var availableTags: [String] = []
    /// Field names kept across consecutive `startAnother()` adds (Add Note sticky fields).
    public private(set) var pinnedFields: Set<String> = []
    /// Non-nil when `canAddNote` reports a duplicate while composing a new note.
    public private(set) var duplicateWarning: String?

    public let target: NoteEditorTarget
    private let client: any MataCoreClient
    private let adder: NoteAdder?
    private var originalTags: [String] = []
    private var originalFields: [String] = []
    private var autoSaveTask: Task<Void, Never>?
    private var duplicateCheckTask: Task<Void, Never>?

    public init(target: NoteEditorTarget, client: any MataCoreClient, adder: NoteAdder? = nil) {
        self.target = target
        self.client = client
        self.adder = adder
        if case .new(let notetypeID, let deckID) = target {
            self.notetypeID = notetypeID
            self.deckID = deckID
        }
    }

    public var isNew: Bool {
        if case .new = target { return true }
        return false
    }

    /// The Mata layer (history, links) of an existing note, when the client has one.
    public var layer: (noteID: NoteID, client: any MataLayerClient)? {
        guard case .existing(let id) = target, let layer = client as? any MataLayerClient else { return nil }
        return (id, layer)
    }

    public var currentNotetype: Notetype? {
        notetypes.first { $0.id == notetypeID }
    }

    /// Anki refuses notes whose first field is empty (it is the duplicate key).
    public var canSave: Bool {
        guard phase == .editing, let first = fields.first else { return false }
        if isNew, adder == nil || deckID == nil { return false }
        return !first.value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    public var hasChanges: Bool {
        fields.map(\.value) != originalFields || Self.parseTags(tagsText) != originalTags
    }

    public func load() async {
        phase = .loading
        do {
            notetypes = try await client.notetypes()
            switch target {
            case .existing(let id):
                let note = try await client.note(id: id)
                guard let notetype = notetypes.first(where: { $0.id == note.notetypeID }) else {
                    throw MataCoreError.notFound("notetype \(note.notetypeID)")
                }
                notetypeID = notetype.id
                fields = zip(notetype.fields, note.fields + Array(repeating: "", count: max(0, notetype.fields.count - note.fields.count)))
                    .map { EditableField(name: $0, value: $1) }
                originalTags = note.tags
                tagsText = note.tags.joined(separator: " ")
            case .new:
                decks = try await client.decks()
                if notetypeID == nil || currentNotetype == nil {
                    notetypeID = (notetypes.first { $0.name == "Basic" } ?? notetypes.first)?.id
                }
                if deckID == nil || !decks.contains(where: { $0.id == deckID }) {
                    deckID = decks.first?.id
                }
                resetFieldsForNotetype()
                originalTags = []
            }
            originalFields = fields.map(\.value)
            availableTags = (try? await client.tags()) ?? []
            phase = .editing
            await refreshAudioFields()
        } catch {
            phase = .failed(String(describing: error))
        }
    }

    private var wordAudio: (any WordAudioClient)? { client as? any WordAudioClient }

    private func refreshAudioFields() async {
        guard let wordAudio, let notetypeID else {
            audioFields = []
            return
        }
        do {
            let targets = try await wordAudio.wordAudioTargets(notetypeID: notetypeID, fields: fields.map(\.value))
            guard notetypeID == self.notetypeID else { return }
            audioFields = Set(targets.map(\.fieldIndex))
        } catch {
            audioFields = []
        }
    }

    /// A picker for the word as the note says it now, unsaved edits included; nil with
    /// `lastError` set when there is no word to look up yet.
    public func audioPicker(forField index: Int, sources: [WordAudioSource]) async -> WordAudioPickerModel? {
        guard let wordAudio, let notetypeID, audioFields.contains(index) else { return nil }
        do {
            let targets = try await wordAudio.wordAudioTargets(notetypeID: notetypeID, fields: fields.map(\.value))
            guard let target = targets.first(where: { $0.fieldIndex == index }), let term = target.term else {
                lastError = "Fill in the word first, then find its audio."
                return nil
            }
            lastError = nil
            return WordAudioPickerModel(client: wordAudio, term: term, reading: target.reading, sources: sources)
        } catch {
            lastError = String(describing: error)
            return nil
        }
    }

    /// Puts a picked clip in the field, replacing what it held.
    public func setAudio(_ value: String, forField index: Int) {
        guard fields.indices.contains(index) else { return }
        fields[index].value = value
    }

    /// Switching notetype only makes sense for a new note; field values carry over by name.
    public func selectNotetype(_ id: NotetypeID) {
        guard isNew, id != notetypeID else { return }
        notetypeID = id
        resetFieldsForNotetype()
        Task { await refreshAudioFields() }
    }

    private func resetFieldsForNotetype() {
        let previous = Dictionary(fields.map { ($0.name, $0.value) }, uniquingKeysWith: { first, _ in first })
        fields = (currentNotetype?.fields ?? []).map { EditableField(name: $0, value: previous[$0] ?? "") }
    }

    public func save() async {
        guard canSave else { return }
        phase = .saving
        let values = fields.map(\.value)
        let tags = Self.parseTags(tagsText)
        do {
            switch target {
            case .existing(let id):
                if values != originalFields || tags != originalTags {
                    try await client.updateNote(
                        noteID: id,
                        fields: Dictionary(fields.map { ($0.name, $0.value) }, uniquingKeysWith: { first, _ in first }),
                        tags: tags
                    )
                }
                originalFields = values
                originalTags = tags
                phase = .saved(id)
            case .new:
                guard let adder, let notetypeID, let deckID else { throw MataCoreError.invalidInput("no deck or notetype") }
                let id = try await adder(notetypeID, deckID, values, tags)
                phase = .saved(id)
            }
            lastError = nil
        } catch {
            lastError = String(describing: error)
            phase = .editing
        }
    }

    /// Deletes the existing note (and its cards); returns `true` on success.
    public func deleteNote() async -> Bool {
        autoSaveTask?.cancel()
        guard case .existing(let id) = target else { return false }
        phase = .saving
        do {
            _ = try await client.deleteNotes([id])
            lastError = nil
            return true
        } catch {
            lastError = String(describing: error)
            phase = .editing
            return false
        }
    }

    /// Saves pending edits to an existing note without leaving `.editing` phase (for
    /// inline auto-save inspectors). Returns `true` when an edit was persisted.
    @discardableResult
    public func autoSaveIfNeeded() async -> Bool {
        guard case .existing(let id) = target, hasChanges, canSave else { return false }
        autoSaveStatus = .saving
        let values = fields.map(\.value)
        let tags = Self.parseTags(tagsText)
        do {
            try await client.updateNote(
                noteID: id,
                fields: Dictionary(fields.map { ($0.name, $0.value) }, uniquingKeysWith: { first, _ in first }),
                tags: tags
            )
            originalFields = values
            originalTags = tags
            lastError = nil
            autoSaveStatus = .saved
            return true
        } catch {
            let message = String(describing: error)
            lastError = message
            autoSaveStatus = .error(message)
            return false
        }
    }

    /// Debounces auto-save while typing so `collection.mata` records one history revision
    /// per logical pause rather than per keystroke.
    public func scheduleAutoSave(debounceMs: UInt64 = 700, onSaved: (@MainActor () -> Void)? = nil) {
        guard !isNew, phase == .editing else { return }
        autoSaveTask?.cancel()
        autoSaveTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: debounceMs * 1_000_000)
            guard !Task.isCancelled, let self else { return }
            if await self.autoSaveIfNeeded() {
                onSaved?()
            }
        }
    }

    /// Immediately persists any pending auto-save edits (called on blur / selection switch).
    public func flushAutoSave(onSaved: (@MainActor () -> Void)? = nil) async {
        autoSaveTask?.cancel()
        autoSaveTask = nil
        if await autoSaveIfNeeded() {
            onSaved?()
        }
    }

    /// Prefills a new-note form from an existing template note (AnkiConnect `guiAddCards`).
    public func prefill(from noteID: NoteID) async {
        guard isNew else { return }
        do {
            let note = try await client.note(id: noteID)
            if notetypes.isEmpty {
                notetypes = try await client.notetypes()
            }
            guard let notetype = notetypes.first(where: { $0.id == note.notetypeID }) else { return }
            notetypeID = notetype.id
            fields = zip(
                notetype.fields,
                note.fields + Array(repeating: "", count: max(0, notetype.fields.count - note.fields.count))
            ).map { EditableField(name: $0, value: $1) }
            tagsText = note.tags.joined(separator: " ")
            originalFields = fields.map(\.value)
            originalTags = note.tags
            await refreshAudioFields()
        } catch {
            lastError = String(describing: error)
        }
    }

    /// Prepares a blank form for the next note, keeping notetype, deck, tags, and any
    /// pinned/sticky fields (Anki's sticky fields + add dialog behavior).
    public func startAnother() {
        guard isNew else { return }
        fields = fields.map { field in
            EditableField(name: field.name, value: pinnedFields.contains(field.name) ? field.value : "")
        }
        originalFields = fields.map(\.value)
        duplicateWarning = nil
        phase = .editing
    }

    public func togglePin(fieldName: String) {
        if pinnedFields.contains(fieldName) {
            pinnedFields.remove(fieldName)
        } else {
            pinnedFields.insert(fieldName)
        }
    }

    /// Stores a media file via `MataCoreClient.storeMedia` and returns its Anki field markup.
    public func attachMedia(filename: String, data: Data) async throws -> String {
        try await client.storeMedia(filename: filename, data: data)
        return FieldEditorFormatting.mediaMarkup(for: filename)
    }

    /// Runs a debounced `canAddNote` duplicate check when composing a new note.
    public func scheduleDuplicateCheck(debounceMs: UInt64 = 250) {
        guard isNew else {
            duplicateWarning = nil
            return
        }
        duplicateCheckTask?.cancel()
        guard let first = fields.first?.value.trimmingCharacters(in: .whitespacesAndNewlines), !first.isEmpty else {
            duplicateWarning = nil
            return
        }
        duplicateCheckTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: debounceMs * 1_000_000)
            guard !Task.isCancelled, let self else { return }
            await self.checkDuplicateNow()
        }
    }

    public func checkDuplicateNow() async {
        guard isNew, let deckID, let notetypeID else {
            duplicateWarning = nil
            return
        }
        let values = fields.map(\.value)
        let first = (values.first ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !first.isEmpty else {
            duplicateWarning = nil
            return
        }
        do {
            let result = try await client.canAddNote(
                deckID: deckID,
                notetypeID: notetypeID,
                fields: values,
                tags: Self.parseTags(tagsText)
            )
            duplicateWarning = result.isDuplicate ? "A note with this first field already exists." : nil
        } catch {
            duplicateWarning = nil
        }
    }

    static func parseTags(_ text: String) -> [String] {
        var seen = Set<String>()
        return text.split(whereSeparator: \.isWhitespace).map(String.init).filter { seen.insert($0).inserted }
    }
}
