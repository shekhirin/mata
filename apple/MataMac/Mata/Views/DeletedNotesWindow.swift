import SwiftUI
import MataUI

/// Deleted notes, each restorable into a chosen deck.
struct DeletedNotesWindow: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if let client = model.client {
            NavigationStack {
                DeletedNotesView(model: DeletedNotesModel(client: client)) { Task { await model.refresh() } }
            }
            .frame(minWidth: 520, minHeight: 400)
        } else {
            ProgressView()
        }
    }
}
