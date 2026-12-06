import SwiftUI
import UniformTypeIdentifiers

/// Reusable field editor row with a lightweight formatting & Cloze toolbar, media file
/// attachment, per-field raw HTML toggle (`</>`), optional sticky pin (Add Note), and
/// optional Word Audio lookup button.
public struct FieldEditorRow: View {
    private let name: String
    @Binding private var value: String
    private let accessibilityPrefix: String
    private let showPin: Bool
    private let isPinned: Bool
    private let onTogglePin: (() -> Void)?
    private let showFindAudio: Bool
    private let onFindAudio: (() -> Void)?
    private let onAttachMedia: ((String, Data) async throws -> String)?
    private let onEdited: (() -> Void)?
    private let onSubmitField: (() -> Void)?

    @State private var showRawHTML = false
    @State private var showFormattingBar = false
    @State private var importingMedia = false
    @State private var attachError: String?
    @Environment(\.mataTheme) private var theme

    public init(
        name: String,
        value: Binding<String>,
        accessibilityPrefix: String = "noteEditor",
        showPin: Bool = false,
        isPinned: Bool = false,
        onTogglePin: (() -> Void)? = nil,
        showFindAudio: Bool = false,
        onFindAudio: (() -> Void)? = nil,
        onAttachMedia: ((String, Data) async throws -> String)? = nil,
        onEdited: (() -> Void)? = nil,
        onSubmitField: (() -> Void)? = nil
    ) {
        self.name = name
        self._value = value
        self.accessibilityPrefix = accessibilityPrefix
        self.showPin = showPin
        self.isPinned = isPinned
        self.onTogglePin = onTogglePin
        self.showFindAudio = showFindAudio
        self.onFindAudio = onFindAudio
        self.onAttachMedia = onAttachMedia
        self.onEdited = onEdited
        self.onSubmitField = onSubmitField
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: Spacing.xs) {
            headerRow
            if showFormattingBar {
                formattingBar
            }
            if !showRawHTML && FieldEditorFormatting.containsHTML(value) {
                Text(AnkiFieldText.plainText(value))
                    .font(TypeScale.caption)
                    .foregroundStyle(theme.palette.secondaryText)
                    .lineLimit(2)
                    .padding(.vertical, 2)
            }
            TextField(name, text: $value, axis: .vertical)
                .font(showRawHTML ? .system(.body, design: .monospaced) : TypeScale.body)
                .lineLimit(1...8)
                .accessibilityIdentifier("\(accessibilityPrefix).field.\(name)")
                .onChange(of: value) { _, _ in onEdited?() }
                .onSubmit { onSubmitField?() }
            if let attachError {
                Text(attachError)
                    .font(TypeScale.caption)
                    .foregroundStyle(.red)
            }
        }
        .fileImporter(
            isPresented: $importingMedia,
            allowedContentTypes: [.image, .audio],
            allowsMultipleSelection: false
        ) { result in
            handleFileImport(result)
        }
    }

    @ViewBuilder
    private var headerRow: some View {
        HStack(spacing: Spacing.s) {
            Text(name)
                .font(TypeScale.caption)
                .foregroundStyle(theme.palette.secondaryText)
            Spacer()
            if showPin, let onTogglePin {
                Button(action: onTogglePin) {
                    Image(systemName: isPinned ? "pin.fill" : "pin")
                        .font(TypeScale.caption)
                        .foregroundStyle(isPinned ? theme.palette.accent : theme.palette.secondaryText)
                }
                .buttonStyle(.borderless)
                .help(isPinned ? "Unpin field" : "Pin field across consecutive adds")
                .accessibilityIdentifier("\(accessibilityPrefix).pin.\(name)")
            }
            if showFindAudio, let onFindAudio {
                Button(action: onFindAudio) {
                    Label("Find Audio", systemImage: "waveform.badge.magnifyingglass")
                        .font(TypeScale.caption)
                }
                .buttonStyle(.borderless)
                .accessibilityIdentifier("\(accessibilityPrefix).findAudio.\(name)")
            }
            if onAttachMedia != nil {
                Button {
                    importingMedia = true
                } label: {
                    Image(systemName: "paperclip")
                        .font(TypeScale.caption)
                }
                .buttonStyle(.borderless)
                .help("Attach image or audio")
                .accessibilityIdentifier("\(accessibilityPrefix).attach.\(name)")
            }
            Button {
                showFormattingBar.toggle()
            } label: {
                Image(systemName: "textformat")
                    .font(TypeScale.caption)
                    .foregroundStyle(showFormattingBar ? theme.palette.accent : theme.palette.secondaryText)
            }
            .buttonStyle(.borderless)
            .help("Toggle formatting toolbar")
            Button {
                showRawHTML.toggle()
            } label: {
                Image(systemName: "chevron.left.forwardslash.chevron.right")
                    .font(TypeScale.caption)
                    .foregroundStyle(showRawHTML ? theme.palette.accent : theme.palette.secondaryText)
            }
            .buttonStyle(.borderless)
            .help(showRawHTML ? "Standard view" : "Raw HTML source")
            .accessibilityIdentifier("\(accessibilityPrefix).rawHTML.\(name)")
        }
    }

    private var formattingBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: Spacing.xs) {
                formatButton("B", action: .bold).bold()
                formatButton("I", action: .italic).italic()
                formatButton("U", action: .underline).underline()
                formatButton("S", action: .strikethrough).strikethrough()
                formatButton("<>", action: .code)
                formatButton("{{c+}}", action: .clozeNext)
                formatButton("{{c=}}", action: .clozeSame)
                formatButton("Clear", action: .clearFormatting)
            }
        }
    }

    private func formatButton(_ title: String, action: FieldFormatAction) -> some View {
        Button(title) {
            value = FieldEditorFormatting.apply(action, to: value)
            onEdited?()
        }
        .font(TypeScale.caption)
        .buttonStyle(.bordered)
        .controlSize(.small)
    }

    private func handleFileImport(_ result: Result<[URL], Error>) {
        guard let onAttachMedia else { return }
        switch result {
        case .failure(let error):
            attachError = String(describing: error)
        case .success(let urls):
            guard let url = urls.first else { return }
            let access = url.startAccessingSecurityScopedResource()
            defer { if access { url.stopAccessingSecurityScopedResource() } }
            do {
                let data = try Data(contentsOf: url)
                let filename = FieldEditorFormatting.sanitizedMediaFilename(from: url)
                Task {
                    do {
                        let markup = try await onAttachMedia(filename, data)
                        if value.isEmpty {
                            value = markup
                        } else {
                            value += " \(markup)"
                        }
                        attachError = nil
                        onEdited?()
                    } catch {
                        attachError = String(describing: error)
                    }
                }
            } catch {
                attachError = String(describing: error)
            }
        }
    }
}

/// Token-style tag chip editor backed by space-separated `tagsText`, with inline
/// autocomplete suggestions from the collection's existing tags.
public struct TagChipsEditor: View {
    @Binding private var tagsText: String
    private let allTags: [String]
    private let accessibilityIdentifier: String
    private let onChanged: (() -> Void)?
    private let onCommit: (() -> Void)?

    @State private var draft = ""
    @Environment(\.mataTheme) private var theme

    public init(
        tagsText: Binding<String>,
        allTags: [String],
        accessibilityIdentifier: String = "noteEditor.tags",
        onChanged: (() -> Void)? = nil,
        onCommit: (() -> Void)? = nil
    ) {
        self._tagsText = tagsText
        self.allTags = allTags
        self.accessibilityIdentifier = accessibilityIdentifier
        self.onChanged = onChanged
        self.onCommit = onCommit
    }

    private var chips: [String] {
        NoteEditorViewModel.parseTags(tagsText)
    }

    private var suggestions: [String] {
        let needle = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !needle.isEmpty else { return [] }
        let existing = Set(chips)
        return allTags
            .filter { !existing.contains($0) && $0.localizedCaseInsensitiveContains(needle) }
            .prefix(8)
            .map { $0 }
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: Spacing.xs) {
            if !chips.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: Spacing.xs) {
                        ForEach(chips, id: \.self) { tag in
                            HStack(spacing: 4) {
                                Text(tag).font(TypeScale.caption)
                                Button {
                                    removeTag(tag)
                                } label: {
                                    Image(systemName: "xmark.circle.fill")
                                        .font(.caption2)
                                        .foregroundStyle(theme.palette.secondaryText)
                                }
                                .buttonStyle(.plain)
                            }
                            .padding(.horizontal, 8)
                            .padding(.vertical, 4)
                            .background(theme.palette.surface)
                            .clipShape(Capsule())
                        }
                    }
                }
            }

            TextField("Add tag…", text: $draft)
                .accessibilityIdentifier(accessibilityIdentifier)
                #if os(iOS)
                .textInputAutocapitalization(.never)
                #endif
                .autocorrectionDisabled()
                .onChange(of: draft) { _, next in
                    if next.contains(where: \.isWhitespace) {
                        commitDraft()
                    }
                }
                .onSubmit {
                    commitDraft()
                    onCommit?()
                }

            if !suggestions.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: Spacing.xs) {
                        ForEach(suggestions, id: \.self) { tag in
                            Button(tag) {
                                addTag(tag)
                                draft = ""
                            }
                            .font(TypeScale.caption)
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                        }
                    }
                }
            }
        }
    }

    private func commitDraft() {
        let tokens = draft.split(whereSeparator: \.isWhitespace).map(String.init)
        guard !tokens.isEmpty else { return }
        for token in tokens {
            addTag(token)
        }
        draft = ""
    }

    private func addTag(_ tag: String) {
        var current = chips
        if !current.contains(tag) {
            current.append(tag)
            tagsText = current.joined(separator: " ")
            onChanged?()
        }
    }

    private func removeTag(_ tag: String) {
        let next = chips.filter { $0 != tag }
        tagsText = next.joined(separator: " ")
        onChanged?()
    }
}
