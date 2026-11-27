import SwiftUI

extension CardFlag {
    /// Anki's flag colours; `nil` for no flag.
    public var color: Color? {
        switch self {
        case .none: nil
        case .red: .red
        case .orange: .orange
        case .green: .green
        case .blue: .blue
        case .pink: .pink
        case .turquoise: .teal
        case .purple: .purple
        }
    }
}

/// What the browser can do to the selected cards.
public enum CardStateAction: Sendable, Hashable {
    case suspend
    case bury
    /// Unsuspend and unbury.
    case restore
    case flag(CardFlag)
}

extension MataCoreClient {
    /// Returns how many cards changed.
    public func apply(_ action: CardStateAction, to cardIDs: [CardID]) async throws -> Int {
        switch action {
        case .suspend: try await suspendCards(cardIDs)
        case .bury: try await buryCards(cardIDs)
        case .restore: try await restoreCards(cardIDs)
        case .flag(let flag): try await setFlag(flag, on: cardIDs)
        }
    }
}

/// Menu items for a browser selection, as Anki's Cards menu: Suspend and Bury flip to
/// Unsuspend and Unbury when every selected card already is.
public struct CardStateMenuItems: View {
    var rows: [BrowserRow]
    var perform: (CardStateAction) -> Void

    public init(rows: [BrowserRow], perform: @escaping (CardStateAction) -> Void) {
        self.rows = rows
        self.perform = perform
    }

    private func all(_ visibility: CardVisibility) -> Bool {
        !rows.isEmpty && rows.allSatisfy { $0.visibility == visibility }
    }

    public var body: some View {
        if all(.suspended) {
            Button("Unsuspend", systemImage: "play.circle") { perform(.restore) }
        } else {
            Button("Suspend", systemImage: "pause.circle") { perform(.suspend) }
        }
        if all(.buried) {
            Button("Unbury", systemImage: "arrow.up.bin") { perform(.restore) }
        } else {
            Button("Bury", systemImage: "arrow.down.to.line") { perform(.bury) }
                .disabled(all(.suspended))
        }
        Menu("Flag") {
            ForEach(CardFlag.allCases) { flag in
                Button {
                    perform(.flag(flag))
                } label: {
                    if !rows.isEmpty && rows.allSatisfy({ $0.flag == flag }) {
                        Label(flag.label, systemImage: "checkmark")
                    } else {
                        Text(flag.label)
                    }
                }
            }
        }
    }
}

/// A card's flag and hidden state, as a browser row shows them.
public struct CardStateBadge: View {
    var flag: CardFlag
    var visibility: CardVisibility
    @Environment(\.mataTheme) private var theme

    public init(flag: CardFlag, visibility: CardVisibility) {
        self.flag = flag
        self.visibility = visibility
    }

    public var body: some View {
        HStack(spacing: Spacing.xs) {
            if let color = flag.color {
                Image(systemName: "flag.fill")
                    .foregroundStyle(color)
                    .accessibilityLabel("\(flag.label) flag")
            }
            switch visibility {
            case .active:
                EmptyView()
            case .suspended:
                Text("Suspended").foregroundStyle(theme.palette.secondaryText)
            case .buried:
                Text("Buried").foregroundStyle(theme.palette.secondaryText)
            }
        }
        .font(TypeScale.caption)
    }
}
