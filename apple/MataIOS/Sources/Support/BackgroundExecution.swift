import BackgroundTasks
import MataUI
import UIKit

/// Lets a user-started job outlive the app leaving the foreground. iOS suspends a
/// backgrounded app within seconds, and suspension tears down its sockets: an in-flight
/// sync then fails with "The network connection was lost".
///
/// On iOS 26+ the job runs as a `BGContinuedProcessingTask`, which keeps the app running
/// with a system progress UI for as long as the job reports progress. Where that is
/// unavailable or the system declines it, a UIKit background task buys the OS's remaining
/// background time (about 30 s). Either way `onExpiry` runs just before the app would be
/// suspended so the job can be resumed once the app is active again. Automatic jobs get
/// only the UIKit task: continued processing is for work the user started and watches.
@MainActor
struct BackgroundExecution {
    var begin: @MainActor (_ title: String, _ trigger: SyncTrigger, _ onExpiry: @escaping @MainActor () -> Void) -> Lease
    var isActive: @MainActor () -> Bool

    /// Held for the job's lifetime.
    @MainActor
    struct Lease {
        /// Shows the job's state: `completed` of `total` units, `total` > 0.
        var report: @MainActor (_ subtitle: String, _ completed: Int64, _ total: Int64) -> Void
        /// Ends the grant; safe to call more than once.
        var end: @MainActor (_ succeeded: Bool) -> Void
    }

    /// No OS involvement: the app is always considered active and never expires.
    static let foregroundOnly = BackgroundExecution(
        begin: { _, _, _ in Lease(report: { _, _, _ in }, end: { _ in }) },
        isActive: { true }
    )

    static let application = BackgroundExecution(
        begin: { title, trigger, onExpiry in
            let grant = Grant(onExpiry: onExpiry)
            grant.start(title: title, trigger: trigger)
            return Lease(
                report: { subtitle, completed, total in grant.report(subtitle: subtitle, completed: completed, total: total) },
                end: { succeeded in grant.end(succeeded: succeeded) }
            )
        },
        isActive: { UIApplication.shared.applicationState == .active }
    )

    /// Prefix of the identifiers in `BGTaskSchedulerPermittedIdentifiers` (`<prefix>*`).
    nonisolated static let continuedTaskPrefix = "com.shekhirin.mata.sync."
}

/// One job's hold on background time. The UIKit background task covers the job from the
/// start, before the continued task's launch handler runs (or when it never does), and
/// stays as a fallback; only the grant that actually keeps the app alive may expire the job.
@MainActor
private final class Grant {
    private enum Continued {
        case unavailable
        case pending(title: String)
        /// `AnyObject` because the task type exists only on iOS 26+.
        case running(AnyObject)
        case ended
    }

    private struct Snapshot {
        var subtitle: String
        var completed: Int64
        var total: Int64
    }

    private let onExpiry: @MainActor () -> Void
    private var uiTask: UIBackgroundTaskIdentifier = .invalid
    private var continued: Continued = .unavailable
    private var latest: Snapshot?
    private var expired = false

    init(onExpiry: @escaping @MainActor () -> Void) {
        self.onExpiry = onExpiry
    }

    func start(title: String, trigger: SyncTrigger) {
        uiTask = UIApplication.shared.beginBackgroundTask(withName: title) { [weak self] in
            // The OS requires the task to end inside this handler or it kills the app.
            MainActor.assumeIsolated { self?.uiTaskExpired() }
        }
        if #available(iOS 26.0, *), trigger == .user {
            startContinued(title: title)
        }
    }

    @available(iOS 26.0, *)
    private func startContinued(title: String) {
        // Registration is once per identifier for the process's lifetime (a second one
        // kills the app), so every job gets a fresh identifier.
        let identifier = BackgroundExecution.continuedTaskPrefix + UUID().uuidString
        let registered = BGTaskScheduler.shared.register(forTaskWithIdentifier: identifier, using: .main) { [weak self] task in
            MainActor.assumeIsolated {
                guard let task = task as? BGContinuedProcessingTask else {
                    task.setTaskCompleted(success: false)
                    return
                }
                guard let self else {
                    task.setTaskCompleted(success: false)
                    return
                }
                self.continuedStarted(task)
            }
        }
        guard registered else { return }
        // The subtitle follows the job's first report.
        let request = BGContinuedProcessingTaskRequest(identifier: identifier, title: title, subtitle: "")
        // A queued request would start after the user may have left the app; the UIKit
        // task already covers this job, so it is the fallback rather than waiting.
        request.strategy = .fail
        do {
            try BGTaskScheduler.shared.submit(request)
            continued = .pending(title: title)
        } catch {
            continued = .unavailable
        }
    }

    @available(iOS 26.0, *)
    private func continuedStarted(_ task: BGContinuedProcessingTask) {
        guard case .pending(let title) = continued else {
            // The job finished before the system launched the task.
            task.setTaskCompleted(success: true)
            return
        }
        continued = .running(task)
        task.expirationHandler = { [weak self] in
            // Runs on an arbitrary queue; the scheduler wants completion promptly, before
            // the hop to the main actor that updates the job's state.
            task.setTaskCompleted(success: false)
            DispatchQueue.main.async { MainActor.assumeIsolated { self?.continuedExpired() } }
        }
        if let latest {
            apply(latest, to: task, title: title)
        }
    }

    func report(subtitle: String, completed: Int64, total: Int64) {
        let snapshot = Snapshot(subtitle: subtitle, completed: completed, total: total)
        latest = snapshot
        if #available(iOS 26.0, *), let task = runningTask {
            apply(snapshot, to: task, title: task.title)
        }
    }

    @available(iOS 26.0, *)
    private var runningTask: BGContinuedProcessingTask? {
        guard case .running(let object) = continued else { return nil }
        return object as? BGContinuedProcessingTask
    }

    @available(iOS 26.0, *)
    private func apply(_ snapshot: Snapshot, to task: BGContinuedProcessingTask, title: String) {
        task.progress.totalUnitCount = snapshot.total
        task.progress.completedUnitCount = snapshot.completed
        task.updateTitle(title, subtitle: snapshot.subtitle)
    }

    private func uiTaskExpired() {
        endUITask()
        // A running continued task keeps the app alive past the UIKit allowance.
        if case .running = continued { return }
        expire()
    }

    /// The task already reported completion from its expiration handler.
    private func continuedExpired() {
        guard case .running = continued else { return }
        continued = .ended
        expire()
    }

    private func expire() {
        guard !expired else { return }
        expired = true
        onExpiry()
    }

    func end(succeeded: Bool) {
        finishContinued(succeeded: succeeded)
        endUITask()
    }

    private func finishContinued(succeeded: Bool) {
        if #available(iOS 26.0, *), let task = runningTask {
            task.setTaskCompleted(success: succeeded)
        }
        continued = .ended
    }

    private func endUITask() {
        guard uiTask != .invalid else { return }
        UIApplication.shared.endBackgroundTask(uiTask)
        uiTask = .invalid
    }
}
