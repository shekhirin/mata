import Foundation
import Testing
@testable import MataUI

@MainActor
@Suite struct BackupModelTests {
    let blocked = BlockedBackup(
        snapshotID: "abc",
        snapshot: BackupCounts(notes: 0, cards: 0, reviews: 0),
        findings: [.emptiesCollection],
        shrunkDecks: [BackupDeckShrink(deck: "Default", before: 10, after: 0)],
        blockedAt: Date(timeIntervalSince1970: 0)
    )

    func fresh() -> (FakeMataCoreClient, BackupModel, UserDefaults) {
        let suite = "backup-tests-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
        return (FakeMataCoreClient.preview(), BackupModel(defaults: defaults), defaults)
    }

    @Test func serversWithoutBackupsShowNothing() async {
        let (client, model, _) = fresh()
        await model.refresh(client)
        #expect(model.status == nil)
        #expect(model.needsReview == nil)
    }

    @Test func aHeldSnapshotNotifiesOncePerDevice() async {
        let (client, model, defaults) = fresh()
        var notified: [String] = []
        model.onReviewNeeded = { notified.append($0.snapshotID) }
        await client.setBackup(BackupStatus(phase: .needsReview(blocked), backupUser: "me", backup: BackupCounts(notes: 10, cards: 10, reviews: 40)))
        await model.refresh(client)
        await model.refresh(client)
        #expect(model.needsReview == blocked)
        #expect(notified == ["abc"])

        // A relaunch remembers it, too.
        let again = BackupModel(defaults: defaults)
        var renotified = false
        again.onReviewNeeded = { _ in renotified = true }
        await again.refresh(client)
        #expect(!renotified)
    }

    @Test func decisionsApplyToTheSnapshotShownOnly() async {
        let (client, model, _) = fresh()
        await client.setBackup(BackupStatus(phase: .needsReview(blocked), backupUser: "me"))
        await model.refresh(client)
        // Another device decided meanwhile; a newer snapshot waits.
        var newer = blocked
        newer.snapshotID = "def"
        await client.setBackup(BackupStatus(phase: .needsReview(newer), backupUser: "me"))
        await model.resolve(.upload, client: client)
        #expect(model.supersededNotice)
        #expect(model.needsReview?.snapshotID == "def", "the fresh status replaces the stale one")

        await model.resolve(.keep, client: client)
        #expect(model.status?.phase == .idle)
        #expect(!model.supersededNotice)
    }

    @Test func resetForgetsTheAccountsBackup() async {
        let (client, model, _) = fresh()
        await client.setBackup(BackupStatus(phase: .idle, backupUser: "me"))
        await model.refresh(client)
        model.reset()
        #expect(model.status == nil)
    }
}
