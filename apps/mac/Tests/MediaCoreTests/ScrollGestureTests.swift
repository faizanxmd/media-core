import AppKit
import Testing
@testable import MediaCore

struct ScrollGestureTests {
    private typealias Step = ScrollGesture.Step

    @Test func aSidewaysSwipeSeeksOnceAndLeavesTheCoastingOut() {
        var g = ScrollGesture()
        #expect(g.take(Step(phase: .mayBegin)) == .none)
        #expect(g.take(Step(right: 2, phase: .began)) == .none)
        #expect(g.take(Step(right: 8, up: 1, phase: .changed)) == .seek(1000))
        // Up and down no longer matter, and going back does.
        #expect(g.take(Step(right: 10, up: 40, phase: .changed)) == .seek(2000))
        #expect(g.take(Step(right: -30, phase: .changed)) == .seek(-1000))
        #expect(g.take(Step(phase: .ended)) == .endSeek)
        #expect(g.take(Step(right: 50, momentum: .began)) == .none)
        #expect(g.take(Step(right: 50, momentum: .changed)) == .none)
        #expect(g.take(Step(momentum: .ended)) == .none)
    }

    @Test func anUpwardSwipeIsLouderAndNeverSeeks() {
        var g = ScrollGesture()
        #expect(g.take(Step(up: 10, phase: .began)) == .volume(10 * ScrollGesture.volumePerPoint))
        #expect(g.take(Step(right: 80, up: -20, phase: .changed)) == .volume(-20 * ScrollGesture.volumePerPoint))
        #expect(g.take(Step(phase: .cancelled)) == .none)
        #expect(g.take(Step(up: 50, momentum: .changed)) == .none)
    }

    @Test func theRestOfASwipeBegunElsewhereDoesNothing() {
        var g = ScrollGesture()
        #expect(g.take(Step(right: 90, phase: .changed)) == .none)
        #expect(g.take(Step(phase: .ended)) == .none)
    }

    @Test func aWheelOnlyChangesTheVolumeInModestSteps() {
        var g = ScrollGesture()
        #expect(g.take(Step(up: 0.1, precise: false)) == .volume(ScrollGesture.volumePerLine))
        #expect(g.take(Step(up: -40, precise: false)) == .volume(-3 * ScrollGesture.volumePerLine))
        #expect(g.take(Step(right: 5, precise: false)) == .none)
    }
}
