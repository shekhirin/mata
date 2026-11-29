import SwiftUI

/// The few things a user may change about native vocab cards. Everything else about the
/// view is fixed on purpose.
public struct VocabDisplayOptions: Sendable, Hashable, Codable {
    /// Pitch accent graphs on the answer.
    public var pitch = true
    /// Examples, usage notes, references and other forms under each sense. Off shows the
    /// glosses alone.
    public var fullDefinitions = false
    /// The frequency rank badge.
    public var frequency = true
    /// Pictures from the note (screenshots, illustrations).
    public var pictures = true
    /// Where the card was mined from.
    public var source = true
    /// Play the word's audio when the answer is shown.
    public var autoplayAudio = false
    /// Follow Lapis' card-style flags (sentence, click, audio cards); off tests the word.
    public var cardStyles = true
    /// The deck's name above the card while studying (the iOS navigation title).
    public var deckName = true

    public init() {}

    private enum CodingKeys: String, CodingKey {
        case pitch, fullDefinitions, frequency, pictures, source, autoplayAudio, cardStyles, deckName
    }

    // Written out: being RawRepresentable as a String would otherwise make Codable encode
    // `rawValue`, which encodes `self` again.
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(pitch, forKey: .pitch)
        try c.encode(fullDefinitions, forKey: .fullDefinitions)
        try c.encode(frequency, forKey: .frequency)
        try c.encode(pictures, forKey: .pictures)
        try c.encode(source, forKey: .source)
        try c.encode(autoplayAudio, forKey: .autoplayAudio)
        try c.encode(cardStyles, forKey: .cardStyles)
        try c.encode(deckName, forKey: .deckName)
    }

    // Decoding fills keys added in later versions with their defaults.
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let d = VocabDisplayOptions()
        pitch = try c.decodeIfPresent(Bool.self, forKey: .pitch) ?? d.pitch
        fullDefinitions = try c.decodeIfPresent(Bool.self, forKey: .fullDefinitions) ?? d.fullDefinitions
        frequency = try c.decodeIfPresent(Bool.self, forKey: .frequency) ?? d.frequency
        pictures = try c.decodeIfPresent(Bool.self, forKey: .pictures) ?? d.pictures
        source = try c.decodeIfPresent(Bool.self, forKey: .source) ?? d.source
        autoplayAudio = try c.decodeIfPresent(Bool.self, forKey: .autoplayAudio) ?? d.autoplayAudio
        cardStyles = try c.decodeIfPresent(Bool.self, forKey: .cardStyles) ?? d.cardStyles
        deckName = try c.decodeIfPresent(Bool.self, forKey: .deckName) ?? d.deckName
    }
}

/// Lets `@AppStorage` keep the options as one JSON string.
extension VocabDisplayOptions: RawRepresentable {
    public init?(rawValue: String) {
        guard let value = try? JSONDecoder().decode(VocabDisplayOptions.self, from: Data(rawValue.utf8)) else {
            return nil
        }
        self = value
    }

    public var rawValue: String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .sortedKeys
        return (try? encoder.encode(self)).map { String(decoding: $0, as: UTF8.self) } ?? "{}"
    }
}

private struct VocabDisplayKey: EnvironmentKey {
    static let defaultValue = VocabDisplayOptions()
}

extension EnvironmentValues {
    public var vocabDisplay: VocabDisplayOptions {
        get { self[VocabDisplayKey.self] }
        set { self[VocabDisplayKey.self] = newValue }
    }
}

/// The toggles as a Settings section, shared by iOS and macOS.
public struct VocabDisplaySettings: View {
    @Binding var options: VocabDisplayOptions

    public init(options: Binding<VocabDisplayOptions>) {
        self._options = options
    }

    public var body: some View {
        Toggle("Pitch accent", isOn: $options.pitch)
        Toggle("Full definitions", isOn: $options.fullDefinitions)
        Toggle("Frequency", isOn: $options.frequency)
        Toggle("Pictures", isOn: $options.pictures)
        Toggle("Source", isOn: $options.source)
        Toggle("Play word audio on answer", isOn: $options.autoplayAudio)
        Toggle("Lapis card styles", isOn: $options.cardStyles)
        #if os(iOS)
        // The Mac study screen shows no deck name to hide.
        Toggle("Deck name while studying", isOn: $options.deckName)
        #endif
    }
}
