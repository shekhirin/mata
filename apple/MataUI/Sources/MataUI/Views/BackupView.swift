import SwiftUI
#if canImport(UserNotifications)
import UserNotifications
#endif

/// Settings rows for the sync server's backup of this account. Shows nothing on servers
/// without backups.
public struct BackupStatusRows: View {
    public var model: BackupModel
    public var review: () -> Void

    public init(model: BackupModel, review: @escaping () -> Void) {
        self.model = model
        self.review = review
    }

    public var body: some View {
        if let status = model.status {
            if let blocked = status.needsReview {
                Button(action: review) {
                    Label {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Backup needs review")
                            Text(BackupText.headline(blocked))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    } icon: {
                        Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.orange)
                    }
                }
                .accessibilityIdentifier("backup.review")
            }
            LabeledContent("Backs up to", value: status.backupUser ?? "Nowhere")
            if status.backupUser != nil {
                LabeledContent("Last backup", value: BackupText.date(status.lastSuccess) ?? "Never")
                if let held = status.backup {
                    LabeledContent("Backup holds", value: BackupText.counts(held))
                }
                if case .approved = status.phase {
                    Text("Approved; the server uploads it on its next run.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                } else if status.running {
                    Text("Backing up now…").font(.caption).foregroundStyle(.secondary)
                } else if let next = BackupText.date(status.nextRun) {
                    LabeledContent("Next backup", value: next)
                }
                if let failure = status.lastFailure {
                    Text("Last attempt failed: \(failure)")
                        .font(.caption)
                        .foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        if let problem = model.problem {
            Text("Could not check the backup: \(problem)")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }
}

/// The question the server asks when a snapshot would shrink the backup: replace the
/// backup with it, or keep the backup as it is.
public struct BackupReviewView: View {
    public var model: BackupModel
    public var client: any MataCoreClient
    @Environment(\.dismiss) private var dismiss

    public init(model: BackupModel, client: any MataCoreClient) {
        self.model = model
        self.client = client
    }

    public var body: some View {
        Form {
            if let blocked = model.needsReview {
                Section {
                    Text(BackupText.explanation)
                        .fixedSize(horizontal: false, vertical: true)
                    ForEach(blocked.findings, id: \.self) { finding in
                        Label(BackupText.finding(finding), systemImage: "exclamationmark.triangle")
                    }
                } header: {
                    Text("Held back \(BackupText.date(blocked.blockedAt) ?? "")")
                }
                Section("Collection now vs. backup") {
                    let held = model.status?.backup
                    BackupCompareRow(title: "Notes", now: blocked.snapshot.notes, backup: held?.notes)
                    BackupCompareRow(title: "Cards", now: blocked.snapshot.cards, backup: held?.cards)
                    BackupCompareRow(title: "Reviews", now: blocked.snapshot.reviews, backup: held?.reviews)
                }
                if !blocked.shrunkDecks.isEmpty {
                    Section("Decks with fewer cards") {
                        ForEach(blocked.shrunkDecks, id: \.deck) { deck in
                            LabeledContent(deck.deck, value: deck.after == 0 ? "gone (\(deck.before) cards)" : "\(deck.before) → \(deck.after) cards")
                        }
                    }
                }
                Section {
                    Button(role: .destructive) {
                        Task { await model.resolve(.upload, client: client) }
                    } label: {
                        Text("Replace Backup with This Version")
                    }
                    .accessibilityIdentifier("backup.upload")
                    Button {
                        Task { await model.resolve(.keep, client: client) }
                    } label: {
                        Text("Keep Backup as It Is")
                    }
                    .accessibilityIdentifier("backup.keep")
                } footer: {
                    Text("Keeping the backup does not change your collection. Later changes are checked again.")
                }
                .disabled(model.isResolving)
            } else {
                Section {
                    if model.supersededNotice {
                        Text("This version was already decided on, or a newer one replaced it.")
                    } else {
                        Text("Nothing waits for review.")
                    }
                }
            }
            if let problem = model.problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
        }
        .navigationTitle("Backup Review")
        .inlineNavigationTitle()
        .toolbar {
            ToolbarItem(placement: .confirmationAction) {
                Button("Done") { dismiss() }
            }
        }
        .task { await model.refresh(client) }
    }
}

struct BackupCompareRow: View {
    var title: String
    var now: Int
    var backup: Int?

    var body: some View {
        LabeledContent(title) {
            if let backup, backup != now {
                Text("\(now) (backup: \(backup))").foregroundStyle(now < backup ? .red : .primary)
            } else {
                Text("\(now)")
            }
        }
    }
}

/// User-facing wording, shared by the rows, the review and the notification.
public enum BackupText {
    static let explanation = "The server did not back up your latest collection because it would shrink the backup. If you meant to delete these, replace the backup. If not, keep it: nothing is lost while it waits."

    public static func headline(_ blocked: BlockedBackup) -> String {
        blocked.findings.first.map(finding) ?? "The latest collection would shrink the backup."
    }

    static func finding(_ finding: BackupFinding) -> String {
        switch finding {
        case .emptiesCollection:
            "Your collection is empty, but the backup is not."
        case .reviewsLost(let before, let after):
            "Review history went from \(before) to \(after) entries."
        case .notesShrank(let before, let after):
            "Notes went from \(before) to \(after)."
        case .cardsShrank(let before, let after):
            "Cards went from \(before) to \(after)."
        }
    }

    static func counts(_ c: BackupCounts) -> String {
        "\(c.notes) notes, \(c.cards) cards, \(c.reviews) reviews"
    }

    static func date(_ date: Date?) -> String? {
        date.map { $0.formatted(.relative(presentation: .named)) }
    }
}

/// Local notifications for a backup that needs review. Asked for permission only when
/// there is something to say.
public enum BackupNotifier {
    public static func notify(_ blocked: BlockedBackup) {
        #if canImport(UserNotifications)
        Task {
            let center = UNUserNotificationCenter.current()
            guard (try? await center.requestAuthorization(options: [.alert, .sound, .badge])) == true else { return }
            let content = UNMutableNotificationContent()
            content.title = "Backup needs review"
            content.body = BackupText.headline(blocked) + " Open Mata to decide."
            let request = UNNotificationRequest(identifier: "backup-review-\(blocked.snapshotID)", content: content, trigger: nil)
            try? await center.add(request)
        }
        #endif
    }
}
