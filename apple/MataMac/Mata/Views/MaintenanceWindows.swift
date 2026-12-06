import SwiftUI
import MataUI

/// Tools ▸ Empty Cards.
struct EmptyCardsWindow: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if let client = model.client {
            NavigationStack {
                EmptyCardsView(model: EmptyCardsModel(client: client)) { Task { await model.refresh() } }
            }
            .frame(minWidth: 480, minHeight: 400)
        } else {
            ProgressView()
        }
    }
}

/// Find Duplicates.
struct DuplicatesWindow: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if let client = model.client {
            NavigationStack {
                DuplicatesView(model: DuplicatesModel(client: client)) { Task { await model.refresh() } }
            }
            .frame(minWidth: 480, minHeight: 440)
        } else {
            ProgressView()
        }
    }
}
