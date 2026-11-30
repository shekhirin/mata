import SwiftUI

/// A deck edit that needs the user first: a new name, or confirmation before deleting.
public enum PendingDeckEdit: Hashable, Identifiable {
    case rename(DeckSummary)
    case delete(DeckSummary)

    public var id: Self { self }
}

/// Context-menu items for a deck row: Rename…, Move To, Delete….
public struct DeckEditMenu: View {
    let deck: DeckSummary
    let decks: [DeckSummary]
    let begin: (PendingDeckEdit) -> Void
    let move: (DeckSummary?) -> Void

    /// `move` gets the new parent, or `nil` for the top level.
    public init(deck: DeckSummary, decks: [DeckSummary], begin: @escaping (PendingDeckEdit) -> Void, move: @escaping (DeckSummary?) -> Void) {
        self.deck = deck
        self.decks = decks
        self.begin = begin
        self.move = move
    }

    public var body: some View {
        Button("Rename…", systemImage: "pencil") { begin(.rename(deck)) }
        Menu("Move To", systemImage: "folder") {
            if !deck.isTopLevel {
                Button("Top Level") { move(nil) }
                Divider()
            }
            ForEach(deck.moveTargets(in: decks)) { target in
                Button(target.displayName) { move(target) }
            }
        }
        Divider()
        Button("Delete…", systemImage: "trash", role: .destructive) { begin(.delete(deck)) }
    }
}

extension View {
    /// Presents the rename alert and delete confirmation for `pending`.
    public func deckEditPrompts(
        _ pending: Binding<PendingDeckEdit?>,
        rename: @escaping (DeckSummary, String) -> Void,
        delete: @escaping (DeckSummary) -> Void
    ) -> some View {
        modifier(DeckEditPrompts(pending: pending, rename: rename, delete: delete))
    }
}

private struct DeckEditPrompts: ViewModifier {
    @Binding var pending: PendingDeckEdit?
    let rename: (DeckSummary, String) -> Void
    let delete: (DeckSummary) -> Void
    @State private var name = ""

    func body(content: Content) -> some View {
        content
            .alert("Rename Deck", isPresented: presented(renaming), presenting: renaming) { deck in
                TextField("Parent::Child", text: $name)
                Button("Rename") { rename(deck, name) }
                Button("Cancel", role: .cancel) {}
            }
            .confirmationDialog(
                deleting.map { "Delete “\($0.name)”?" } ?? "",
                isPresented: presented(deleting),
                titleVisibility: .visible,
                presenting: deleting
            ) { deck in
                Button("Delete", role: .destructive) { delete(deck) }
                Button("Cancel", role: .cancel) {}
            } message: { deck in
                Text(deck.isDefault
                    ? "Its subdecks and all their cards will be deleted. Like in Anki, the Default deck is hidden while empty and comes back when cards are added to it. This can’t be undone."
                    : "This deck, its subdecks and all their cards will be deleted. This can’t be undone.")
            }
            .onChange(of: pending) {
                if case .rename(let deck) = pending { name = deck.name }
            }
    }

    private var renaming: DeckSummary? {
        if case .rename(let deck) = pending { deck } else { nil }
    }

    private var deleting: DeckSummary? {
        if case .delete(let deck) = pending { deck } else { nil }
    }

    private func presented(_ deck: DeckSummary?) -> Binding<Bool> {
        Binding(get: { deck != nil }, set: { if !$0 { pending = nil } })
    }
}
