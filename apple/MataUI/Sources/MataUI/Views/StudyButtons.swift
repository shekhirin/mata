import SwiftUI

/// The study screen's answer bar: tall, full-width buttons. Good and Show Answer, the
/// answers given most, are filled; Again alone is red, because it is the one answer that
/// sends the card back; Hard and Easy stay neutral.
public struct StudyButtonStyle: ButtonStyle {
    public enum Kind: Sendable {
        case reveal
        case rating(Rating)
    }

    var kind: Kind

    public init(_ kind: Kind) {
        self.kind = kind
    }

    public func makeBody(configuration: Configuration) -> some View {
        StudyButtonBody(kind: kind, label: configuration.label, pressed: configuration.isPressed)
    }
}

private struct StudyButtonBody<Label: View>: View {
    var kind: StudyButtonStyle.Kind
    var label: Label
    var pressed: Bool
    @Environment(\.mataTheme) private var theme
    @Environment(\.isEnabled) private var enabled

    private var colors: (fill: Color, text: Color) {
        let palette = theme.palette
        let quiet = palette.secondaryText.opacity(0.14)
        switch kind {
        // The accent is pale in dark mode, where white text on it would wash out.
        case .reveal, .rating(.good): return (palette.accent, theme == .dark ? palette.background : .white)
        case .rating(.again): return (quiet, palette.again)
        case .rating: return (quiet, palette.text)
        }
    }

    var body: some View {
        label
            .font(.body.weight(.semibold))
            .foregroundStyle(colors.text)
            .frame(maxWidth: .infinity, minHeight: 52)
            .padding(.vertical, Spacing.xs)
            .background(colors.fill, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
            .contentShape(RoundedRectangle(cornerRadius: 18, style: .continuous))
            .opacity(pressed ? 0.7 : enabled ? 1 : 0.5)
    }
}

/// A rating button's two lines: the answer, and the interval it schedules.
public struct RatingLabel: View {
    var title: String
    var interval: String?

    public init(_ title: String, interval: String?) {
        self.title = title
        self.interval = interval
    }

    public var body: some View {
        VStack(spacing: 1) {
            Text(title)
            if let interval {
                Text(interval).font(.caption.monospacedDigit()).opacity(0.65)
            }
        }
    }
}
