import Foundation
import Observation

/// Which notetypes the user shows with their own HTML, loaded from the core, and the
/// registry study screens render with.
@MainActor
@Observable
public final class RenderingSettings {
    public private(set) var registry = CardRendererRegistry()
    /// Why the stored choices could not be read; study uses native views meanwhile.
    public private(set) var loadError: String?
    private let client: any MataCoreClient
    private let shared: SharedSettings?

    public init(client: any MataCoreClient, shared: SharedSettings? = nil) {
        self.client = client
        self.shared = shared
    }

    /// Reads the choices, first applying other devices' to the notetypes this collection
    /// has. Call again after a sync or import brings notetypes another device chose for.
    public func load() async {
        do {
            var html = try await client.htmlNotetypes()
            if let shared {
                html = try await reconcile(html, with: shared)
            }
            registry = CardRendererRegistry(htmlNotetypes: html)
            loadError = nil
        } catch {
            loadError = String(describing: error)
        }
    }

    /// Shared choices win; a local choice with no shared counterpart (made before sharing
    /// existed) is published. Choices for notetypes not here yet wait in the store.
    private func reconcile(_ local: Set<NotetypeID>, with shared: SharedSettings) async throws -> Set<NotetypeID> {
        let choices = shared.notetypeHTML
        var html = local
        for id in try await client.notetypes().map(\.id).sorted() {
            if let chosen = choices[id] {
                guard chosen != local.contains(id) else { continue }
                try await client.setNotetypeHTML(id, chosen)
                if chosen { html.insert(id) } else { html.remove(id) }
            } else if local.contains(id) {
                shared.setNotetypeHTML(true, for: id)
            }
        }
        return html
    }

    /// Shows `notetypeID` with its own HTML (`true`) or natively, and applies it at once.
    public func setHTML(_ html: Bool, for notetypeID: NotetypeID) async throws {
        try await client.setNotetypeHTML(notetypeID, html)
        shared?.setNotetypeHTML(html, for: notetypeID)
        if html {
            registry.htmlNotetypes.insert(notetypeID)
        } else {
            registry.htmlNotetypes.remove(notetypeID)
        }
    }
}

extension WebReason {
    /// Why a card shows the notetype's HTML.
    public var explanation: String {
        switch self {
        case .chosen:
            "Uses the note type's own HTML, as chosen."
        case .noPreset:
            "Mata has no native view for this note type, so it uses its own HTML."
        case .unsupportedMarkup(let field):
            "This card's \(field) field has markup the native view can't show, so it uses the note type's HTML."
        case .unreadable:
            "Mata couldn't find the word in this note, so it uses the note type's HTML."
        }
    }
}
