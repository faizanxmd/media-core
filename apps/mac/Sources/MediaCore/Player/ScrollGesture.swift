import AppKit

/// Turns scrolling over the picture into volume (up and down) or a seek (sideways). A swipe keeps
/// the direction it began in, and what macOS adds after the fingers lift is left out.
struct ScrollGesture {
    /// One scroll event, by where the fingers went, whichever way the Mac scrolls its pages.
    struct Step {
        var right: CGFloat = 0
        var up: CGFloat = 0
        /// Measured in points (a trackpad), not in a wheel's lines.
        var precise = true
        var phase: NSEvent.Phase = []
        var momentum: NSEvent.Phase = []
    }

    enum Action: Equatable {
        case none
        /// Louder or quieter by this much.
        case volume(Float)
        /// This far (ms) from where the swipe began.
        case seek(Int64)
        case endSeek
    }

    private enum Axis { case volume, seek }

    /// How far fingers go before it is clear which way.
    static let threshold: CGFloat = 6
    static let volumePerPoint: Float = 0.0025
    static let volumePerLine: Float = 0.03
    static let msPerPoint: CGFloat = 100

    private var active = false
    private var axis: Axis?
    private var travel = CGSize.zero

    mutating func take(_ step: Step) -> Action {
        guard step.momentum.isEmpty else { return .none }
        if step.phase.isEmpty { return Self.wheel(step) }
        if !step.phase.isDisjoint(with: [.ended, .cancelled]) {
            let seeking = axis == .seek
            self = ScrollGesture()
            return seeking ? .endSeek : .none
        }
        if !step.phase.isDisjoint(with: [.mayBegin, .began]) {
            self = ScrollGesture()
            active = true
        }
        // The rest of a swipe whose beginning went elsewhere.
        guard active else { return .none }

        travel.width += step.right
        travel.height += step.up
        if axis == nil, max(abs(travel.width), abs(travel.height)) >= Self.threshold {
            axis = abs(travel.width) > abs(travel.height) ? .seek : .volume
        }
        switch axis {
        case .volume: return step.up == 0 ? .none : .volume(Float(step.up) * Self.volumePerPoint)
        case .seek: return .seek(Int64(travel.width * Self.msPerPoint))
        case nil: return .none
        }
    }

    /// A mouse wheel has no beginning or end: volume only. A slow notch says next to nothing and
    /// a fast one a lot, so both are kept within reason.
    private static func wheel(_ step: Step) -> Action {
        guard step.up != 0 else { return .none }
        if step.precise { return .volume(Float(step.up) * volumePerPoint) }
        let lines = min(3, max(1, abs(step.up)))
        return .volume(Float(step.up < 0 ? -lines : lines) * volumePerLine)
    }
}

extension ScrollGesture.Step {
    /// With natural scrolling the page follows the fingers; without it, it goes against them.
    init(_ event: NSEvent) {
        let natural = event.isDirectionInvertedFromDevice
        right = natural ? event.scrollingDeltaX : -event.scrollingDeltaX
        up = natural ? -event.scrollingDeltaY : event.scrollingDeltaY
        precise = event.hasPreciseScrollingDeltas
        phase = event.phase
        momentum = event.momentumPhase
    }
}
