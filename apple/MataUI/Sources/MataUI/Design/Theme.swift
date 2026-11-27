import SwiftUI

/// Calm, typography-first design tokens shared by macOS and iOS.
public enum MataTheme: String, Sendable, CaseIterable, Identifiable {
    case light
    case dark
    case sepia

    public var id: String { rawValue }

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
                pitchHigh: Color(red: 0.85, green: 0.35, blue: 0.25)
            )
        case .dark:
            Palette(
                background: Color(red: 0.08, green: 0.08, blue: 0.09),
                surface: Color(red: 0.13, green: 0.13, blue: 0.14),
                text: Color(red: 0.92, green: 0.92, blue: 0.93),
                secondaryText: Color(red: 0.60, green: 0.60, blue: 0.63),
                accent: Color(red: 0.45, green: 0.62, blue: 0.95),
                divider: Color.white.opacity(0.10),
                pitchHigh: Color(red: 0.95, green: 0.55, blue: 0.45)
            )
        case .sepia:
            Palette(
                background: Color(red: 0.96, green: 0.93, blue: 0.86),
                surface: Color(red: 0.98, green: 0.96, blue: 0.91),
                text: Color(red: 0.26, green: 0.21, blue: 0.15),
                secondaryText: Color(red: 0.50, green: 0.43, blue: 0.34),
                accent: Color(red: 0.55, green: 0.35, blue: 0.18),
                divider: Color(red: 0.26, green: 0.21, blue: 0.15).opacity(0.12),
                pitchHigh: Color(red: 0.70, green: 0.30, blue: 0.20)
            )
        }
    }

    /// Anki templates key dark styling off `.nightMode`; sepia is a light theme.
    public var isNightMode: Bool { self == .dark }

    public var colorScheme: ColorScheme { self == .dark ? .dark : .light }
}

public struct Palette: Sendable, Hashable {
    public var background: Color
    public var surface: Color
    public var text: Color
    public var secondaryText: Color
    public var accent: Color
    public var divider: Color
    public var pitchHigh: Color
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
    public static let headword = Font.system(size: 44, weight: .medium)
    public static let title = Font.system(.title2, design: .default, weight: .semibold)
    public static let body = Font.system(.title3)
    public static let sentence = Font.system(size: 22)
    public static let caption = Font.system(.callout)
    public static let furigana = Font.system(size: 12)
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

extension View {
    public func mataTheme(_ theme: MataTheme) -> some View {
        environment(\.mataTheme, theme)
            .preferredColorScheme(theme.colorScheme)
            .tint(theme.palette.accent)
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
}
