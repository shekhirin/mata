import SwiftUI

/// The appearance the user picks; stored by raw value. `system` follows the device's light
/// or dark mode, live.
public enum Appearance: String, Sendable, CaseIterable, Identifiable {
    case system
    case light
    case dark

    public var id: String { rawValue }

    /// `nil` leaves the scheme to the system.
    public var colorScheme: ColorScheme? {
        switch self {
        case .system: nil
        case .light: .light
        case .dark: .dark
        }
    }

    /// The theme to draw with when the effective scheme is `scheme`.
    public func theme(for scheme: ColorScheme) -> MataTheme {
        switch self {
        case .light: .light
        case .dark: .dark
        case .system: scheme == .dark ? .dark : .light
        }
    }
}

/// Calm, typography-first design tokens shared by macOS and iOS: the resolved light or
/// dark theme views draw with.
public enum MataTheme: Sendable, Hashable {
    case light
    case dark

    public var palette: Palette {
        switch self {
        case .light:
            Palette(
                background: Color(red: 0.98, green: 0.98, blue: 0.97),
                surface: .white,
                text: Color(red: 0.11, green: 0.11, blue: 0.12),
                secondaryText: Color(red: 0.42, green: 0.42, blue: 0.45),
                accent: Color(red: 0.20, green: 0.40, blue: 0.75),
                divider: Color.black.opacity(0.08),
                pitchHigh: Color(red: 0.85, green: 0.35, blue: 0.25),
                again: Color(red: 0.85, green: 0.15, blue: 0.18)
            )
        case .dark:
            Palette(
                background: Color(red: 0.08, green: 0.08, blue: 0.09),
                surface: Color(red: 0.13, green: 0.13, blue: 0.14),
                text: Color(red: 0.92, green: 0.92, blue: 0.93),
                secondaryText: Color(red: 0.60, green: 0.60, blue: 0.63),
                accent: Color(red: 0.45, green: 0.62, blue: 0.95),
                divider: Color.white.opacity(0.10),
                pitchHigh: Color(red: 0.95, green: 0.55, blue: 0.45),
                again: Color(red: 1.0, green: 0.42, blue: 0.42)
            )
        }
    }

    /// Anki templates key dark styling off `.nightMode`.
    public var isNightMode: Bool { self == .dark }
}

public struct Palette: Sendable, Hashable {
    public var background: Color
    public var surface: Color
    public var text: Color
    public var secondaryText: Color
    public var accent: Color
    public var divider: Color
    public var pitchHigh: Color
    /// Text of the Again button: the one rating that says "I forgot".
    public var again: Color
}

/// 4-pt spacing scale.
public enum Spacing {
    public static let xs: CGFloat = 4
    public static let s: CGFloat = 8
    public static let m: CGFloat = 16
    public static let l: CGFloat = 24
    public static let xl: CGFloat = 40
}

/// Type scale; Japanese headwords get the largest step because legibility of
/// kanji strokes is the point of the card.
public enum TypeScale {
    public static let display = Font.system(size: 56, weight: .bold)
    public static let headword = Font.system(size: 44, weight: .medium)
    public static let title = Font.system(.title2, design: .default, weight: .semibold)
    public static let body = Font.system(.title3)
    public static let sentence = Font.system(size: 22)
    public static let caption = Font.system(.callout)
    public static let furigana = Font.system(size: 12)

    /// Furigana sized to the text it reads: a fixed 12pt is a speck over a 56pt word.
    /// Roughly 40% of the base at display sizes and 60% at sentence size, where readings
    /// must stay legible without crowding the line above.
    public static func furigana(over base: CGFloat) -> Font {
        .system(size: max(12, (base * (base >= 40 ? 0.38 : 0.6)).rounded()))
    }
}

private struct ThemeKey: EnvironmentKey {
    static let defaultValue: MataTheme = .light
}

extension EnvironmentValues {
    public var mataTheme: MataTheme {
        get { self[ThemeKey.self] }
        set { self[ThemeKey.self] = newValue }
    }
}

/// Resolves `appearance` against the scheme the system actually applies, so `system`
/// switches palettes (and Anki's `.nightMode`) when the device changes mode.
private struct AppearanceModifier: ViewModifier {
    var appearance: Appearance
    @Environment(\.colorScheme) private var scheme

    func body(content: Content) -> some View {
        let theme = appearance.theme(for: scheme)
        content
            .environment(\.mataTheme, theme)
            .tint(theme.palette.accent)
            .preferredColorScheme(appearance.colorScheme)
    }
}

extension View {
    public func mataAppearance(_ appearance: Appearance) -> some View {
        modifier(AppearanceModifier(appearance: appearance))
    }

    /// Mata keeps every iOS title small in the navigation bar, never a large title over the
    /// content, so pages and sheets start at the same height.
    public func inlineNavigationTitle() -> some View {
        #if os(iOS)
        navigationBarTitleDisplayMode(.inline)
        #else
        self
        #endif
    }
}

private struct AnswerButtonsKey: EnvironmentKey {
    static let defaultValue: AnswerButtons = .two
}

extension EnvironmentValues {
    /// Answer buttons study shows; apps set it from their settings.
    public var answerButtons: AnswerButtons {
        get { self[AnswerButtonsKey.self] }
        set { self[AnswerButtonsKey.self] = newValue }
    }

    /// Whether study shows Show Answer and the answer buttons; without them the user
    /// answers with taps, swipes or keys.
    public var showsStudyButtons: Bool {
        get { self[ShowsStudyButtonsKey.self] }
        set { self[ShowsStudyButtonsKey.self] = newValue }
    }
}

private struct ShowsStudyButtonsKey: EnvironmentKey {
    static let defaultValue = true
}
