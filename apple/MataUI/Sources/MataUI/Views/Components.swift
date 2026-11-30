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
    /// Separated by the source's line breaks; each paragraph wraps on its own.
    var paragraphs: [[Cell]]
    var font: Font
    var rubyFont = TypeScale.furigana
    var hideReadings = false
    @Environment(\.mataTheme) private var theme
    @Environment(\.furiganaLeading) private var leading

    /// `source` is a sentence field: Anki bracket furigana (`読[どく]書[しょ]`), HTML
    /// `<ruby>`, and `<b>`/`.term` marking the mined word.
    public init(_ source: String, font: Font = TypeScale.sentence, hideEmphasis: Bool = false) {
        self.init(inlines: RichHTML.inlines(source), font: font, hideEmphasis: hideEmphasis)
    }

    /// `hideReadings` keeps the readings' room but draws none of them.
    public init(inlines: [RichInline], font: Font = TypeScale.sentence, rubyFont: Font = TypeScale.furigana, hideEmphasis: Bool = false, hideReadings: Bool = false) {
        self.paragraphs = Self.paragraphs(inlines, hideEmphasis: hideEmphasis)
        self.font = font
        self.rubyFont = rubyFont
        self.hideReadings = hideReadings
    }

    public var body: some View {
        let hasReadings = paragraphs.contains { $0.contains { $0.reading != nil } }
        VStack(alignment: leading ? .leading : .center, spacing: Spacing.xs) {
            ForEach(Array(paragraphs.enumerated()), id: \.offset) { _, cells in
                paragraph(cells, hasReadings: hasReadings)
            }
        }
    }

    private func paragraph(_ cells: [Cell], hasReadings: Bool) -> some View {
        FlowLayout(spacing: 0, lineSpacing: Spacing.xs, leading: leading) {
            ForEach(Array(cells.enumerated()), id: \.offset) { _, cell in
                if let reading = cell.reading {
                    RubyLayout(overhangLeading: cell.overhangLeading, overhangTrailing: cell.overhangTrailing) {
                        Text(reading)
                            .font(rubyFont)
                            .foregroundStyle(theme.palette.secondaryText)
                            .fixedSize()
                            .opacity(cell.hidden || hideReadings ? 0 : 1)
                        base(cell)
                    }
                } else if hasReadings {
                    VStack(spacing: 0) {
                        // Keeps lines without readings as tall as lines with them.
                        Text(" ").font(rubyFont).hidden()
                        base(cell)
                    }
                } else {
                    base(cell)
                }
            }
        }
    }

    private func base(_ cell: Cell) -> some View {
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

    struct Cell: Equatable {
        var base: String
        var reading: String?
        var emphasized: Bool
        var hidden: Bool
        var overhangLeading = false
        var overhangTrailing = false
    }

    static func cells(_ inlines: [RichInline], hideEmphasis: Bool) -> [Cell] {
        paragraphs(inlines, hideEmphasis: hideEmphasis).flatMap { $0 }
    }

    /// Cells per paragraph. A line break inside a cell would make that one cell several
    /// lines tall and open a gap in the flow, so breaks end paragraphs instead; blank lines
    /// collapse, since a card has no room for empty paragraphs.
    static func paragraphs(_ inlines: [RichInline], hideEmphasis: Bool) -> [[Cell]] {
        rawCells(inlines, hideEmphasis: hideEmphasis)
            .split(whereSeparator: { $0.reading == nil && $0.base.allSatisfy(\.isNewline) })
            .map { RubyText.placeOverhangs(RubyText.attachClosingPunctuation(RubyText.mergeCompounds(Array($0)))) }
    }

    private static func rawCells(_ inlines: [RichInline], hideEmphasis: Bool) -> [Cell] {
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
            case .link(let label, _), .chip(let label), .symbol(let label, _):
                return chars(label, [])
            case .lineBreak:
                return [Cell(base: "\n", reading: nil, emphasized: false, hidden: false)]
            }
        }
    }
}

private struct FuriganaLeadingKey: EnvironmentKey {
    static let defaultValue = false
}

private struct QuietControlsKey: EnvironmentKey {
    static let defaultValue = false
}

extension EnvironmentValues {
    /// Controls drawn as plain grey glyphs, without their chip backgrounds: for a byline
    /// of small facts that should not compete with the card's text.
    var quietControls: Bool {
        get { self[QuietControlsKey.self] }
        set { self[QuietControlsKey.self] = newValue }
    }

    /// Furigana lines start at the leading edge instead of being centred.
    var furiganaLeading: Bool {
        get { self[FuriganaLeadingKey.self] }
        set { self[FuriganaLeadingKey.self] = newValue }
    }
}

// MARK: - Ruby

/// WebKit-like ruby placement shared by furigana sentences and rich definitions.
enum RubyText {
    /// Consecutive annotated runs become one compound (頂[ちょう]上[じょう] → 頂上/ちょうじょう)
    /// so the reading spreads over the whole word instead of pushing each kanji apart.
    static func mergeCompounds(_ cells: [FuriganaText.Cell]) -> [FuriganaText.Cell] {
        var out: [FuriganaText.Cell] = []
        for cell in cells {
            if let reading = cell.reading, let last = out.last, let lastReading = last.reading,
               last.emphasized == cell.emphasized, last.hidden == cell.hidden {
                out[out.count - 1].base += cell.base
                out[out.count - 1].reading = lastReading + reading
            } else {
                out.append(cell)
            }
        }
        return out
    }

    /// Characters a line may not start with (JIS X 4051 kinsoku): they stay with the
    /// character before them instead of wrapping alone.
    static func isLineStartProhibited(_ text: String) -> Bool {
        guard text.count == 1, let scalar = text.unicodeScalars.first else { return false }
        return "。、，．・：；？！」』）〕］｝〉》】ゝゞーぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮヵヶ…‥,.!?:;)]}".unicodeScalars.contains(scalar)
    }

    static func attachClosingPunctuation(_ cells: [FuriganaText.Cell]) -> [FuriganaText.Cell] {
        var out: [FuriganaText.Cell] = []
        for cell in cells {
            if cell.reading == nil, isLineStartProhibited(cell.base), let last = out.last,
               last.reading == nil, last.emphasized == cell.emphasized, last.hidden == cell.hidden {
                out[out.count - 1].base += cell.base
            } else {
                out.append(cell)
            }
        }
        return out
    }

    static func placeOverhangs(_ cells: [FuriganaText.Cell]) -> [FuriganaText.Cell] {
        var out = cells
        for index in out.indices where out[index].reading != nil {
            out[index].overhangLeading = index > 0 && acceptsOverhang(out[index - 1].reading, out[index - 1].base)
            out[index].overhangTrailing = index + 1 < out.count
                && acceptsOverhang(out[index + 1].reading, out[index + 1].base)
        }
        return out
    }

    /// Readings may overhang a neighbouring kana or punctuation mark that has no reading
    /// of its own (as in JIS X 4051 / WebKit), never kanji, whose own reading is ambiguous.
    static func acceptsOverhang(_ reading: String?, _ base: String) -> Bool {
        // A kana with punctuation attached (e.g. "た。") still takes an overhang.
        guard reading == nil, let first = base.first, base.count <= 2 else { return false }
        let base = String(first)
        return base.unicodeScalars.allSatisfy { scalar in
            switch scalar.value {
            case 0x3000...0x303F, 0x3040...0x309F, 0x30A0...0x30FF, 0xFF00...0xFFEF: true
            default: false
            }
        }
    }
}

/// Lays out a reading (first subview) over its base (second). A reading wider than its
/// base overhangs neighbours that allow it by up to half a base character on each side
/// before the base is spaced out.
struct RubyLayout: Layout {
    var overhangLeading: Bool
    var overhangTrailing: Bool

    struct Geometry: Equatable {
        var width: CGFloat
        var baseX: CGFloat
        var readingX: CGFloat
    }

    static func geometry(base: CGSize, reading: CGSize, leading: Bool, trailing: Bool) -> Geometry {
        // Half an em of the base font; its line height is a little over one em.
        let allowance = base.height * 0.4
        let left = leading ? allowance : 0
        let right = trailing ? allowance : 0
        let width = max(base.width, reading.width - left - right)
        let baseX = (width - base.width) / 2
        var readingX = baseX + (base.width - reading.width) / 2
        readingX = max(readingX, -left)
        readingX = min(readingX, width + right - reading.width)
        return Geometry(width: width, baseX: baseX, readingX: readingX)
    }

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard subviews.count == 2 else { return .zero }
        let reading = subviews[0].sizeThatFits(.unspecified)
        let base = subviews[1].sizeThatFits(.unspecified)
        let g = Self.geometry(base: base, reading: reading, leading: overhangLeading, trailing: overhangTrailing)
        return CGSize(width: g.width, height: reading.height + base.height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        guard subviews.count == 2 else { return }
        let reading = subviews[0].sizeThatFits(.unspecified)
        let base = subviews[1].sizeThatFits(.unspecified)
        let g = Self.geometry(base: base, reading: reading, leading: overhangLeading, trailing: overhangTrailing)
        subviews[0].place(at: CGPoint(x: bounds.minX + g.readingX, y: bounds.minY), proposal: .unspecified)
        subviews[1].place(at: CGPoint(x: bounds.minX + g.baseX, y: bounds.minY + reading.height), proposal: .unspecified)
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
    /// Items centre on their line instead of sharing its baseline edge (chips of mixed height).
    var centersLines: Bool = false

    /// Subview sizes, measured once per layout pass instead of on every arrange: card
    /// sentences and glossaries hold hundreds of per-character cells.
    func makeCache(subviews: Subviews) -> [CGSize] {
        subviews.map { $0.sizeThatFits(.unspecified) }
    }

    func updateCache(_ cache: inout [CGSize], subviews: Subviews) {
        cache = makeCache(subviews: subviews)
    }

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout [CGSize]) -> CGSize {
        let lines = arrange(width: proposal.width ?? .infinity, subviews: subviews, sizes: cache)
        let width = lines.map(\.width).max() ?? 0
        let height = lines.map(\.height).reduce(0, +) + lineSpacing * CGFloat(max(0, lines.count - 1))
        return CGSize(width: width, height: height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout [CGSize]) {
        var y = bounds.minY
        for line in arrange(width: bounds.width, subviews: subviews, sizes: cache) {
            var x = leading ? bounds.minX : bounds.minX + (bounds.width - line.width) / 2
            for index in line.indices {
                let size = cache[index]
                let drop = centersLines ? (line.height - size.height) / 2 : line.height - size.height
                subviews[index].place(at: CGPoint(x: x, y: y + drop), proposal: .unspecified)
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

    private func arrange(width: CGFloat, subviews: Subviews, sizes: [CGSize]) -> [Line] {
        var lines: [Line] = []
        var current = Line()
        for index in subviews.indices {
            if subviews[index][FlowLineBreak.self] {
                lines.append(current)
                current = Line()
                continue
            }
            let size = sizes[index]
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

/// The pitch drawn rather than named: a dot per mora on two levels over the reading, then
/// a faded particle, because only the particle tells a word that never falls from one that
/// falls right after it.
public struct PitchAccentView: View {
    var accent: PitchAccent
    @Environment(\.mataTheme) private var theme
    @Environment(\.quietControls) private var quiet

    public init(accent: PitchAccent) {
        self.accent = accent
    }

    private let step: CGFloat = 24
    private let rise: CGFloat = 14

    public var body: some View {
        let ink = quiet ? theme.palette.secondaryText : theme.palette.text
        VStack(spacing: Spacing.xs) {
            Canvas { context, _ in
                let points = accent.pattern.enumerated().map { index, high in
                    CGPoint(x: step * (CGFloat(index) + 0.5), y: high ? 4 : 4 + rise)
                }
                var word = Path()
                word.addLines(Array(points.dropLast()))
                context.stroke(word, with: .color(ink), style: StrokeStyle(lineWidth: 2, lineCap: .round, lineJoin: .round))
                var particle = Path()
                particle.addLines(Array(points.suffix(2)))
                context.stroke(particle, with: .color(ink.opacity(0.35)), style: StrokeStyle(lineWidth: 2, lineCap: .round, dash: [2, 4]))
                for (index, point) in points.enumerated() {
                    let dot = Path(ellipseIn: CGRect(x: point.x - 3.5, y: point.y - 3.5, width: 7, height: 7))
                    if index == points.count - 1 {
                        context.stroke(dot, with: .color(ink.opacity(0.45)), lineWidth: 1.5)
                    } else {
                        context.fill(dot, with: .color(ink))
                    }
                }
            }
            .frame(width: step * CGFloat(accent.pattern.count), height: rise + 8)
            HStack(spacing: 0) {
                ForEach(Array(accent.morae.enumerated()), id: \.offset) { _, mora in
                    Text(mora).frame(width: step)
                }
                Text(verbatim: "が").frame(width: step).foregroundStyle(ink.opacity(0.35))
            }
            .font(TypeScale.caption.weight(.medium))
        }
        .padding(.horizontal, quiet ? 0 : Spacing.s + 4)
        .padding(.vertical, quiet ? 0 : Spacing.s)
        .background(quiet ? .clear : theme.palette.secondaryText.opacity(0.12), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .accessibilityElement(children: .ignore)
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
    /// Bumped by `stop()`, so a `play` still fetching its media when the card moves on
    /// does not start over the next card.
    private var generation = 0
    public private(set) var playingFilename: String?
    public var lastError: String?

    public init(client: any MataCoreClient) {
        self.client = client
    }

    public func play(_ filename: String) async {
        lastError = nil
        let requested = generation
        do {
            let data = try await client.mediaData(named: filename)
            guard requested == generation else { return }
            guard let data else {
                // Usually media sync has not fetched it yet.
                lastError = "Audio \(filename) is not downloaded yet"
                return
            }
            play(data, named: filename)
        } catch {
            lastError = "Could not play \(filename): \(error.localizedDescription)"
        }
    }

    /// Plays audio that is not in the collection yet, e.g. a clip offered by "Find Audio".
    public func play(_ data: Data, named filename: String) {
        lastError = nil
        do {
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
        generation += 1
        player?.stop()
        player = nil
        playingFilename = nil
    }
}

extension View {
    /// Like Anki, a card's audio ends once the card leaves the screen (answered, undone,
    /// buried, or study closed), so it never plays over the next card. Revealing the
    /// answer keeps the same card, so question audio may run on into it.
    public func stopsAudio(_ audio: AudioPlaybackController?, when phase: StudyPhase) -> some View {
        onChange(of: phase.card?.id) { audio?.stop() }
            .onDisappear { audio?.stop() }
    }
}

public struct AudioButton: View {
    var filenames: [String]
    @Environment(AudioPlaybackController.self) private var audio
    @Environment(\.mataTheme) private var theme
    @Environment(\.quietControls) private var quiet

    public init(field: String) {
        self.filenames = AnkiFieldText.soundFilenames(in: field)
    }

    init(filenames: [String]) {
        self.filenames = filenames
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
                    .foregroundStyle(quiet ? theme.palette.secondaryText : theme.palette.text)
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
                Image(nsImage: image).resizable().scaledToFit().clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
                #else
                Image(uiImage: image).resizable().scaledToFit().clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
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
