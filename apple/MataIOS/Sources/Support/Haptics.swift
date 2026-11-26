import MataUI
import UIKit

/// iOS haptics for the study screen: a light tap for passing answers, a warning
/// pattern for Again, and a soft tap for undo, so the result is felt without looking.
@MainActor
final class StudyHaptics: StudyFeedback {
    private let impact = UIImpactFeedbackGenerator(style: .light)
    private let soft = UIImpactFeedbackGenerator(style: .soft)
    private let notification = UINotificationFeedbackGenerator()

    func didAnswer(_ rating: Rating) {
        switch rating {
        case .again: notification.notificationOccurred(.warning)
        case .hard: impact.impactOccurred(intensity: 0.5)
        case .good: impact.impactOccurred()
        case .easy: impact.impactOccurred(intensity: 1.0)
        }
    }

    func didUndo() {
        soft.impactOccurred()
    }
}
