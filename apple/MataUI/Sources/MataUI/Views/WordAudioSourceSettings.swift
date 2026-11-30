import SwiftUI

/// Where "Find Audio" looks, in order: reorder, remove, and add custom sources. Shared by
/// the iOS and macOS settings.
public struct WordAudioSourceSettings: View {
    @AppStorage(WordAudioSources.key) private var stored = WordAudioSources()
    @State private var adding = false
    @Environment(\.mataTheme) private var theme

    public init() {}

    public var body: some View {
        List {
            Section {
                ForEach(Array(stored.sources.enumerated()), id: \.offset) { _, source in
                    VStack(alignment: .leading, spacing: Spacing.xs) {
                        Text(source.name)
                        Text(detail(of: source))
                            .font(TypeScale.caption)
                            .foregroundStyle(theme.palette.secondaryText)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    .contextMenu {
                        Button("Remove", role: .destructive) { remove(source) }
                    }
                }
                .onMove { stored.sources.move(fromOffsets: $0, toOffset: $1) }
                .onDelete { stored.sources.remove(atOffsets: $0) }
                if stored.sources.isEmpty {
                    Text("No sources: Find Audio has nowhere to look.")
                        .foregroundStyle(theme.palette.secondaryText)
                }
            } footer: {
                Text("Find Audio asks these in order and lists every recording they have. Drag to reorder.")
            }
            Section {
                Button("Add Custom Source…") { adding = true }
                    .accessibilityIdentifier("wordAudio.addSource")
                if !stored.sources.contains(.japanesePod101) {
                    Button("Add JapanesePod101") { stored.sources.append(.japanesePod101) }
                }
            } footer: {
                Text("A custom source is a URL with {term} and {reading} where the word goes. \"Audio\" URLs answer with the recording; \"Source list\" URLs answer with Yomitan's audio source list, like the Yomitan Local Audio Server, reached over your network or VPN.")
            }
        }
        .navigationTitle("Word Audio")
        .inlineNavigationTitle()
        #if os(iOS)
        .toolbar { EditButton() }
        #endif
        .sheet(isPresented: $adding) {
            NavigationStack {
                CustomAudioSourceForm { stored.sources.append($0) }
            }
        }
    }

    private func detail(of source: WordAudioSource) -> String {
        switch source {
        case .japanesePod101: "Dictionary recordings, no setup"
        case .url(_, let template): "Audio · \(template)"
        case .json(_, let template): "Source list · \(template)"
        }
    }

    private func remove(_ source: WordAudioSource) {
        if let index = stored.sources.firstIndex(of: source) { stored.sources.remove(at: index) }
    }
}

private struct CustomAudioSourceForm: View {
    enum Kind: String, CaseIterable, Identifiable {
        case audio = "Audio"
        case list = "Source list"
        var id: Self { self }
    }

    let onAdd: (WordAudioSource) -> Void
    @State private var name = ""
    @State private var kind = Kind.list
    @State private var template = "http://localhost:5050/?term={term}&reading={reading}"
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        Form {
            TextField("Name", text: $name)
                .accessibilityIdentifier("wordAudio.sourceName")
            Picker("Answers with", selection: $kind) {
                ForEach(Kind.allCases) { Text($0.rawValue).tag($0) }
            }
            TextField("URL", text: $template, axis: .vertical)
                .accessibilityIdentifier("wordAudio.sourceURL")
                .autocorrectionDisabled()
                #if os(iOS)
                .textInputAutocapitalization(.never)
                .keyboardType(.URL)
                #endif
            if let problem {
                Text(problem).font(TypeScale.caption).foregroundStyle(.red)
            }
        }
        .formStyle(.grouped)
        .navigationTitle("Custom Source")
        .inlineNavigationTitle()
        .toolbar {
            ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
            ToolbarItem(placement: .confirmationAction) {
                Button("Add") {
                    let name = name.trimmingCharacters(in: .whitespaces)
                    let template = template.trimmingCharacters(in: .whitespaces)
                    onAdd(kind == .audio ? .url(name: name, template: template) : .json(name: name, template: template))
                    dismiss()
                }
                .disabled(problem != nil)
            }
        }
    }

    private var problem: String? { WordAudioSource.problem(name: name, template: template) }
}
