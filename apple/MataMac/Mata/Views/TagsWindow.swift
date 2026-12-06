import SwiftUI
import MataUI

/// The tag manager: rename, merge, delete, and clear unused tags.
struct TagsWindow: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if let client = model.client {
            NavigationStack {
                TagManagerView(model: TagManagerModel(client: client)) { Task { await model.refresh() } }
            }
            .frame(minWidth: 420, minHeight: 400)
        } else {
            ProgressView()
        }
    }
}
