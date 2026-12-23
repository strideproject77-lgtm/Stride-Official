import SwiftUI
import UIKit

/// Reports an upward swipe that starts at the bottom screen edge.
///
/// Combined with `defersSystemGestures(on: .bottom)`, the first swipe from the bottom edge is delivered to
/// Stride (iOS reveals its real home indicator) instead of immediately going Home. The recognizer is
/// attached to the window and never intercepts game touches (`cancelsTouchesInView = false`).
struct StrideBottomEdgeSwipe: UIViewRepresentable {
    /// `distance` and `velocity` are positive for upward movement (points and points/second).
    let onSwipeUp: (_ distance: CGFloat, _ velocity: CGFloat) -> Void

    func makeUIView(context: Context) -> EdgeHostView {
        let view = EdgeHostView()
        view.onSwipeUp = onSwipeUp
        return view
    }

    func updateUIView(_ uiView: EdgeHostView, context: Context) {
        uiView.onSwipeUp = onSwipeUp
    }

    final class EdgeHostView: UIView {
        var onSwipeUp: ((CGFloat, CGFloat) -> Void)?
        private var recognizer: UIScreenEdgePanGestureRecognizer?
        private weak var attachedWindow: UIWindow?

        override init(frame: CGRect) {
            super.init(frame: frame)
            isUserInteractionEnabled = false
            backgroundColor = .clear
        }

        required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

        override func didMoveToWindow() {
            super.didMoveToWindow()
            detach()
            guard let window else { return }
            let pan = UIScreenEdgePanGestureRecognizer(target: self, action: #selector(handle(_:)))
            pan.edges = .bottom
            pan.cancelsTouchesInView = false
            pan.delaysTouchesBegan = false
            pan.delaysTouchesEnded = false
            window.addGestureRecognizer(pan)
            recognizer = pan
            attachedWindow = window
        }

        override func removeFromSuperview() {
            detach()
            super.removeFromSuperview()
        }

        private func detach() {
            if let recognizer, let attachedWindow { attachedWindow.removeGestureRecognizer(recognizer) }
            recognizer = nil
            attachedWindow = nil
        }

        @objc private func handle(_ gesture: UIScreenEdgePanGestureRecognizer) {
            guard gesture.state == .ended, let window = attachedWindow else { return }
            let translation = gesture.translation(in: window)
            let velocity = gesture.velocity(in: window)
            onSwipeUp?(max(0, -translation.y), max(0, -velocity.y))
        }
    }
}
