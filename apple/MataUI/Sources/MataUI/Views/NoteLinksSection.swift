import SwiftUI

/// The note editor's links: what this note refers to, its siblings and prerequisites.
public struct NoteLinksSection: View {
    let model: NoteLinksModel
    @State private var adding = false
    @Environment(\.mataTheme) private var theme

    public init(model: NoteLinksModel) {
        self.model = model
    }

    public var body: some View {
        Section {
            ForEach(model.links) { link in
                HStack {
                    VStack(alignment: .leading, spacing: Spacing.xs) {
                        Text(link.otherPreview).lineLimit(1)
                        Text(link.kind.label(outgoing: link.outgoing))
                            .font(TypeScale.caption)
                            .foregroundStyle(theme.palette.secondaryText)
                    }
                    Spacer()
                    Button(role: .destructive) {
                        Task { await model.remove(link) }
                    } label: {
                        Image(systemName: "minus.circle")
                    }
                    .buttonStyle(.borderless)
                    .accessibilityLabel("Remove link")
                }
            }
            Button("Add Link…", systemImage: "link") { adding = true }
                .accessibilityIdentifier("noteEditor.addLink")
            if let error = model.lastError {
                Text(error).foregroundStyle(.red)
            }
        } header: {
            Text("Links")
        } footer: {
            Text("Siblings bury each other; a prerequisite's note is learned first. Anki ignores links.")
        }
        .task { await model.load() }
        .sheet(isPresented: $adding) {
            NavigationStack { NoteLinkPicker(model: model) { adding = false } }
        }
    }
}

/// Finds the note to link with Anki search syntax.
struct NoteLinkPicker: View {
    @Bindable var model: NoteLinksModel
    let done: () -> Void
    @State private var kind = NoteLinkKind.reference

    var body: some View {
        List {
            Picker("Kind", selection: $kind) {
                ForEach(NoteLinkKind.allCases) { Text($0.label).tag($0) }
            }
            .pickerStyle(.segmented)
            .accessibilityIdentifier("noteLink.kind")
            ForEach(model.candidates, id: \.id) { candidate in
                Button(candidate.preview) {
                    Task {
                        await model.link(to: candidate.id, kind: kind)
                        if model.lastError == nil { done() }
                    }
                }
            }
            if let error = model.lastError {
                Text(error).foregroundStyle(.red)
            }
        }
        .searchable(text: $model.query, prompt: "Search notes")
        .onSubmit(of: .search) { Task { await model.search() } }
        .navigationTitle("Link Note")
        .inlineNavigationTitle()
        .toolbar {
            ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: done) }
        }
        .frame(minWidth: 360, minHeight: 320)
    }
}
