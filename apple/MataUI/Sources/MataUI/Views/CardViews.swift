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

    public var body: some View {
        switch registry.renderer(for: card) {
        case .kaishi(let fields):
            NativeCardScroll(onTap: onTap) { KaishiCardView(card: card, fields: fields, side: side, client: client) }
        case .lapis(let fields):
            NativeCardScroll(onTap: onTap) { LapisCardView(card: card, fields: fields, side: side, client: client) }
        case .basic(let front, let back):
            NativeCardScroll(onTap: onTap) { BasicCardView(card: card, front: front, back: back, side: side, client: client) }
        case .cloze(let text, let extra):
            NativeCardScroll(onTap: onTap) { ClozeCardView(card: card, text: text, extra: extra, side: side, client: client) }
        case .web:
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

struct NativeCardScroll<Content: View>: View {
    var onTap: (@MainActor (Double) -> Void)?
    @ViewBuilder var content: Content
    @State private var width: CGFloat = 0

    init(onTap: (@MainActor (Double) -> Void)? = nil, @ViewBuilder content: () -> Content) {
        self.onTap = onTap
        self.content = content()
    }

    var body: some View {
        ScrollView {
            content
                .frame(maxWidth: 640)
                .padding(.horizontal, Spacing.l)
                .padding(.vertical, Spacing.xl)
                .frame(maxWidth: .infinity)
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

// MARK: - Kaishi 1.5k

struct KaishiCardView: View {
    var card: StudyCard
    var fields: KaishiFields
    var side: CardSide
    var client: any MataCoreClient
    @Environment(\.mataTheme) private var theme

    var body: some View {
        VStack(spacing: Spacing.l) {
            headword
            if side == .answer {
                Divider().overlay(theme.palette.divider)
                answer
            }
        }
        .foregroundStyle(theme.palette.text)
    }

    @ViewBuilder private var headword: some View {
        VStack(spacing: Spacing.s) {
            // Readings stay hidden on the front: recognising the word is the test.
            if side == .answer, let furigana = card.value(fields.furigana) {
                FuriganaText(furigana, font: TypeScale.headword)
            } else {
                Text(AnkiFieldText.plainText(card.fields[fields.word])).font(TypeScale.headword)
            }
            if side == .answer {
                if let reading = card.value(fields.reading), card.value(fields.furigana) == nil {
                    Text(AnkiFieldText.plainText(reading))
                        .font(TypeScale.body)
                        .foregroundStyle(theme.palette.secondaryText)
                }
                pitch
                if let audio = card.value(fields.audio) {
                    AudioButton(field: audio)
                }
            }
        }
    }

    @ViewBuilder private var pitch: some View {
        if let pitchField = card.value(fields.pitchAccent),
           let reading = card.value(fields.reading).map(AnkiFieldText.plainText) {
            ForEach(PitchAccent.downsteps(in: pitchField), id: \.self) { downstep in
                if let accent = PitchAccent(reading: reading, downstep: downstep) {
                    PitchAccentView(accent: accent)
                }
            }
        }
    }

    @ViewBuilder private var answer: some View {
        VStack(alignment: .leading, spacing: Spacing.m) {
            Text(AnkiFieldText.plainText(card.fields[fields.meaning]))
                .font(TypeScale.title)
                .frame(maxWidth: .infinity, alignment: .center)
            if let sentence = card.value(fields.sentenceFurigana) ?? card.value(fields.sentence) {
                VStack(spacing: Spacing.s) {
                    FuriganaText(sentence)
                    if let meaning = card.value(fields.sentenceMeaning) {
                        Text(AnkiFieldText.plainText(meaning))
                            .font(TypeScale.caption)
                            .foregroundStyle(theme.palette.secondaryText)
                    }
                    if let audio = card.value(fields.sentenceAudio) {
                        AudioButton(field: audio)
                    }
                }
                .frame(maxWidth: .infinity)
            }
            ForEach(card.images(fields.picture), id: \.self) { name in
                MediaImage(filename: name, client: client).frame(maxHeight: 240)
            }
            if let notes = card.value(fields.notes) {
                CollapsibleSection("Notes", expanded: false) {
                    RichHTMLView(notes, font: TypeScale.caption, client: client)
                }
            }
        }
    }
}

// MARK: - Lapis

struct LapisCardView: View {
    var card: StudyCard
    var fields: LapisFields
    var side: CardSide
    var client: any MataCoreClient
    @Environment(\.mataTheme) private var theme

    private var style: LapisCardStyle { LapisCardStyle(fields: fields, values: card.fields) }

    var body: some View {
        VStack(spacing: Spacing.l) {
            if let frequency = LapisFrequency(fields: fields, values: card.fields) {
                HStack {
                    Spacer()
                    FrequencyBadge(frequency: frequency)
                }
                .padding(.bottom, -Spacing.m)
            }
            front
            if side == .answer {
                back
            }
        }
        .foregroundStyle(theme.palette.text)
    }

    private var sentenceSource: String? {
        card.value(fields.sentenceFurigana).flatMap { side == .answer ? $0 : nil } ?? card.value(fields.sentence)
    }

    @ViewBuilder private var front: some View {
        switch style {
        case .word:
            expression
        case .sentence:
            if let sentence = sentenceSource { FuriganaText(sentence) } else { expression }
        case .wordAndSentence:
            expression
            if let sentence = sentenceSource { FuriganaText(sentence) }
        case .click:
            // The mined word is blanked until the answer side.
            if let sentence = sentenceSource {
                FuriganaText(sentence, hideEmphasis: side == .question)
            } else {
                expression
            }
        case .audio:
            // The answer side's header shows the expression, so only the prompt lives here.
            if side == .question {
                AudioButton(field: card.value(fields.audio) ?? "")
            }
        }
        if side == .question, let hint = card.value(fields.hint) {
            Text(AnkiFieldText.plainText(hint))
                .font(TypeScale.caption)
                .foregroundStyle(theme.palette.secondaryText)
        }
    }

    @ViewBuilder private var expression: some View {
        if side == .answer, let furigana = card.value(fields.furigana) {
            FuriganaText(furigana, font: TypeScale.headword)
        } else {
            Text(AnkiFieldText.plainText(card.fields[fields.expression])).font(TypeScale.headword)
        }
    }

    @ViewBuilder private var back: some View {
        // Header: the word's pronunciation, then the sentence it was mined from — the
        // context comes before the dictionary, as in Lapis.
        VStack(spacing: Spacing.m) {
            HStack(alignment: .center, spacing: Spacing.m) {
                // Styles whose front hid the headword reveal it here.
                if style == .sentence || style == .click || style == .audio {
                    expression
                }
                pitch
                if let audio = card.value(fields.audio) {
                    AudioButton(field: audio)
                }
            }
            if style == .word, let sentence = sentenceSource {
                FuriganaText(sentence)
            }
            if let audio = card.value(fields.sentenceAudio) {
                AudioButton(field: audio)
            }
        }
        .frame(maxWidth: .infinity)

        Divider().overlay(theme.palette.divider)

        VStack(alignment: .leading, spacing: Spacing.m) {
            // Yomitan writes structured glossaries (senses, tags, examples); they render
            // natively. The full glossary is secondary when a main definition exists.
            if let main = card.value(fields.mainDefinition) {
                RichHTMLView(main, client: client)
            }
            if fields.definition != fields.mainDefinition, let glossary = card.value(fields.definition) {
                CollapsibleSection(card.value(fields.mainDefinition) == nil ? "Definition" : "Glossary",
                                   expanded: card.value(fields.mainDefinition) == nil) {
                    RichHTMLView(glossary, client: client)
                }
            }
            ForEach(card.images(fields.definitionPicture), id: \.self) { name in
                MediaImage(filename: name, client: client).frame(maxHeight: 200)
            }
            ForEach(card.images(fields.picture), id: \.self) { name in
                MediaImage(filename: name, client: client).frame(maxHeight: 240)
            }
            if let misc = card.value(fields.miscInfo) {
                // Where the word was mined (a book, show or site), as a quiet footer.
                Label {
                    RichHTMLView(misc, font: .footnote, client: client)
                } icon: {
                    Image(systemName: "book.closed").font(.footnote)
                }
                .foregroundStyle(theme.palette.secondaryText)
                .padding(.top, Spacing.s)
            }
        }
    }

    @ViewBuilder private var pitch: some View {
        if let pitchField = card.value(fields.pitchPosition),
           let reading = card.value(fields.reading).map(AnkiFieldText.plainText) {
            ForEach(PitchAccent.downsteps(in: pitchField), id: \.self) { downstep in
                if let accent = PitchAccent(reading: reading, downstep: downstep) {
                    PitchAccentView(accent: accent)
                }
            }
        }
    }
}

/// A word's frequency rank as a small badge; tapping lists every dictionary's value.
struct FrequencyBadge: View {
    var frequency: LapisFrequency
    @State private var showsEntries = false
    @Environment(\.mataTheme) private var theme

    var body: some View {
        Button {
            showsEntries = true
        } label: {
            HStack(spacing: 3) {
                Image(systemName: "chart.bar.fill").imageScale(.small)
                Text(frequency.rank).monospacedDigit()
                if !frequency.entries.isEmpty {
                    Image(systemName: "chevron.down").imageScale(.small)
                }
            }
            .font(.footnote)
            .foregroundStyle(theme.palette.secondaryText)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(theme.palette.secondaryText.opacity(0.1), in: Capsule())
        }
        .buttonStyle(.plain)
        .disabled(frequency.entries.isEmpty)
        .accessibilityLabel("Frequency rank \(frequency.rank)")
        .accessibilityIdentifier("card.frequency")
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

// MARK: - Basic & Cloze

struct BasicCardView: View {
    var card: StudyCard
    var front: Int
    var back: Int
    var side: CardSide
    var client: any MataCoreClient
    @Environment(\.mataTheme) private var theme

    var body: some View {
        VStack(spacing: Spacing.l) {
            FieldBlock(card: card, index: front, font: TypeScale.headword, client: client)
            if side == .answer {
                Divider().overlay(theme.palette.divider)
                FieldBlock(card: card, index: back, font: TypeScale.title, client: client)
            }
        }
        .foregroundStyle(theme.palette.text)
    }
}

struct ClozeCardView: View {
    var card: StudyCard
    var text: Int
    var extra: Int?
    var side: CardSide
    var client: any MataCoreClient
    @Environment(\.mataTheme) private var theme

    var body: some View {
        VStack(spacing: Spacing.l) {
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
            if side == .answer, let extra, card.value(extra) != nil {
                Divider().overlay(theme.palette.divider)
                FieldBlock(card: card, index: extra, font: TypeScale.body, client: client)
            }
        }
        .foregroundStyle(theme.palette.text)
    }

    private var spans: [ClozeSpan] {
        Cloze.render(card.fields[text], clozeNumber: card.ord + 1, side: side)
    }
}

/// A simple field: text, its images, and an audio button.
struct FieldBlock: View {
    var card: StudyCard
    var index: Int
    var font: Font
    var client: any MataCoreClient

    var body: some View {
        let value = card.fields[index]
        VStack(spacing: Spacing.m) {
            let text = AnkiFieldText.plainText(value)
            if !text.isEmpty {
                Text(text).font(font).multilineTextAlignment(.center)
            }
            ForEach(card.images(index), id: \.self) { name in
                MediaImage(filename: name, client: client).frame(maxHeight: 280)
            }
            AudioButton(field: value)
        }
    }
}
