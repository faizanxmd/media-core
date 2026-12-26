import AppKit
import Foundation
import Observation
import Testing
@testable import MediaCore

@MainActor
struct PlayerWindowTests {
    private func player() -> PlayerModel {
        let model = PlayerModel(app: AppModel(), request: PlayRequest(itemID: "film"))
        model.outbox = ProgressOutbox(file: nil)
        model.item = Item(id: "film", type: "episode", title: "Film", intro: Span(start: 10, end: 60),
                          credits: Span(start: 900, end: 1000))
        model.next = Item(id: "second", type: "episode", title: "Second")
        model.phase = "playing"
        model.durationMs = 1_000_000
        return model
    }

    private final class Count: @unchecked Sendable { var value = 0 }

    /// How often what `read` looks at changes while `change` runs.
    private func changes(_ read: () -> Void, while change: () -> Void) -> Int {
        let count = Count()
        withObservationTracking(read) { count.value += 1 }
        change()
        return count.value
    }

    @Test func aTickOnlyTouchesWhatReadsTheClock() {
        let model = player()
        model.positionMs = 100_000
        model.updateMoments()
        let tick = {
            model.positionMs += 100
            model.clock.bufferedMs += 100
            model.updateMoments()
        }
        #expect(changes({ _ = model.clock.shownMs }, while: tick) == 1)
        #expect(changes({
            _ = (model.title, model.subtitle, model.playing, model.volume, model.hudVisible)
            _ = (model.skipIntro, model.upNextVisible, model.outageNote, model.cues.count)
        }, while: tick) == 0)
    }

    @Test func thePlaceInTheFilmBringsUpIntroAndNext() {
        let model = player()
        func at(_ seconds: Int64) { model.positionMs = seconds * 1000; model.updateMoments() }
        at(5)
        #expect(model.skipIntro == nil && !model.upNextVisible)
        at(20)
        #expect(model.skipIntro?.end == 60)
        at(60)
        #expect(model.skipIntro == nil)
        at(900)
        #expect(model.upNextVisible)
        model.clock.scrubMs = 20_000
        model.updateMoments()
        #expect(model.skipIntro == nil && !model.upNextVisible)
    }

    @Test func keysMapToCommands() {
        func command(_ code: UInt16, _ letter: String? = nil, _ mods: NSEvent.ModifierFlags = []) -> PlayerCommand? {
            PlayerCommand(keyCode: code, characters: letter, modifiers: mods)
        }
        #expect(command(49, " ") == .playPause)
        // Arrows arrive with these two flags set.
        #expect(command(123, nil, [.numericPad, .function]) == .back)
        #expect(command(124, nil, [.numericPad, .function]) == .forward)
        #expect(command(53) == .escape)
        #expect(command(3, "F", .shift) == .fullScreen)
        #expect(command(3, "f", .command) == nil)
        #expect(command(6, "z") == nil)
    }

    @Test func pictureFitsItsDisplayShape() {
        let box = CGSize(width: 1600, height: 900)
        #expect(PlayerVideoView.fit(CGSize(width: 1920, height: 1080), in: box) == CGRect(origin: .zero, size: box))
        #expect(PlayerVideoView.fit(CGSize(width: 900, height: 900), in: box)
            == CGRect(x: 350, y: 0, width: 900, height: 900))
        #expect(PlayerVideoView.fit(.zero, in: box) == CGRect(origin: .zero, size: box))
    }

    @Test func closingTheWindowEndsPlayback() {
        _ = NSApplication.shared
        let app = AppModel()
        app.players.open(PlayRequest(itemID: "film"), app: app)
        let first = app.players.model
        #expect(first != nil)
        app.players.open(PlayRequest(itemID: "film"), app: app)
        #expect(app.players.model === first)
        app.players.open(PlayRequest(itemID: "other"), app: app)
        #expect(app.players.model !== first)
        #expect(app.players.model?.request.itemID == "other")
        app.players.model?.window?.close()
        #expect(app.players.model == nil)
        #expect(!app.players.isKey)
    }
}

struct LibraryOrderTests {
    private let items = [
        Item(id: "a", type: "movie", title: "A", year: 1999, meta: Meta(rating: 7)),
        Item(id: "b", type: "movie", title: "B", year: 2020, meta: Meta(rating: 7), watch: WatchState(watched: true)),
        Item(id: "c", type: "show", title: "C", year: 2020, unseen: 0, meta: Meta(rating: 9)),
        Item(id: "d", type: "show", title: "D", unseen: 3),
    ]

    @Test func ordersKeepTitlesInOrderOnTies() {
        #expect(LibraryOrder.title.arrange(items, unwatchedOnly: false).map(\.id) == ["a", "b", "c", "d"])
        #expect(LibraryOrder.newest.arrange(items, unwatchedOnly: false).map(\.id) == ["b", "c", "a", "d"])
        #expect(LibraryOrder.rating.arrange(items, unwatchedOnly: false).map(\.id) == ["c", "a", "b", "d"])
    }

    @Test func unwatchedLeavesOutSeenFilmsAndFinishedShows() {
        #expect(LibraryOrder.title.arrange(items, unwatchedOnly: true).map(\.id) == ["a", "d"])
    }
}

/// The real window, driven with real events: nothing plays, since there is no server.
@MainActor
@Suite(.serialized)
struct PlayerWindowInputTests {
    private let app = AppModel()
    private let model: PlayerModel
    private let window: NSWindow
    private let video: PlayerVideoView

    init() throws {
        _ = NSApplication.shared
        app.players.open(PlayRequest(itemID: "film"), app: app)
        model = try #require(app.players.model)
        window = try #require(model.window)
        video = try #require(window.contentView as? PlayerVideoView)
        window.setContentSize(NSSize(width: 1280, height: 720))
        model.hudVisible = true
    }

    private func settle(_ seconds: Double = 0.3) async {
        try? await Task.sleep(for: .seconds(seconds))
    }

    /// The view a click `fromTop` points down and `x` across goes to.
    private func target(x: CGFloat, fromTop: CGFloat) -> NSView? {
        video.hitTest(video.convert(NSPoint(x: x, y: fromTop), to: video.superview))
    }

    private func mouse(_ type: NSEvent.EventType, clicks: Int = 1) -> NSEvent {
        NSEvent.mouseEvent(with: type, location: NSPoint(x: 300, y: 500), modifierFlags: [], timestamp: 0,
                           windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: clicks,
                           pressure: 1)!
    }

    @Test func controlsTakeTheirClicksAndThePictureTakesTheRest() async {
        defer { window.close() }
        model.error = nil
        await settle()
        let height = video.bounds.height, middle = video.bounds.midX
        #expect(target(x: 300, fromTop: 200) === video)
        #expect(target(x: middle, fromTop: 60) === video)
        #expect(target(x: middle, fromTop: height - 40) is PlayerControlsHost)
        model.hudVisible = false
        await settle()
        #expect(target(x: middle, fromTop: height - 40) === video)
    }

    @Test func aClickPlaysOrPausesButADoubleClickDoesNot() async {
        defer { window.close() }
        await settle(0.1)
        let playing = model.playing
        video.mouseDown(with: mouse(.leftMouseDown))
        video.mouseUp(with: mouse(.leftMouseUp))
        #expect(model.playing == playing)
        await settle(NSEvent.doubleClickInterval + 0.3)
        #expect(model.playing != playing)

        // The second click takes the first one back. (Full screen itself needs a screen.)
        model.window = nil
        video.mouseUp(with: mouse(.leftMouseUp))
        video.mouseUp(with: mouse(.leftMouseUp, clicks: 2))
        await settle(NSEvent.doubleClickInterval + 0.3)
        #expect(model.playing != playing)
    }

    @Test func windowButtonsFollowTheControlsExceptInFullScreen() async throws {
        defer { window.close() }
        let titleBar = try #require(window.standardWindowButton(.closeButton)?.superview)
        model.hudVisible = false
        await settle(0.6)
        #expect(titleBar.alphaValue == 0)
        // Out of sight, ⌘W still closes the window.
        #expect(window.validateMenuItem(NSMenuItem(title: "Close", action: #selector(NSWindow.performClose(_:)),
                                                   keyEquivalent: "w")))
        window.delegate?.windowDidEnterFullScreen?(Notification(name: NSWindow.didEnterFullScreenNotification))
        #expect(model.isFullScreen)
        await settle(0.6)
        #expect(titleBar.alphaValue == 1)
        window.delegate?.windowDidExitFullScreen?(Notification(name: NSWindow.didExitFullScreenNotification))
        #expect(!model.isFullScreen)
    }

    @Test func plainKeysReachThePlayerFromTheControlsToo() async throws {
        defer { window.close() }
        let controls = try #require(video.subviews.first)
        window.makeFirstResponder(controls)
        let key = try #require(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: window.windowNumber,
            context: nil, characters: "m", charactersIgnoringModifiers: "m", isARepeat: false, keyCode: 46))
        window.firstResponder?.keyDown(with: key)
        #expect(model.muted)
    }

    @Test func floatingStaysAboveExceptInFullScreen() async throws {
        defer { window.close() }
        #expect(window.level == .normal)
        #expect(window.collectionBehavior.isSuperset(of: [.fullScreenPrimary, .managed]))
        model.perform(.floatOnTop)
        await settle(0.1)
        #expect(model.isFloatingOnTop && window.level == .floating)

        let delegate = try #require(window.delegate)
        delegate.windowWillEnterFullScreen?(Notification(name: NSWindow.willEnterFullScreenNotification))
        #expect(window.level == .normal)
        delegate.windowDidEnterFullScreen?(Notification(name: NSWindow.didEnterFullScreenNotification))
        model.perform(.floatOnTop)
        await settle(0.1)
        #expect(model.isFloatingOnTop && window.level == .normal)
        delegate.windowDidExitFullScreen?(Notification(name: NSWindow.didExitFullScreenNotification))
        await settle(0.1)
        #expect(window.level == .floating)
        model.perform(.floatOnTop)
        await settle(0.1)
        #expect(!model.isFloatingOnTop && window.level == .normal)
    }

    /// A trackpad's scroll event: how far, and where in the swipe.
    private func swipe(x: Int32 = 0, y: Int32 = 0, _ phase: CGScrollPhase? = nil,
                       momentum: CGMomentumScrollPhase = .none) throws -> NSEvent {
        let event = try #require(CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2,
                                         wheel1: y, wheel2: x, wheel3: 0))
        event.setIntegerValueField(.scrollWheelEventIsContinuous, value: 1)
        event.setIntegerValueField(.scrollWheelEventScrollPhase, value: Int64(phase?.rawValue ?? 0))
        event.setIntegerValueField(.scrollWheelEventMomentumPhase, value: Int64(momentum.rawValue))
        return try #require(NSEvent(cgEvent: event))
    }

    @Test func swipingSeeksAndChangesTheVolume() async throws {
        defer { window.close() }
        let saved = UserDefaults.standard.object(forKey: "volume")
        defer { UserDefaults.standard.set(saved, forKey: "volume") }
        await settle(0.1)
        let controls = try #require(video.subviews.first)
        model.durationMs = 1_000_000
        model.positionMs = 500_000

        // The controls came up under the pointer: they pass on what they don't use.
        video.scrollWheel(with: try swipe(x: 10, .began))
        let there = try #require(model.clock.scrubMs)
        #expect(abs(there - 500_000) == 1000)
        controls.scrollWheel(with: try swipe(x: 10, .changed))
        #expect(model.clock.scrubMs == 500_000 + (there - 500_000) * 2)
        video.scrollWheel(with: try swipe(.ended))
        #expect(model.clock.scrubMs == nil)
        let landed = model.positionMs
        video.scrollWheel(with: try swipe(x: 90, momentum: .continuous))
        #expect(model.clock.scrubMs == nil && model.positionMs == landed)

        model.setVolume(0.5)
        video.scrollWheel(with: try swipe(y: 20, .began))
        video.scrollWheel(with: try swipe(.ended))
        #expect(abs(abs(model.volume - 0.5) - 0.05) < 0.001)

        // Not while a list is open, and a swipe going on ends there.
        video.scrollWheel(with: try swipe(x: 10, .began))
        #expect(model.clock.scrubMs != nil)
        model.showCopies = true
        let volume = model.volume
        video.scrollWheel(with: try swipe(x: 10, .changed))
        #expect(model.clock.scrubMs == nil)
        video.scrollWheel(with: try swipe(y: 20, .began))
        #expect(model.volume == volume)
        model.showCopies = false
    }
}
