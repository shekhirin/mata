import SwiftUI

/// Batch Add/Remove tags sheet for selected notes in the browser.
public struct BatchTagsSheet: View {
    public enum Mode: String, Sendable {
        case add = "Add Tags"
        case remove = "Remove Tags"
    }

    private let noteIDs: [NoteID]
    private let mode: Mode
    private let client: any MataCoreClient
    private let onDone: () -> Void

    @State private var tagsText = ""
    @State private var allTags: [String] = []
    @State private var error: String?
    @State private var isRunning = false
    @Environment(\.dismiss) private var dismiss

    public init(noteIDs: [NoteID], mode: Mode, client: any MataCoreClient, onDone: @escaping () -> Void) {
        self.noteIDs = noteIDs
        self.mode = mode
        self.client = client
        self.onDone = onDone
    }

    private var parsedTags: [String] {
        tagsText.split(whereSeparator: \.isWhitespace).map(String.init)
    }

    private var filteredSuggestions: [String] {
        let needle = tagsText.split(whereSeparator: \.isWhitespace).last.map(String.init) ?? ""
        let chosen = Set(parsedTags)
        return allTags
            .filter { !chosen.contains($0) && (needle.isEmpty || $0.localizedCaseInsensitiveContains(needle)) }
            .prefix(12)
            .map { $0 }
    }

    public var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("space separated tags", text: $tagsText)
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        #endif
                        .autocorrectionDisabled()
                } header: {
                    Text("\(noteIDs.count) \(noteIDs.count == 1 ? "note" : "notes") selected")
                }

                if !filteredSuggestions.isEmpty {
                    Section("Existing Tags") {
                        ForEach(filteredSuggestions, id: \.self) { tag in
                            Button(tag) { appendTag(tag) }
                        }
                    }
                }

                if let error {
                    Section { Text(error).foregroundStyle(.red) }
                }
            }
            #if os(macOS)
            .formStyle(.grouped)
            #endif
            .navigationTitle(mode.rawValue)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Apply") { Task { await apply() } }
                        .disabled(parsedTags.isEmpty || isRunning)
                }
            }
            .task {
                allTags = (try? await client.tags()) ?? []
            }
        }
        #if os(macOS)
        .frame(minWidth: 380, minHeight: 300)
        #endif
    }

    private func appendTag(_ tag: String) {
        var parts = parsedTags
        if !parts.contains(tag) {
            parts.append(tag)
        }
        tagsText = parts.joined(separator: " ") + " "
    }

    private func apply() async {
        isRunning = true
        defer { isRunning = false }
        do {
            switch mode {
            case .add:
                try await client.addTags(noteIDs: noteIDs, tags: parsedTags)
            case .remove:
                try await client.removeTags(noteIDs: noteIDs, tags: parsedTags)
            }
            onDone()
            dismiss()
        } catch {
            self.error = String(describing: error)
        }
    }
}

/// Batch Find & Replace sheet across selected notes.
public struct FindReplaceSheet: View {
    private let noteIDs: [NoteID]
    private let fieldNames: [String]
    private let client: any MataCoreClient
    private let onDone: () -> Void

    @State private var pattern = ""
    @State private var replacement = ""
    @State private var selectedField: String = ""
    @State private var useRegex = false
    @State private var ignoreCase = true
    @State private var resultMessage: String?
    @State private var error: String?
    @State private var isRunning = false
    @Environment(\.dismiss) private var dismiss

    public init(
        noteIDs: [NoteID],
        fieldNames: [String],
        client: any MataCoreClient,
        onDone: @escaping () -> Void
    ) {
        self.noteIDs = noteIDs
        self.fieldNames = fieldNames
        self.client = client
        self.onDone = onDone
    }

    public var body: some View {
        NavigationStack {
            Form {
                Section("\(noteIDs.count) \(noteIDs.count == 1 ? "note" : "notes") selected") {
                    TextField("Find", text: $pattern)
                    TextField("Replace with", text: $replacement)
                    Picker("In", selection: $selectedField) {
                        Text("All Fields").tag("")
                        ForEach(fieldNames, id: \.self) { name in
                            Text(name).tag(name)
                        }
                    }
                }
                Section {
                    Toggle("Ignore case", isOn: $ignoreCase)
                    Toggle("Treat input as regular expression", isOn: $useRegex)
                }
                if let resultMessage {
                    Section { Text(resultMessage).foregroundStyle(.secondary) }
                }
                if let error {
                    Section { Text(error).foregroundStyle(.red) }
                }
            }
            #if os(macOS)
            .formStyle(.grouped)
            #endif
            .navigationTitle("Find and Replace")
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Replace") { Task { await run() } }
                        .disabled(pattern.isEmpty || isRunning)
                }
            }
        }
        #if os(macOS)
        .frame(minWidth: 420, minHeight: 320)
        #endif
    }

    private func run() async {
        isRunning = true
        defer { isRunning = false }
        do {
            let summary = try await client.findAndReplace(
                noteIDs: noteIDs,
                fieldName: selectedField.isEmpty ? nil : selectedField,
                pattern: pattern,
                replacement: replacement,
                useRegex: useRegex,
                ignoreCase: ignoreCase
            )
            resultMessage = "Updated \(summary.updatedNotes) notes (\(summary.replacements) replacements)."
            error = nil
            onDone()
        } catch {
            self.error = String(describing: error)
        }
    }
}

/// Batch Reposition New Cards sheet.
public struct RepositionCardsSheet: View {
    private let cardIDs: [CardID]
    private let client: any MataCoreClient
    private let onDone: () -> Void

    @State private var start = 0
    @State private var step = 1
    @State private var randomize = false
    @State private var shift = true
    @State private var error: String?
    @State private var isRunning = false
    @Environment(\.dismiss) private var dismiss

    public init(cardIDs: [CardID], client: any MataCoreClient, onDone: @escaping () -> Void) {
        self.cardIDs = cardIDs
        self.client = client
        self.onDone = onDone
    }

    public var body: some View {
        NavigationStack {
            Form {
                Section("\(cardIDs.count) \(cardIDs.count == 1 ? "card" : "cards") selected") {
                    Stepper("Start position: \(start)", value: $start, in: 0...1_000_000)
                    Stepper("Step: \(step)", value: $step, in: 1...1000)
                    Toggle("Randomize order", isOn: $randomize)
                    Toggle("Shift position of existing cards", isOn: $shift)
                }
                if let error {
                    Section { Text(error).foregroundStyle(.red) }
                }
            }
            #if os(macOS)
            .formStyle(.grouped)
            #endif
            .navigationTitle("Reposition New Cards")
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Reposition") { Task { await apply() } }
                        .disabled(isRunning)
                }
            }
        }
        #if os(macOS)
        .frame(minWidth: 380, minHeight: 260)
        #endif
    }

    private func apply() async {
        isRunning = true
        defer { isRunning = false }
        do {
            _ = try await client.repositionNewCards(
                cardIDs,
                start: Int64(start),
                step: Int64(step),
                randomize: randomize,
                shift: shift
            )
            onDone()
            dismiss()
        } catch {
            self.error = String(describing: error)
        }
    }
}
