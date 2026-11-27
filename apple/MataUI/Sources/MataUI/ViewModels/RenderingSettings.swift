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

    public init(client: any MataCoreClient) {
        self.client = client
    }

    public func load() async {
        do {
            registry = CardRendererRegistry(htmlNotetypes: try await client.htmlNotetypes())
            loadError = nil
        } catch {
            loadError = String(describing: error)
        }
    }

    /// Shows `notetypeID` with its own HTML (`true`) or natively, and applies it at once.
    public func setHTML(_ html: Bool, for notetypeID: NotetypeID) async throws {
        try await client.setNotetypeHTML(notetypeID, html)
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
