import SwiftUI

/// Settings › Note Types: each note type Mata recognises shows natively unless the user
/// switches it to its own HTML. Nothing else about the native view is configurable here.
public struct NotetypeSettingsView: View {
    var client: any MataCoreClient
    var settings: RenderingSettings
    @State private var notetypes: [Notetype] = []
    @State private var error: String?

    public init(client: any MataCoreClient, settings: RenderingSettings) {
        self.client = client
        self.settings = settings
    }

    private var recognised: [Notetype] { notetypes.filter { preset(for: $0) != nil } }
    private var others: [Notetype] { notetypes.filter { preset(for: $0) == nil } }

    public var body: some View {
        Form {
            if let error = error ?? settings.loadError {
                Label(error, systemImage: "exclamationmark.triangle").foregroundStyle(.orange)
            }
            if !recognised.isEmpty {
                Section {
                    ForEach(recognised) { notetype in
                        Toggle(isOn: nativeBinding(notetype)) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(notetype.name)
                                Text("\(preset(for: notetype) ?? "") view")
                                    .font(.footnote)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        .accessibilityIdentifier("notetypes.native.\(notetype.name)")
                    }
                } header: {
                    Text("Native view")
                } footer: {
                    Text("Turn off to show a note type with its own HTML, as Anki does.")
                }
            }
            if !others.isEmpty {
                Section {
                    ForEach(others) { Text($0.name) }
                } header: {
                    Text("HTML only")
                } footer: {
                    Text("Mata has no native view for these note types yet.")
                }
            }
        }
        .formStyle(.grouped)
        .navigationTitle("Note Types")
        .task {
            await settings.load()
            do {
                notetypes = try await client.notetypes()
            } catch {
                self.error = String(describing: error)
            }
        }
    }

    /// The built-in view's name when any card type of `notetype` has one.
    private func preset(for notetype: Notetype) -> String? {
        notetype.templates.indices.lazy.compactMap { LayoutPresets.preset(for: notetype, templateIndex: $0)?.name }.first
    }

    private func nativeBinding(_ notetype: Notetype) -> Binding<Bool> {
        Binding(
            get: { !settings.registry.htmlNotetypes.contains(notetype.id) },
            set: { native in
                Task {
                    do {
                        try await settings.setHTML(!native, for: notetype.id)
                        error = nil
                    } catch {
                        self.error = String(describing: error)
                    }
                }
            }
        )
    }
}
