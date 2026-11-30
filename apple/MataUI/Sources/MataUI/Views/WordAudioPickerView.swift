import SwiftUI

/// Lists the recordings each source has of a word: tap a row to hear it, "Use" to put it
/// in the field.
public struct WordAudioPickerView: View {
    @State private var model: WordAudioPickerModel
    private let onPick: (String) -> Void
    private let onCancel: () -> Void
    @Environment(\.mataTheme) private var theme

    public init(model: WordAudioPickerModel, onPick: @escaping (String) -> Void, onCancel: @escaping () -> Void) {
        self._model = State(initialValue: model)
        self.onPick = onPick
        self.onCancel = onCancel
    }

    public var body: some View {
        List {
            Section {
                VStack(alignment: .leading, spacing: Spacing.xs) {
                    Text(model.term).font(.title2)
                    if let reading = model.reading {
                        Text(reading).foregroundStyle(theme.palette.secondaryText)
                    }
                }
            }
            switch model.phase {
            case .searching:
                Section { HStack { ProgressView(); Text("Searching…").foregroundStyle(theme.palette.secondaryText) } }
            case .failed(let message):
                Section { Text(message).foregroundStyle(.red) }
            case .found(let results):
                ForEach(results) { result in
                    Section(result.source) { rows(of: result) }
                }
            }
            if let error = model.lastError ?? model.player.lastError {
                Section { Text(error).foregroundStyle(.red) }
            }
        }
        .navigationTitle("Find Audio")
        .inlineNavigationTitle()
        .toolbar {
            ToolbarItem(placement: .cancellationAction) {
                Button("Cancel") {
                    model.player.stop()
                    onCancel()
                }
            }
            ToolbarItem(placement: .primaryAction) {
                Button {
                    Task { await model.search() }
                } label: {
                    Label("Search Again", systemImage: "arrow.clockwise")
                }
                .disabled(model.phase == .searching)
            }
        }
        .disabled(model.storing != nil)
        .task { await model.search() }
        .onDisappear { model.player.stop() }
    }

    @ViewBuilder
    private func rows(of result: WordAudioSourceResult) -> some View {
        if let error = result.error {
            Label(error, systemImage: "exclamationmark.triangle")
                .foregroundStyle(theme.palette.secondaryText)
        } else if result.candidates.isEmpty {
            Text("No recording").foregroundStyle(theme.palette.secondaryText)
        }
        ForEach(Array(result.candidates.enumerated()), id: \.element.id) { index, candidate in
            HStack {
                Button {
                    model.play(candidate)
                } label: {
                    Label(
                        candidate.label ?? (result.candidates.count > 1 ? "Recording \(index + 1)" : "Recording"),
                        systemImage: model.player.playingFilename == candidate.filename ? "speaker.wave.2.fill" : "play.circle"
                    )
                }
                .buttonStyle(.borderless)
                .accessibilityIdentifier("wordAudio.play.\(candidate.id)")
                Spacer()
                if model.storing == candidate.id {
                    ProgressView()
                } else {
                    Button("Use") {
                        Task {
                            if let value = await model.choose(candidate) { onPick(value) }
                        }
                    }
                    .buttonStyle(.bordered)
                    .accessibilityIdentifier("wordAudio.use.\(candidate.id)")
                }
            }
        }
    }
}
