import SwiftUI

/// Renders one side of a card with whichever renderer the registry picks.
public struct CardView: View {
    var card: StudyCard
    var side: CardSide
    var registry: CardRendererRegistry
    var client: any MataCoreClient
    /// Tap on empty card space, with the horizontal position as a fraction of the width.
    /// Interactive content (buttons, links, audio) keeps its own taps.
    var onTap: (@MainActor (Double) -> Void)?
    @Environment(\.mataTheme) private var theme
    @Environment(AudioPlaybackController.self) private var audio
    @Environment(\.vocabDisplay) private var vocabDisplay

    public init(
        card: StudyCard,
        side: CardSide,
        registry: CardRendererRegistry,
        client: any MataCoreClient,
        onTap: (@MainActor (Double) -> Void)? = nil
    ) {
        self.card = card
        self.side = side
        self.registry = registry
        self.client = client
        self.onTap = onTap
    }

    /// Plays the word once when the answer appears, if the user asked for it.
    private func autoplay(_ renderer: CardRenderer) async {
        guard side == .answer, vocabDisplay.autoplayAudio, case .vocab(let note) = renderer,
              let first = note.word.audio.first
        else { return }
        await audio.play(first)
    }

    public var body: some View {
        let renderer = registry.renderer(for: card)
        if let block = renderer.blocks(for: card, side: side, options: vocabDisplay) {
            Group {
                if let staged = StagedCard(block) {
                    NativeCardScroll(inset: false, onTap: onTap) { StagedCardView(card: staged, client: client) }
                } else {
                    NativeCardScroll(onTap: onTap) { NativeCardView(block: block, client: client) }
                }
            }
            .task(id: "\(card.id)-\(side)") { await autoplay(renderer) }
        } else if let error = card.templateError {
            // Only vocab notes get here without HTML, and only when the user chose HTML.
            ContentUnavailableView("This card's template can't be shown", systemImage: "exclamationmark.triangle",
                                   description: Text(error))
        } else {
            AnkiWebCardView(
                html: AnkiHTMLDocument.build(
                    bodyHTML: side == .question ? card.questionHTML : card.answerHTML,
                    css: card.notetype.css,
                    ord: card.ord,
                    nightMode: theme.isNightMode,
                    platformClasses: AnkiHTMLDocument.platformClasses
                ),
                client: client,
                onPlaySound: { name in Task { await audio.play(name) } },
                onTap: onTap
            )
        }
    }
}

/// A card whose root column opens with a stage: the stage spans the full width and runs up
/// under the navigation bar, and the rest sits below it in the usual reading column.
struct StagedCard {
    var stage: [CardBlock]
    var rest: [CardBlock]

    init?(_ block: CardBlock) {
        guard case .column(_, _, _, let children) = block, case .stage(let stage)? = children.first else { return nil }
        self.stage = stage
        self.rest = Array(children.dropFirst())
    }
}

struct StagedCardView: View {
    var card: StagedCard
    var client: any MataCoreClient
    @Environment(\.mataTheme) private var theme

    var body: some View {
        VStack(spacing: 0) {
            StageView(blocks: card.stage, client: client)
            if !card.rest.isEmpty {
                VStack(alignment: .leading, spacing: Spacing.l) {
                    ForEach(Array(card.rest.enumerated()), id: \.offset) { _, child in
                        CardBlockView(block: child, client: client)
                    }
                }
                .frame(maxWidth: 640, alignment: .leading)
                .padding(.horizontal, Spacing.l)
                .padding(.vertical, Spacing.l)
                .frame(maxWidth: .infinity)
                .environment(\.furiganaLeading, true)
                .environment(\.furiganaEmphasis, .contrast)
                .foregroundStyle(theme.palette.text)
            }
        }
    }
}

/// The neutral panel behind the prompt. It is always dark, in either appearance, so the
/// word reads the same everywhere and Show Answer can share its colour.
struct StageView: View {
    var blocks: [CardBlock]
    var client: any MataCoreClient
    @Environment(\.mataTheme) private var theme

    var body: some View {
        let shape = UnevenRoundedRectangle(bottomLeadingRadius: 36, bottomTrailingRadius: 36, style: .continuous)
        VStack(spacing: Spacing.l) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { _, child in
                CardBlockView(block: child, client: client)
            }
        }
        .frame(maxWidth: 640)
        .padding(.horizontal, Spacing.l)
        .padding(.top, Spacing.l)
        .padding(.bottom, Spacing.xl)
        .frame(maxWidth: .infinity, minHeight: 220)
        .foregroundStyle(MataTheme.dark.palette.text)
        .environment(\.mataTheme, .dark)
        .environment(\.colorScheme, .dark)
        .environment(\.furiganaEmphasis, .contrast)
        // Runs on up behind the navigation bar, so the panel meets the top of the screen.
        .background(alignment: .bottom) {
            shape.fill(theme.palette.stage).padding(.top, -1000)
        }
    }
}

/// Draws a resolved `CardBlock` tree; the single place native card styling lives.
struct NativeCardView: View {
    var block: CardBlock
    var client: any MataCoreClient
    @Environment(\.mataTheme) private var theme

    var body: some View {
        CardBlockView(block: block, client: client)
            .foregroundStyle(theme.palette.text)
    }
}

struct CardBlockView: View {
    var block: CardBlock
    var client: any MataCoreClient
    @Environment(\.mataTheme) private var theme

    var body: some View {
        switch block {
        case .column(let alignment, let spacing, let fill, let children):
            let stack = VStack(alignment: alignment.horizontal, spacing: spacing.points) {
                ForEach(Array(children.enumerated()), id: \.offset) { _, child in
                    CardBlockView(block: child, client: client)
                }
            }
            if fill {
                stack.frame(maxWidth: .infinity)
            } else {
                stack
            }
        case .row(let spacing, let children):
            // Wraps rather than squeezing: two pitch graphs, audio and frequency overflow a phone.
            FlowLayout(spacing: spacing.points, lineSpacing: spacing.points, leading: true, centersLines: true) {
                ForEach(Array(children.enumerated()), id: \.offset) { _, child in
                    CardBlockView(block: child, client: client)
                }
            }
        case .text(let text, let font, let tone, let alignment):
            Text(text)
                .font(font.font)
                .multilineTextAlignment(alignment.text)
                .foregroundStyle(tone == .secondary ? theme.palette.secondaryText : theme.palette.text)
        case .furigana(let source, let font, let hideEmphasis):
            FuriganaText(source, font: font.font, hideEmphasis: hideEmphasis)
        case .ruby(let runs, let font, let hideTarget, let hideReadings):
            FuriganaText(inlines: runs.map(\.inline), font: font.font, hideEmphasis: hideTarget, hideReadings: hideReadings)
        case .stage(let children):
            StageView(blocks: children, client: client)
        case .quote(let children):
            HStack(alignment: .top, spacing: Spacing.m - 4) {
                Rectangle().fill(theme.palette.secondaryText.opacity(0.35)).frame(width: 2)
                VStack(alignment: .leading, spacing: Spacing.s) {
                    ForEach(Array(children.enumerated()), id: \.offset) { _, child in
                        CardBlockView(block: child, client: client)
                    }
                }
                .environment(\.furiganaLeading, true)
            }
            .fixedSize(horizontal: false, vertical: true)
        case .chips(let labels):
            FlowLayout(spacing: Spacing.xs, lineSpacing: Spacing.xs, leading: true) {
                ForEach(Array(labels.enumerated()), id: \.offset) { _, label in
                    Text(label)
                        .font(.caption.weight(.medium))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(theme.palette.secondaryText.opacity(0.12), in: Capsule())
                        .foregroundStyle(theme.palette.secondaryText)
                }
            }
        case .pitch(let accent):
            PitchAccentView(accent: accent)
        case .audio(let filenames):
            AudioButton(filenames: filenames)
        case .image(let name, let maxHeight):
            MediaImage(filename: name, client: client).frame(maxWidth: .infinity, maxHeight: maxHeight)
        case .rich(let html, let font):
            RichHTMLView(html, font: font.font, client: client)
        case .section(let title, let expanded, let children):
            CollapsibleSection(title, expanded: expanded) {
                ForEach(Array(children.enumerated()), id: \.offset) { _, child in
                    CardBlockView(block: child, client: client)
                }
            }
        case .frequency(let frequency):
            FrequencyBadge(frequency: frequency)
        case .source(let html):
            Label {
                RichHTMLView(html, font: .footnote, client: client)
            } icon: {
                Image(systemName: "book.closed").font(.footnote)
            }
            .foregroundStyle(theme.palette.secondaryText)
            .padding(.top, Spacing.s)
        case .cloze(let spans):
            spans.reduce(Text("")) { partial, span in
                switch span {
                case .plain(let s):
                    partial + Text(AnkiFieldText.plainText(s))
                case .revealed(let s):
                    partial + Text(AnkiFieldText.plainText(s)).bold().foregroundColor(theme.palette.accent)
                case .hidden(let placeholder):
                    partial + Text(placeholder).bold().foregroundColor(theme.palette.accent)
                }
            }
            .font(TypeScale.sentence)
            .multilineTextAlignment(.center)
        case .divider:
            Divider().overlay(theme.palette.divider)
        }
    }
}

extension CardAlignment {
    var horizontal: HorizontalAlignment {
        switch self {
        case .leading: .leading
        case .center: .center
        }
    }

    var text: TextAlignment {
        switch self {
        case .leading: .leading
        case .center: .center
        }
    }
}

extension CardSpacing {
    var points: CGFloat {
        switch self {
        case .s: Spacing.s
        case .m: Spacing.m
        case .l: Spacing.l
        }
    }
}

extension CardFont {
    var font: Font {
        switch self {
        case .display: TypeScale.display
        case .headword: TypeScale.headword
        case .title: TypeScale.title
        case .body: TypeScale.body
        case .sentence: TypeScale.sentence
        case .caption: TypeScale.caption
        case .footnote: .footnote
        }
    }
}

struct NativeCardScroll<Content: View>: View {
    /// Off for content that lays out its own margins (a staged card spans the full width).
    var inset = true
    var onTap: (@MainActor (Double) -> Void)?
    @ViewBuilder var content: Content
    @State private var width: CGFloat = 0

    init(inset: Bool = true, onTap: (@MainActor (Double) -> Void)? = nil, @ViewBuilder content: () -> Content) {
        self.inset = inset
        self.onTap = onTap
        self.content = content()
    }

    var body: some View {
        ScrollView {
            if inset {
                content
                    .frame(maxWidth: 640)
                    .padding(.horizontal, Spacing.l)
                    .padding(.vertical, Spacing.xl)
                    .frame(maxWidth: .infinity)
            } else {
                content
            }
        }
        // The whole card area, including blank space below short cards, is a tap target;
        // child buttons and links take precedence over this parent gesture.
        .contentShape(Rectangle())
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width = $0 }
        .onTapGesture(coordinateSpace: .local) { location in
            guard let onTap, width > 0 else { return }
            onTap(Double(location.x / width))
        }
    }
}

extension StudyCard {
    func value(_ index: Int?) -> String? {
        guard let index, index < fields.count else { return nil }
        let value = fields[index]
        let isEmpty = AnkiFieldText.plainText(value).isEmpty && AnkiFieldText.mediaReferences(in: value).isEmpty
        return isEmpty ? nil : value
    }

    func images(_ index: Int?) -> [String] {
        guard let value = value(index) else { return [] }
        return AnkiFieldText.mediaReferences(in: value).compactMap {
            if case .image(let name) = $0 { name } else { nil }
        }
    }
}

/// How often a word turns up, as a learner reads it: signal bars and a plain word rather
/// than a position in a corpus list. Tapping lists every dictionary's value.
struct FrequencyBadge: View {
    var frequency: LapisFrequency
    @State private var showsEntries = false
    @Environment(\.mataTheme) private var theme

    var body: some View {
        if frequency.entries.isEmpty {
            chip
        } else {
            Button { showsEntries = true } label: { chip }
                .buttonStyle(.plain)
                .popover(isPresented: $showsEntries) {
                    VStack(alignment: .leading, spacing: Spacing.xs) {
                        ForEach(frequency.entries, id: \.self) { entry in
                            Text(entry).font(.footnote).monospacedDigit()
                        }
                    }
                    .padding(Spacing.m)
                    .presentationCompactAdaptation(.popover)
                }
        }
    }

    private var chip: some View {
        let band = FrequencyBand(rank: frequency.rank)
        return HStack(spacing: 7) {
            if let band {
                HStack(alignment: .bottom, spacing: 2) {
                    ForEach(0..<FrequencyBand.allCases.count, id: \.self) { index in
                        RoundedRectangle(cornerRadius: 1)
                            .fill(index < band.bars ? theme.palette.text : theme.palette.text.opacity(0.2))
                            .frame(width: 3, height: 5 + CGFloat(index) * 2.5)
                    }
                }
                Text(band.label)
            } else {
                Text(frequency.rank).monospacedDigit()
            }
        }
        .font(.subheadline.weight(.semibold))
        .foregroundStyle(theme.palette.text)
        .padding(.horizontal, 14)
        .frame(height: 40)
        .background(theme.palette.secondaryText.opacity(0.14), in: Capsule())
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(band.map { "\($0.label), frequency rank \(frequency.rank)" } ?? "Frequency rank \(frequency.rank)")
        .accessibilityIdentifier("card.frequency")
    }
}

/// Frequency rank bands. The cut-offs follow common learner milestones: the top thousand
/// words cover most everyday text, and past thirty thousand a word is specialist.
enum FrequencyBand: Int, CaseIterable {
    case rare = 1, uncommon, frequent, common, essential

    init?(rank: String) {
        guard let rank = Int(rank), rank > 0 else { return nil }
        switch rank {
        case ...1_000: self = .essential
        case ...5_000: self = .common
        case ...15_000: self = .frequent
        case ...30_000: self = .uncommon
        default: self = .rare
        }
    }

    var bars: Int { rawValue }

    var label: String {
        switch self {
        case .essential: "Essential"
        case .common: "Common"
        case .frequent: "Frequent"
        case .uncommon: "Uncommon"
        case .rare: "Rare"
        }
    }
}

extension VocabRuby {
    var inline: RichInline {
        let style: RichStyle = target ? .emphasis : []
        if let reading { return .ruby(base: base, reading: reading, style) }
        return .text(base, style)
    }
}
