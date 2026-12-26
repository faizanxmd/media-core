import AppKit
import Observation

/// Opens, replaces and forgets the one player window.
@MainActor
@Observable
final class PlayerCoordinator {
    /// The film on screen, for the Playback menu; nil with no player window.
    private(set) var model: PlayerModel?
    /// Whether the player window has the keyboard: the menu's plain keys (Space, F, …) only
    /// work then, so they never take letters typed in the library's search field.
    private(set) var isKey = false
    @ObservationIgnored private var controller: PlayerWindowController?
    @ObservationIgnored private var quitting: NSObjectProtocol?

    /// Plays `request`. The film already open just comes forward; another one takes its place.
    func open(_ request: PlayRequest, app: AppModel) {
        if let controller, let model, model.error == nil, request.startMs == nil,
           model.request.itemID == request.itemID {
            controller.window?.makeKeyAndOrderFront(nil)
            return
        }
        controller?.close()

        let model = PlayerModel(app: app, request: request)
        let controller = PlayerWindowController(model: model, app: app)
        controller.onKeyChange = { [weak self, weak controller] key in
            guard let self, self.controller === controller else { return }
            self.isKey = key
        }
        controller.onClose = { [weak self, weak controller] in
            guard let self, self.controller === controller else { return }
            self.controller = nil
            self.model = nil
            self.isKey = false
        }
        self.controller = controller
        self.model = model
        closeOnQuit()
        controller.showWindow(nil)
        Task { await model.start() }
    }

    /// Quitting doesn't close windows: the last progress report still has to be written.
    private func closeOnQuit() {
        guard quitting == nil else { return }
        quitting = NotificationCenter.default.addObserver(
            forName: NSApplication.willTerminateNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.model?.close() }
        }
    }
}
