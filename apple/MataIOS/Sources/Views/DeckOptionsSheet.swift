import MataUI
import SwiftUI

/// One deck's options: its daily new cards, whether Today includes it, and the edits that
/// otherwise live in the row's context menu.
struct DeckOptionsSheet: View {
    let deck: DeckSummary
    let decks: DeckListViewModel
    /// Runs a deck edit and refreshes what depends on it.
    let edit: (@escaping @MainActor () async -> Void) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var newPerDay: Int
    @State private var pendingEdit: PendingDeckEdit?

    /// Anki's deck options accept at most 9999 new cards per day.
    private static let newPerDayRange = 0...9999

    init(deck: DeckSummary, decks: DeckListViewModel, edit: @escaping (@escaping @MainActor () async -> Void) -> Void) {
        self.deck = deck
        self.decks = decks
        self.edit = edit
        self._newPerDay = State(initialValue: deck.newPerDay ?? 0)
    }

    /// The current deck, so renames and moves show while the sheet stays open.
    private var current: DeckSummary { decks.deck(deck.id) ?? deck }

    /// The paused ancestor that keeps this deck out of Today regardless of its own mark.
    private var pausedAncestor: DeckSummary? {
        decks.decks.first { $0.id != deck.id && $0.isPaused && current.isWithin($0) }
    }

    var body: some View {
        NavigationStack {
            Form {
                if current.newPerDay != nil {
                    Section {
                        Stepper(value: $newPerDay, in: Self.newPerDayRange) {
                            LabeledContent("New cards per day", value: newPerDay.formatted())
                        }
                        .accessibilityIdentifier("deckOptions.newPerDay")
                    } footer: {
                        Text(current.children(in: decks.decks).isEmpty
                            ? "Due reviews are always studied. New cards come in up to this limit each day."
                            : "Due reviews are always studied. New cards come in up to this limit each day, shared with the subdecks.")
                    }
                }
                Section {
                    Toggle("Include in daily study", isOn: Binding(
                        get: { !current.isPaused },
                        set: { include in edit { await decks.setPaused(current, !include) } }
                    ))
                    .disabled(pausedAncestor != nil)
                    .accessibilityIdentifier("deckOptions.include")
                } footer: {
                    if let pausedAncestor {
                        Text("Left out because “\(pausedAncestor.name)” is paused.")
                    } else if current.children(in: decks.decks).isEmpty {
                        Text("When off, this deck stays out of Today. You can still study it from here; cards and progress are kept.")
                    } else {
                        Text("When off, this deck and its subdecks stay out of Today. You can still study them from here; cards and progress are kept.")
                    }
                }
                Section {
                    Button("Rename…", systemImage: "pencil") { pendingEdit = .rename(current) }
                    Menu {
                        if !current.isTopLevel {
                            Button("Top Level") { edit { await decks.moveDeck(current, under: nil) } }
                            Divider()
                        }
                        ForEach(current.moveTargets(in: decks.decks)) { target in
                            Button(target.name) { edit { await decks.moveDeck(current, under: target) } }
                        }
                    } label: {
                        Label("Move To", systemImage: "folder")
                    }
                }
                Section {
                    Button("Delete Deck", systemImage: "trash", role: .destructive) { pendingEdit = .delete(current) }
                        .foregroundStyle(.red)
                }
            }
            .navigationTitle(current.title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done", systemImage: "checkmark") { dismiss() }
                        .accessibilityIdentifier("deckOptions.done")
                }
            }
            .deckEditPrompts(
                $pendingEdit,
                rename: { deck, name in edit { await decks.renameDeck(deck, to: name) } },
                delete: { deck in
                    dismiss()
                    edit { await decks.deleteDeck(deck) }
                }
            )
        }
        // Stepper taps would each sync a deck change; the limit is written once, on close.
        .onDisappear {
            let limit = newPerDay
            if let stored = current.newPerDay, stored != limit, decks.deck(deck.id) != nil {
                edit { await decks.setNewLimit(current, limit) }
            }
        }
    }
}
