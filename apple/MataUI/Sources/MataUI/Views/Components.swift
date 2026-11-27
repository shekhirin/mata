import AVFoundation
import SwiftUI

#if os(macOS)
import AppKit
typealias PlatformImage = NSImage
#else
import UIKit
typealias PlatformImage = UIImage
#endif

// MARK: - Emphasis

/// Splits `<b>…</b>` runs out of field HTML so native views can highlight the
/// mined word inside a sentence (Yomitan and Hoshi Reader bold the target).
public enum EmphasisText {
    public struct Run: Sendable, Hashable {
        public var text: String
        public var emphasized: Bool
    }

    public static func runs(_ html: String) -> [Run] {
        var runs: [Run] = []
        var rest = html[...]
        var emphasized = false
        while !rest.isEmpty {
            let marker = emphasized ? "</b>" : "<b>"
            guard let range = rest.range(of: marker, options: .caseInsensitive) else {
                append(String(rest), emphasized)
                break
            }
            append(String(rest[..<range.lowerBound]), emphasized)
            rest = rest[range.upperBound...]
            emphasized.toggle()
        }
        return runs

        func append(_ html: String, _ emphasized: Bool) {
            let text = AnkiFieldText.plainText(html.replacingOccurrences(of: "\n", with: " "))
            if !text.isEmpty {
                runs.append(Run(text: text, emphasized: emphasized))
            }
        }
    }
}

// MARK: - Furigana

/// Ruby-style furigana: readings sit above their bases and text wraps per
/// character, as Japanese line breaking allows.
public struct FuriganaText: View {
    var cells: [Cell]
    var font: Font
    @Environment(\.mataTheme) private var theme

    /// `source` is a sentence field: Anki bracket furigana (`読[どく]書[しょ]`), HTML
    /// `<ruby>`, and `<b>`/`.term` marking the mined word.
    public init(_ source: String, font: Font = TypeScale.sentence, hideEmphasis: Bool = false) {
        self.init(inlines: RichHTML.inlines(source), font: font, hideEmphasis: hideEmphasis)
    }

    public init(inlines: [RichInline], font: Font = TypeScale.sentence, hideEmphasis: Bool = false) {
        self.cells = Self.cells(inlines, hideEmphasis: hideEmphasis)
        self.font = font
    }

    public var body: some View {
        FlowLayout(spacing: 0, lineSpacing: Spacing.xs) {
            ForEach(Array(cells.enumerated()), id: \.offset) { _, cell in
                VStack(spacing: 0) {
                    Text(cell.reading ?? " ")
                        .font(TypeScale.furigana)
                        .foregroundStyle(theme.palette.secondaryText)
                        .opacity(cell.reading == nil || cell.hidden ? 0 : 1)
                    Text(cell.base)
                        .font(font)
                        .fontWeight(cell.emphasized ? .bold : nil)
                        .foregroundStyle(cell.emphasized ? theme.palette.accent : theme.palette.text)
                        .opacity(cell.hidden ? 0 : 1)
                        .overlay(alignment: .bottom) {
                            if cell.hidden {
                                Rectangle().fill(theme.palette.accent).frame(height: 2)
                            }
                        }
                }
            }
        }
    }

    struct Cell {
        var base: String
        var reading: String?
        var emphasized: Bool
        var hidden: Bool
    }

    static func cells(_ inlines: [RichInline], hideEmphasis: Bool) -> [Cell] {
        inlines.flatMap { inline -> [Cell] in
            func chars(_ text: String, _ style: RichStyle) -> [Cell] {
                let emphasized = style.contains(.emphasis) || style.contains(.bold)
                return text.map {
                    Cell(base: String($0), reading: nil, emphasized: emphasized, hidden: hideEmphasis && emphasized)
                }
            }
            switch inline {
            case .text(let text, let style):
                return chars(text, style)
            case .ruby(let base, let reading, let style):
                let emphasized = style.contains(.emphasis) || style.contains(.bold)
                return [Cell(base: base, reading: reading, emphasized: emphasized, hidden: hideEmphasis && emphasized)]
            case .link(let label, _), .chip(let label):
                return chars(label, [])
            case .lineBreak:
                return []
            }
        }
    }
}

/// Left-to-right wrapping layout, bottom-aligned per line so ruby cells share a baseline.
/// Marks a zero-size view that ends the current `FlowLayout` line (`<br>`).
struct FlowLineBreak: LayoutValueKey {
    static let defaultValue = false
}

struct FlowLayout: Layout {
    var spacing: CGFloat
    var lineSpacing: CGFloat
    /// Lines start at the leading edge instead of being centred (prose such as definitions).
    var leading: Bool = false

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let lines = arrange(width: proposal.width ?? .infinity, subviews: subviews)
        let width = lines.map(\.width).max() ?? 0
        let height = lines.map(\.height).reduce(0, +) + lineSpacing * CGFloat(max(0, lines.count - 1))
        return CGSize(width: width, height: height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var y = bounds.minY
        for line in arrange(width: bounds.width, subviews: subviews) {
            var x = leading ? bounds.minX : bounds.minX + (bounds.width - line.width) / 2
            for index in line.indices {
                let size = subviews[index].sizeThatFits(.unspecified)
                subviews[index].place(at: CGPoint(x: x, y: y + line.height - size.height), proposal: .unspecified)
                x += size.width + spacing
            }
            y += line.height + lineSpacing
        }
    }

    private struct Line {
        var indices: [Int] = []
        var width: CGFloat = 0
        var height: CGFloat = 0
    }

    private func arrange(width: CGFloat, subviews: Subviews) -> [Line] {
        var lines: [Line] = []
        var current = Line()
        for index in subviews.indices {
            if subviews[index][FlowLineBreak.self] {
                lines.append(current)
                current = Line()
                continue
            }
            let size = subviews[index].sizeThatFits(.unspecified)
            let needed = current.indices.isEmpty ? size.width : current.width + spacing + size.width
            if needed > width, !current.indices.isEmpty {
                lines.append(current)
                current = Line()
            }
            current.width = current.indices.isEmpty ? size.width : current.width + spacing + size.width
            current.height = max(current.height, size.height)
            current.indices.append(index)
        }
        if !current.indices.isEmpty {
            lines.append(current)
        }
        return lines
    }
}

// MARK: - Pitch accent

/// Classic dot-and-line pitch graph above the reading.
public struct PitchAccentView: View {
    var accent: PitchAccent
    @Environment(\.mataTheme) private var theme

    public init(accent: PitchAccent) {
        self.accent = accent
    }

    private let step: CGFloat = 22
    private let rise: CGFloat = 12

    public var body: some View {
        VStack(alignment: .leading, spacing: Spacing.xs) {
            Canvas { context, _ in
                let points = accent.pattern.enumerated().map { index, high in
                    CGPoint(x: step * (CGFloat(index) + 0.5), y: high ? 4 : 4 + rise)
                }
                var path = Path()
                path.addLines(points)
                context.stroke(path, with: .color(theme.palette.pitchHigh), lineWidth: 1.5)
                for (index, point) in points.enumerated() {
                    let dot = Path(ellipseIn: CGRect(x: point.x - 3, y: point.y - 3, width: 6, height: 6))
                    // The trailing particle is drawn hollow, as in NHK-style charts.
                    if index == points.count - 1 {
                        context.stroke(dot, with: .color(theme.palette.pitchHigh), lineWidth: 1.5)
                    } else {
                        context.fill(dot, with: .color(theme.palette.pitchHigh))
                    }
                }
            }
            .frame(width: step * CGFloat(accent.pattern.count), height: rise + 8)
            HStack(spacing: 0) {
                ForEach(Array(accent.morae.enumerated()), id: \.offset) { _, mora in
                    Text(mora).font(TypeScale.caption).frame(width: step)
                }
            }
            .foregroundStyle(theme.palette.secondaryText)
        }
        .accessibilityLabel("Pitch accent \(accent.downstep)")
    }
}

// MARK: - Audio

/// Plays collection audio. One player at a time, like Anki.
@MainActor
@Observable
public final class AudioPlaybackController {
    private let client: any MataCoreClient
    private var player: AVAudioPlayer?
    public private(set) var playingFilename: String?
    public var lastError: String?

    public init(client: any MataCoreClient) {
        self.client = client
    }

    public func play(_ filename: String) async {
        lastError = nil
        do {
            guard let data = try await client.mediaData(named: filename) else {
                // Usually media sync has not fetched it yet.
                lastError = "Audio \(filename) is not downloaded yet"
                return
            }
            Self.activatePlaybackSession()
            player?.stop()
            let player = try AVAudioPlayer(data: data)
            self.player = player
            playingFilename = filename
            if !player.play() {
                lastError = "Could not play \(filename)"
            }
        } catch {
            lastError = "Could not play \(filename): \(error.localizedDescription)"
        }
    }

    /// iOS's default session (`.soloAmbient`) is muted by the silent switch; card audio
    /// is content the user asked for, so play it like AnkiMobile does, ducking others.
    private static func activatePlaybackSession() {
        #if os(iOS)
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playback, mode: .spokenAudio, options: [.duckOthers])
        try? session.setActive(true)
        #endif
    }

    public func stop() {
        player?.stop()
        playingFilename = nil
    }
}

public struct AudioButton: View {
    var filenames: [String]
    @Environment(AudioPlaybackController.self) private var audio

    public init(field: String) {
        self.filenames = AnkiFieldText.soundFilenames(in: field)
    }

    public var body: some View {
        if !filenames.isEmpty {
            Button {
                Task {
                    for name in filenames {
                        await audio.play(name)
                    }
                }
            } label: {
                Image(systemName: "speaker.wave.2")
                    .imageScale(.large)
                    .padding(Spacing.s)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Play audio")
        }
    }
}

// MARK: - Media image

public struct MediaImage: View {
    var filename: String
    var client: any MataCoreClient
    @State private var image: PlatformImage?

    public init(filename: String, client: any MataCoreClient) {
        self.filename = filename
        self.client = client
    }

    public var body: some View {
        Group {
            if let image {
                #if os(macOS)
                Image(nsImage: image).resizable().scaledToFit()
                #else
                Image(uiImage: image).resizable().scaledToFit()
                #endif
            } else {
                Color.clear.frame(height: 0)
            }
        }
        .task(id: filename) {
            guard let data = try? await client.mediaData(named: filename) else { return }
            image = PlatformImage(data: data)
        }
    }
}

// MARK: - Collapsible section

public struct CollapsibleSection<Content: View>: View {
    var title: String
    @State private var expanded: Bool
    @ViewBuilder var content: Content
    @Environment(\.mataTheme) private var theme

    public init(_ title: String, expanded: Bool = true, @ViewBuilder content: () -> Content) {
        self.title = title
        self._expanded = State(initialValue: expanded)
        self.content = content()
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: Spacing.s) {
            Button {
                withAnimation(.easeInOut(duration: 0.15)) { expanded.toggle() }
            } label: {
                HStack {
                    Text(title).font(TypeScale.caption.weight(.semibold))
                    Spacer()
                    Image(systemName: expanded ? "chevron.up" : "chevron.down").imageScale(.small)
                }
                .foregroundStyle(theme.palette.secondaryText)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            if expanded {
                content
            }
        }
    }
}
