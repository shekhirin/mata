import UIKit

/// Lets a user-started job outlive the app leaving the foreground. iOS suspends a
/// backgrounded app within seconds, and suspension tears down its sockets: an in-flight
/// sync then fails with "The network connection was lost". A background task buys the
/// OS's remaining background time (about 30 s); when even that runs out, `onExpiry` runs
/// just before suspension so the job can be resumed once the app is active again.
@MainActor
struct BackgroundExecution {
    /// Ends the grant; safe to call more than once.
    typealias Release = @MainActor () -> Void

    var begin: @MainActor (_ name: String, _ onExpiry: @escaping @MainActor () -> Void) -> Release
    var isActive: @MainActor () -> Bool

    /// No OS involvement: the app is always considered active and never expires.
    static let foregroundOnly = BackgroundExecution(begin: { _, _ in {} }, isActive: { true })

    static let application = BackgroundExecution(
        begin: { name, onExpiry in
            let grant = Grant()
            grant.id = UIApplication.shared.beginBackgroundTask(withName: name) {
                // The OS requires the task to end inside this handler or it kills the app.
                MainActor.assumeIsolated {
                    onExpiry()
                    grant.end()
                }
            }
            return { grant.end() }
        },
        isActive: { UIApplication.shared.applicationState == .active }
    )

    @MainActor
    private final class Grant {
        var id: UIBackgroundTaskIdentifier = .invalid

        func end() {
            guard id != .invalid else { return }
            UIApplication.shared.endBackgroundTask(id)
            id = .invalid
        }
    }
}
