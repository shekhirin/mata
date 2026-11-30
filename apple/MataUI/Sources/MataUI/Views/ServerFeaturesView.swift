import SwiftUI

/// What the signed-in sync server supports: green for what works, red for what this server
/// lacks. Anki's protocol (collection, media) works everywhere; the rest needs a Mata sync
/// server, and AnkiWeb or upstream's server show it red.
public struct ServerFeaturesList: View {
    public var features: ServerFeatures?

    public init(features: ServerFeatures?) {
        self.features = features
    }

    public var body: some View {
        ServerFeatureRow(
            title: "Collection sync",
            detail: "Notes, cards, decks and review history.",
            support: .supported
        )
        ServerFeatureRow(title: "Media sync", detail: "Images and audio.", support: .supported)
        ServerFeatureRow(
            title: "Daily progress",
            detail: Self.studyDaysDetail(features),
            support: features?.studyDays ?? .unknown
        )
    }

    static func studyDaysDetail(_ features: ServerFeatures?) -> String {
        switch features?.studyDays {
        case .supported?:
            if let error = features?.studyDaysError {
                "Cards left each day, shared between devices. Last sync could not share them: \(error)"
            } else {
                "Cards left each day, shared between devices."
            }
        case .unsupported?:
            "Needs a Mata sync server; cards left each day are not recorded."
        case .unknown?, nil:
            "Cards left each day, shared between devices. Checked on the next sync."
        }
    }
}

struct ServerFeatureRow: View {
    var title: String
    var detail: String
    var support: FeatureSupport

    var body: some View {
        Label {
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                Text(detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        } icon: {
            switch support {
            case .supported:
                Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
            case .unsupported:
                Image(systemName: "xmark.circle.fill").foregroundStyle(.red)
            case .unknown:
                Image(systemName: "questionmark.circle").foregroundStyle(.secondary)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityValue(Self.accessibilityValue(support))
    }

    static func accessibilityValue(_ support: FeatureSupport) -> String {
        switch support {
        case .supported: "Supported"
        case .unsupported: "Not supported"
        case .unknown: "Not checked yet"
        }
    }
}

#Preview {
    Form {
        Section("Mata server") { ServerFeaturesList(features: ServerFeatures(studyDays: .supported)) }
        Section("AnkiWeb") { ServerFeaturesList(features: ServerFeatures(studyDays: .unsupported)) }
        Section("Not synced yet") { ServerFeaturesList(features: nil) }
    }
}
