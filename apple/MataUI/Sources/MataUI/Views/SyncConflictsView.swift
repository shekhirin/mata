import SwiftUI

/// What syncs merged with a collision: what was kept, what was lost, and a way to take the
/// lost side back as a new edit.
public struct SyncConflictsView: View {
    let model: SyncConflictsModel
    let client: any MataLayerClient
    private let onChange: () -> Void
    @Environment(\.mataTheme) private var theme

    public init(model: SyncConflictsModel, client: any MataLayerClient, onChange: @escaping () -> Void = {}) {
        self.model = model
        self.client = client
        self.onChange = onChange
    }

    public var body: some View {
        List {
            if let error = model.lastError {
                Text(error).foregroundStyle(.red)
            }
            ForEach(model.conflicts) { conflict in
                Section {
                    ConflictSideRow(
                        label: conflict.keptLocal ? "Kept (this device)" : "Kept (server)",
                        value: conflict.current, systemImage: "checkmark.circle"
                    )
                    ConflictSideRow(
                        label: conflict.keptLocal ? "Lost (server)" : "Lost (this device)",
                        value: conflict.lost, systemImage: "xmark.circle"
                    )
                    HStack {
                        if conflict.restorable {
                            Button("Use This Instead") {
                                Task {
                                    await model.takeLost(conflict, client: client)
                                    onChange()
                                }
                            }
                            .accessibilityIdentifier("conflict.take.\(conflict.id)")
                        }
                        Spacer()
                        Button("Dismiss", role: .cancel) {
                            Task { await model.dismiss(conflict, client: client) }
                        }
                        .accessibilityIdentifier("conflict.dismiss.\(conflict.id)")
                    }
                    .buttonStyle(.borderless)
                } header: {
                    Text("\(model.preview(conflict)) · \(model.title(conflict))")
                } footer: {
                    if !conflict.restorable {
                        Text("Both devices' reviews are kept; the schedule follows from all of them.")
                    }
                }
            }
        }
        .overlay {
            if model.conflicts.isEmpty && model.lastError == nil {
                ContentUnavailableView(
                    "No sync conflicts", systemImage: "checkmark.circle",
                    description: Text("When two devices change the same thing before syncing, the newer change wins and the other shows here.")
                )
            }
        }
        .navigationTitle("Sync Conflicts")
        .task { await model.refresh(client) }
    }
}

struct ConflictSideRow: View {
    let label: String
    let value: ConflictValue
    let systemImage: String
    @Environment(\.mataTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.xs) {
            Label(label, systemImage: systemImage)
                .font(TypeScale.caption)
                .foregroundStyle(theme.palette.secondaryText)
            Text(Self.describe(value)).textSelection(.enabled)
        }
    }

    static func describe(_ value: ConflictValue) -> String {
        switch value {
        case .field(let text):
            let plain = AnkiFieldText.plainText(text)
            return plain.isEmpty ? "Empty" : plain
        case .note(let fields, let tags):
            let text = fields.map(AnkiFieldText.plainText).filter { !$0.isEmpty }.joined(separator: " · ")
            return tags.isEmpty ? text : "\(text)\nTags: \(tags.joined(separator: " "))"
        case .schedule(_, let interval, let reps, let lapses):
            return "Interval \(interval)d · \(reps) reviews · \(lapses) lapses"
        case .deck(let id, let name):
            return name ?? "Deleted deck \(id)"
        case .visibility(.active): return "Not suspended or buried"
        case .visibility(.suspended): return "Suspended"
        case .visibility(.buried): return "Buried"
        case .flag(let flag): return flag == .none ? "No flag" : flag.label
        case .gone: return "Deleted"
        }
    }
}
