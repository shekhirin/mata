import Foundation
import Observation

/// The user's per-template rendering choices, loaded from the core, and the registry
/// study screens render with.
@MainActor
@Observable
public final class RenderingSettings {
    public private(set) var registry = CardRendererRegistry()
    /// Why the stored choices could not be read; study falls back to automatic meanwhile.
    public private(set) var loadError: String?
    private let client: any MataCoreClient

    public init(client: any MataCoreClient) {
        self.client = client
    }

    public func load() async {
        do {
            registry = CardRendererRegistry(renderings: try await client.templateRenderings())
            loadError = nil
        } catch {
            loadError = String(describing: error)
        }
    }

    /// Stores `rendering` for `key` (nil reverts to automatic) and applies it at once.
    public func set(_ rendering: TemplateRendering?, for key: TemplateKey) async throws {
        try await client.setTemplateRendering(rendering, for: key)
        registry.renderings[key] = rendering
    }

    public func rendering(for key: TemplateKey) -> TemplateRendering? {
        registry.renderings[key]
    }
}

extension WebReason {
    /// Why a card shows the notetype's HTML, for settings and previews.
    public var explanation: String {
        switch self {
        case .chosen:
            "Uses the note type's own HTML, as chosen."
        case .noPreset:
            "No built-in layout matches this note type, so it uses its own HTML. Choose Custom to build one."
        case .unsupportedMarkup(let field):
            "This card's \(field) field has markup the native layout can't show, so it uses the note type's HTML."
        case .missingFields(let names):
            "The custom layout uses fields that no longer exist (\(names.joined(separator: ", "))). Edit the layout to pick other fields."
        }
    }
}
