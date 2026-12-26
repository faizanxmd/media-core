import AppKit
import Observation
import SwiftUI

/// The player's window: black to its edges, the picture underneath, the SwiftUI controls on top.
/// macOS draws its close, minimize and full screen buttons; they come and go with the controls.
@MainActor
final class PlayerWindowController: NSWindowController, NSWindowDelegate {
    var onKeyChange: ((Bool) -> Void)?
    var onClose: (() -> Void)?
    private let model: PlayerModel
    private let video: PlayerVideoView

    init(model: PlayerModel, app: AppModel) {
        self.model = model
        video = PlayerVideoView(model: model)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1280, height: 720),
                              styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
                              backing: .buffered, defer: false)
        super.init(window: window)

        window.delegate = self
        window.isReleasedWhenClosed = false
        window.isRestorable = false
        window.tabbingMode = .disallowed
        window.backgroundColor = .black
        window.titlebarAppearsTransparent = true
        window.titleVisibility = .hidden
        window.titlebarSeparatorStyle = .none
        window.isMovableByWindowBackground = true
        // Managed: Mission Control keeps showing it while it floats.
        window.collectionBehavior.formUnion([.fullScreenPrimary, .managed])
        window.contentMinSize = NSSize(width: 640, height: 360)

        let controls = PlayerControlsHost(model: model, app: app)
        controls.frame = video.bounds
        controls.autoresizingMask = [.width, .height]
        video.addSubview(controls)
        window.contentView = video
        window.initialFirstResponder = video
        window.setContentSize(NSSize(width: 1280, height: 720))
        window.center()
        window.setFrameAutosaveName("Player")
        model.window = window

        follow { $0.showTitle() }
        follow { $0.showShape() }
        follow { $0.showChrome() }
        follow { $0.showLevel() }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("not from a nib") }

    /// Runs `update` now, and again whenever something it read from the model changes.
    private func follow(_ update: @escaping @MainActor (PlayerWindowController) -> Void) {
        withObservationTracking {
            update(self)
        } onChange: { [weak self] in
            Task { @MainActor in self?.follow(update) }
        }
    }

    private func showTitle() { window?.title = model.title }

    private func showShape() { video.shape = model.anamorphic ? model.videoSize : nil }

    private func showLevel() {
        window?.level = model.isFloatingOnTop && !model.isFullScreen ? .floating : .normal
    }

    private func showChrome() {
        guard let window else { return }
        let shown = model.hudVisible
        // In full screen macOS slides its own title bar in and out, buttons and all.
        let alpha: CGFloat = shown || model.isFullScreen ? 1 : 0
        NSAnimationContext.runAnimationGroup { context in
            context.duration = 0.25
            // The title bar around the buttons fades, not the buttons: with those at 0, macOS
            // also turns Close (⌘W) and Minimize (⌘M) off.
            window.standardWindowButton(.closeButton)?.superview?.animator().alphaValue = alpha
        }
        if !shown, window.isKeyWindow, window.frame.contains(NSEvent.mouseLocation) {
            NSCursor.setHiddenUntilMouseMoves(true)
        }
    }

    // ---- the window ----

    /// macOS makes the full screen space around an ordinary window.
    func windowWillEnterFullScreen(_ notification: Notification) { window?.level = .normal }
    func windowDidFailToEnterFullScreen(_ window: NSWindow) { showLevel() }
    func windowDidEnterFullScreen(_ notification: Notification) { model.isFullScreen = true }
    func windowDidExitFullScreen(_ notification: Notification) { model.isFullScreen = false }
    func windowDidBecomeKey(_ notification: Notification) { onKeyChange?(true) }
    func windowDidResignKey(_ notification: Notification) { onKeyChange?(false) }

    func windowWillClose(_ notification: Notification) {
        NSCursor.setHiddenUntilMouseMoves(false)
        // The next player window takes the saved place over.
        window?.setFrameAutosaveName("")
        model.close()
        onClose?()
    }
}
