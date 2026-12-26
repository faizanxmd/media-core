import AppKit
import AVFoundation

/// The picture, and the window's keys, clicks and pointer. The controls sit on top as a subview,
/// so a key they don't use comes here too.
final class PlayerVideoView: NSView {
    /// The picture's display size when its pixels aren't square: the layer is stretched to that
    /// shape, so the picture is widened even when the stream doesn't flag its pixel aspect. Nil
    /// for square pixels, where the layer's own aspect fit honours any ratio in the stream.
    var shape: CGSize? {
        didSet { if shape != oldValue { needsLayout = true } }
    }

    private let model: PlayerModel
    private let picture: AVSampleBufferDisplayLayer
    private var tracking: NSTrackingArea?
    private var lastPointer = NSEvent.mouseLocation
    private var dragged = false
    /// A click waiting to see whether it becomes a double click.
    private var pendingClick: DispatchWorkItem?
    private var scroll = ScrollGesture()
    /// Where the film was when the sideways swipe going on began.
    private var swipeFrom: Int64?

    init(model: PlayerModel) {
        self.model = model
        picture = model.rustPlayer.displayLayer
        super.init(frame: NSRect(x: 0, y: 0, width: 1280, height: 720))
        wantsLayer = true
        layer?.backgroundColor = .black
        layer?.addSublayer(picture)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("not from a nib") }

    override var isFlipped: Bool { true }
    override var isOpaque: Bool { true }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        if let shape {
            picture.videoGravity = .resize
            picture.frame = Self.fit(shape, in: bounds.size)
        } else {
            picture.videoGravity = .resizeAspect
            picture.frame = bounds
        }
        CATransaction.commit()
    }

    /// The largest rect of `size`'s shape in the middle of `box`.
    nonisolated static func fit(_ size: CGSize, in box: CGSize) -> CGRect {
        guard size.width > 0, size.height > 0, box.width > 0, box.height > 0 else {
            return CGRect(origin: .zero, size: box)
        }
        let scale = min(box.width / size.width, box.height / size.height)
        let fitted = CGSize(width: size.width * scale, height: size.height * scale)
        return CGRect(x: (box.width - fitted.width) / 2, y: (box.height - fitted.height) / 2,
                      width: fitted.width, height: fitted.height)
    }

    // ---- keys ----

    override var acceptsFirstResponder: Bool { true }

    override func keyDown(with event: NSEvent) {
        guard let command = PlayerCommand(keyCode: event.keyCode, characters: event.charactersIgnoringModifiers,
                                          modifiers: event.modifierFlags) else {
            super.keyDown(with: event)
            return
        }
        if !event.isARepeat || command.repeats { model.perform(command) }
    }

    // ---- clicks ----

    /// Dragging the picture moves the window from `mouseDragged`, where it can be told from a click.
    override var mouseDownCanMoveWindow: Bool { false }

    override func mouseDown(with event: NSEvent) {
        dragged = false
        window?.makeFirstResponder(self)
    }

    override func mouseDragged(with event: NSEvent) {
        guard !dragged else { return }
        dragged = true
        if !model.isFullScreen { window?.performDrag(with: event) }
    }

    override func mouseUp(with event: NSEvent) {
        guard !dragged else { return }
        pendingClick?.cancel()
        pendingClick = nil
        if event.clickCount == 2 {
            model.toggleFullScreen()
        } else if event.clickCount == 1 {
            let click = DispatchWorkItem { [weak self] in
                self?.pendingClick = nil
                self?.model.togglePlay()
            }
            pendingClick = click
            DispatchQueue.main.asyncAfter(deadline: .now() + NSEvent.doubleClickInterval, execute: click)
        }
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        super.viewWillMove(toWindow: newWindow)
        pendingClick?.cancel()
        pendingClick = nil
    }

    // ---- scrolling ----

    /// Also gets what the controls on top don't use, so a swipe goes on when they come up under it.
    override func scrollWheel(with event: NSEvent) {
        guard !model.showsList, !isOverScrollView(event) else {
            scroll = ScrollGesture()
            endSwipe()
            return
        }
        switch scroll.take(ScrollGesture.Step(event)) {
        case .none: break
        case .volume(let change): model.setVolume(model.volume + change)
        case .seek(let ms):
            guard model.durationMs > 0 else { return }
            let from = swipeFrom ?? model.positionMs
            swipeFrom = from
            model.scrub(toMs: from + ms)
        case .endSeek: endSwipe()
        }
    }

    private func endSwipe() {
        guard swipeFrom != nil else { return }
        swipeFrom = nil
        model.endScrub()
    }

    private func isOverScrollView(_ event: NSEvent) -> Bool {
        guard let superview else { return false }
        var view = hitTest(superview.convert(event.locationInWindow, from: nil))
        while let v = view, v !== self {
            if v is NSScrollView { return true }
            view = v.superview
        }
        return false
    }

    // ---- the pointer ----

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let tracking { removeTrackingArea(tracking) }
        let area = NSTrackingArea(rect: .zero, options: [.mouseMoved, .activeInActiveApp, .inVisibleRect], owner: self)
        addTrackingArea(area)
        tracking = area
    }

    override func mouseMoved(with event: NSEvent) {
        // macOS also reports a "move" when only the window under a still pointer changed.
        let now = NSEvent.mouseLocation
        guard now != lastPointer else { return }
        lastPointer = now
        model.poke()
    }
}
