import AppKit
import CCorePlayer
import Foundation
import Observation

/// One player window: the film, its state for the HUD, and what it reports to the server.
/// What changes with every tick lives in `clock`; everything here changes only now and then, so
/// a view reading it isn't drawn again while the film simply plays.
@MainActor
@Observable
final class PlayerModel: RustPlayerDelegate {
    let clock = PlaybackClock()
    var item: Item?
    var next: Item?
    var phase = "opening"
    var playing = false
    var audioTracks: [TrackInfo] = []
    var textTracks: [TrackInfo] = []
    var audioID: Int32?
    var textID: Int32?
    var cues: [CuePiece] = []
    /// The picture's display shape: coded size with its pixel aspect applied (16:9 until the
    /// Rust player says).
    var videoSize = CGSize(width: 16, height: 9)
    /// True once the Rust player has said the picture's size, so the layer can be shaped to it.
    var videoSizeKnown = false
    /// The pixel aspect the Rust player reported (1: square pixels).
    var pixelAspect: Double = 1
    /// Non-square pixels the stream may not flag itself: the layer is stretched to `videoSize`.
    var anamorphic: Bool { videoSizeKnown && abs(pixelAspect - 1) > 0.01 }
    var error: String?
    var networkTrouble = false
    /// The server is there but waits for the film itself.
    var filmLate = false
    /// The film needs more than the network to this Mac brings: it waits now and then.
    var tooHeavy = false
    /// TorBox doesn't answer the server, but up to here (ms) the server has the film.
    var savedUntilMs: Int64?
    var volume: Float = 1
    var muted = false
    var hudVisible = true
    var showAudio = false
    var showSubtitles = false
    var showCopies = false
    /// The same title in other qualities and cuts, this one among them.
    private(set) var copies: [Item] = []
    /// Which of `copies` is playing (the server may know the film by another id too).
    private(set) var copyID: String?
    var copyError: String?
    var showStats = false
    var stats = ""
    var upNextCountdown: Int?
    /// The intro, while it can be skipped.
    private(set) var skipIntro: Span?
    /// The next episode shows once the credits start (or in the last 30 s).
    private(set) var upNextVisible = false
    private(set) var outageNote: String?
    /// Kept by the window, however full screen was entered or left.
    var isFullScreen = false
    /// Above other apps' windows; in full screen it waits until the window is back.
    var isFloatingOnTop = false
    var nextError: String?
    @ObservationIgnored private var nextTask: Task<Void, Never>?
    @ObservationIgnored private var copiesTask: Task<Void, Never>?
    @ObservationIgnored private var switchTask: Task<Void, Never>?
    var thumbsReady = false

    let app: AppModel
    let profileID: String
    private let progressAPI: APIClient?
    private let progressSession = UUID().uuidString
    @ObservationIgnored private var progressSequence: Int64 = 0
    @ObservationIgnored private var lastFinal: PendingProgress?
    /// Where final reports wait for the server (replaced in tests).
    @ObservationIgnored var outbox = ProgressOutbox.shared
    @ObservationIgnored var hoveringTimeline = false
    @ObservationIgnored private(set) var request: PlayRequest
    @ObservationIgnored private(set) var rustPlayer: RustPlayer!
    @ObservationIgnored weak var window: NSWindow?
    @ObservationIgnored private var thumbStrip: ThumbStrip?
    @ObservationIgnored private var thumbTask: Task<Void, Never>?

    @ObservationIgnored private var ticker: Timer?
    @ObservationIgnored private var lastReport = Date.distantPast
    @ObservationIgnored private var lastActivity = Date()
    @ObservationIgnored private var upNextTimer: Timer?
    @ObservationIgnored private var activity: NSObjectProtocol?
    @ObservationIgnored private var closed = false
    private let nowPlaying = NowPlaying()

    init(app: AppModel, request: PlayRequest) {
        self.app = app
        self.profileID = app.profileID
        self.progressAPI = app.api
        self.request = request
        rustPlayer = RustPlayer(delegate: self)
        volume = Float(UserDefaults.standard.object(forKey: "volume") as? Double ?? 1)
    }

    var title: String {
        guard let item else { return "Media Core" }
        if item.isEpisode { return "\(item.show ?? item.title) · \(item.episodeCode)" }
        return item.displayTitle
    }

    var subtitle: String? {
        guard let item, item.isEpisode else { return nil }
        return item.title
    }

    var positionMs: Int64 {
        get { clock.positionMs }
        set { clock.positionMs = newValue }
    }
    var durationMs: Int64 {
        get { clock.durationMs }
        set { clock.durationMs = newValue }
    }

    /// Works out what the place in the film brings up (Skip Intro, Up Next, how much is saved),
    /// and says so only when it is different from before.
    func updateMoments() {
        let seconds = Double(clock.positionMs) / 1000
        let scrubbing = clock.scrubMs != nil

        var intro: Span?
        if let s = item?.intro, !scrubbing, seconds >= s.start, seconds < s.end - 1 { intro = s }
        show(\.skipIntro, intro)

        var upNext = false
        if next != nil, clock.durationMs > 0, !scrubbing {
            upNext = item?.credits.map { seconds >= $0.start } == true
                || clock.durationMs - clock.positionMs < 30_000 || phase == "ended"
        }
        show(\.upNextVisible, upNext)

        show(\.outageNote, savedUntilMs.map { until in
            let left = (until - clock.positionMs) / 1000
            if left <= 0 { return "TorBox isn't answering" }
            return "TorBox isn't answering · \(left >= 60 ? "\(left / 60) min" : "\(left) s") saved"
        })
    }

    func thumb(atMs ms: Int64) -> NSImage? {
        thumbStrip?.image(atMs: ms)
    }

    /// Gets the scrub pictures, and asks again now and then until the server has made them all.
    private func loadThumbs(_ id: String) {
        thumbTask?.cancel()
        thumbStrip = nil
        thumbsReady = false
        guard let api = app.api else { return }
        thumbTask = Task { @MainActor [weak self] in
            var have = 0
            while !Task.isCancelled {
                let new = try? await api.thumbs(id, have: have)
                guard let self, !self.closed, !Task.isCancelled, self.item?.id == id else { return }
                if let new, let strip = ThumbStrip(data: new.strip) {
                    self.thumbStrip = strip
                    self.thumbsReady = true
                    if new.whole { return }
                    have = strip.count
                }
                try? await Task.sleep(for: .seconds(have > 0 ? 15 : 30))
            }
        }
    }

    // ---- other copies of the title ----

    /// Asks which copies of the title there are. No button until there is a choice.
    private func loadCopies(_ id: String) {
        copiesTask?.cancel()
        setCopies([], playing: id)
        guard let api = app.api else { return }
        copiesTask = Task { @MainActor [weak self, profileID] in
            let list = try? await api.copies(id, profile: profileID)
            guard let self, let list, !self.closed, !Task.isCancelled, self.item?.id == id else { return }
            self.setCopies(list, playing: id)
        }
    }

    func setCopies(_ list: [Item], playing id: String) {
        copies = list
        copyID = list.first { $0.asked == true }?.id ?? id
        copyError = nil
        if list.count < 2 { showCopies = false }
    }

    func pickCopy(_ copy: Item) {
        showCopies = false
        guard !closed, copy.id != copyID else { return }
        cancelAdvance()
        poke()
        copyError = nil
        switchTask = Task { await switchCopy(to: copy) }
    }

    private func switchCopy(to copy: Item) async {
        let before = item?.id
        await app.learnPlayPort()
        guard !closed, !Task.isCancelled, item?.id == before else { return }
        let start = startMs(in: copy)
        guard app.api === progressAPI, let options = Self.options(app: app, item: copy, startMs: start) else {
            copyError = "Couldn’t switch to that copy."
            return
        }
        play(copy: copy, startMs: start, options: options)
    }

    /// Where another copy carries on: the same place when it is the same cut, else where that
    /// cut was left. A film that is over starts again.
    func startMs(in copy: Item) -> Int64 {
        if phase == "ended" { return 0 }
        guard let item, item.sameCut(as: copy) else { return Self.resumeMs(copy) }
        return positionMs
    }

    /// Puts `copy` in place of the one playing, paused if that was.
    func play(copy: Item, startMs: Int64, options: OpenOptions) {
        let ended = phase == "ended"
        let goesOn = playing || ended || error != nil
        // The end was already reported when it came.
        if !ended { report(ended: false, final: true) }
        // Going back to the copy left now finds its place.
        if let i = copies.firstIndex(where: { $0.id == copyID }) {
            copies[i].watch = WatchState(pos: ended ? 0 : positionMs, dur: durationMs, watched: ended)
        }
        request = PlayRequest(itemID: copy.id, startMs: startMs)
        item = copy
        copyID = copy.id
        open(prepared: options, playing: goesOn)
        loadThumbs(copy.id)
    }

    // ---- opening ----

    func start() async {
        guard let api = app.api else { error = "Not connected to a server."; return }
        // Returns at once when the port is known.
        await app.learnPlayPort()
        if closed { return }
        // An item the library screens just loaded opens at once (matching what they
        // with a head start); the server is asked again alongside, for what plays next.
        let stashed = ItemStash.shared.get(request.itemID)
        if let stashed {
            item = stashed
            open()
            loadThumbs(stashed.id)
            loadCopies(stashed.id)
            began()
        }
        do {
            let page = try await api.item(request.itemID, profile: profileID)
            if closed { return }
            next = page.next
            if stashed == nil {
                item = page.item
                open()
                loadThumbs(page.item.id)
                loadCopies(page.item.id)
                began()
            } else if item?.id == page.item.id {
                item = page.item
            }
        } catch {
            app.handle(error)
            if stashed == nil { self.error = error.localizedDescription }
        }
    }

    private func began() {
        ticker = Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.tick() }
        }
        activity = ProcessInfo.processInfo.beginActivity(options: [.idleDisplaySleepDisabled, .userInitiated],
                                                         reason: "Playing a film")
        nowPlaying.attach(self)
    }

    /// Where Play starts: as asked, else where it was left (from the start once watched).
    private var startMs: Int64 {
        if let s = request.startMs { return s }
        guard let item else { return 0 }
        return Self.resumeMs(item)
    }

    static func options(app: AppModel, item: Item, startMs: Int64) -> OpenOptions? {
        guard let url = app.playbackURL(item.id) else { return nil }
        let langs = Locale.preferredLanguages.compactMap { Locale(identifier: $0).language.languageCode?.identifier }
        let audio = UserDefaults.standard.stringArray(forKey: "audioLanguages") ?? Array(langs.prefix(2))
        let subsOn = UserDefaults.standard.object(forKey: "subtitlesOn") as? Bool
        return OpenOptions(url: url, authorization: app.api?.authorization, startMs: startMs,
                           audioLanguages: audio.isEmpty ? ["en"] : audio,
                           subtitleLanguages: subsOn == true ? (audio.isEmpty ? ["en"] : audio) : [],
                           subtitlesOn: subsOn, sidecars: app.sidecars(item))
    }

    static func headStartKey(_ id: String, _ startMs: Int64) -> String { "\(id)@\(startMs / 1000)" }

    /// Where Play (no start asked) begins for `item`: where it was left, less 3 s.
    static func resumeMs(_ item: Item) -> Int64 { item.inProgress ? max(0, item.positionMs - 3000) : 0 }

    /// Gets `item` (a full one, from its item page) ready to play: the Rust player opens and buffers
    /// it, and the player window takes it over without asking the server first.
    /// `owner` is the screen asking: it lets go with `HeadStarts.release(owner:)` on leaving.
    static func giveHeadStart(app: AppModel, item: Item, owner: UUID? = nil) {
        let ms = resumeMs(item)
        guard let opts = options(app: app, item: item, startMs: ms) else { return }
        ItemStash.shared.put(item)
        HeadStarts.shared.start(key: headStartKey(item.id, ms), options: opts, owner: owner)
    }

    private func open(prepared: OpenOptions? = nil, playing goesOn: Bool = true) {
        guard let item, let opts = prepared ?? Self.options(app: app, item: item, startMs: startMs) else {
            error = app.api != nil && app.corePort == 0
                ? "The server didn't say where to play from. Try again."
                : "This server can't stream that."
            return
        }
        phase = "opening"
        clock.scrubMs = nil
        positionMs = startMs
        durationMs = item.durationMs
        cues = []
        error = nil
        // The film this replaces (the next episode) has had its last say.
        sendDiag(closing: true)
        if let warm = HeadStarts.shared.take(key: Self.headStartKey(item.id, startMs)) {
            rustPlayer.openPrepared(warm, opts)
        } else {
            rustPlayer.open(opts)
        }
        rustPlayer.setVolume(muted ? 0 : volume)
        // A film just opened stays paused, its first picture up, until told to play.
        if goesOn { rustPlayer.play() }
        playing = goesOn
        nowPlaying.update(self)
    }

    var completesOnNext: Bool {
        if phase == "ended" { return true }
        guard let credits = item?.credits else { return false }
        return Double(positionMs) / 1000 >= credits.start
    }

    func playNext() {
        guard !closed, nextTask == nil, let target = next else { return }
        cancelUpNext()
        guard let api = progressAPI, app.api === api else {
            nextError = "Reconnect to the original server to play the next episode."
            return
        }
        nextError = nil
        nextTask = Task {
            defer { if !Task.isCancelled { nextTask = nil } }
            await switchEpisode(to: target.id) {
                try await api.item(target.id, profile: profileID)
            }
        }
    }

    /// Keep the current Rust player, controls and progress owner until the new page is usable.
    func switchEpisode(to id: String, load: () async throws -> ItemPage) async {
        let complete = completesOnNext
        do {
            let page = try await load()
            await app.learnPlayPort()
            guard !closed, !Task.isCancelled, next?.id == id else { return }
            guard app.api === progressAPI, page.item.id == id,
                  let options = Self.options(app: app, item: page.item, startMs: 0) else {
                nextError = app.api != nil && app.corePort == 0
                    ? "The server didn't say where to play from. Try again."
                    : "The next episode is unavailable."
                return
            }
            // Natural end already reported completion while the request was in flight.
            if phase != "ended" { report(ended: complete, final: true) }
            cancelUpNext()
            request = PlayRequest(itemID: id, startMs: 0)
            item = page.item
            next = page.next
            open(prepared: options)
            loadThumbs(id)
            loadCopies(id)
        } catch {
            guard !closed, !Task.isCancelled else { return }
            if app.api === progressAPI { app.handle(error) }
            nextError = "Couldn’t load the next episode."
        }
    }

    private func cancelAdvance() {
        cancelUpNext()
        nextTask?.cancel()
        nextTask = nil
        nextError = nil
        switchTask?.cancel()
        switchTask = nil
    }

    func close() {
        guard !closed else { return }
        closed = true
        cancelAdvance()
        report(ended: phase == "ended", final: true)
        copiesTask?.cancel()
        thumbTask?.cancel()
        thumbStrip = nil
        thumbsReady = false
        ticker?.invalidate()
        sendDiag(closing: true)
        rustPlayer.stop()
        nowPlaying.detach()
        if let a = activity { ProcessInfo.processInfo.endActivity(a) }
        app.reloadToken += 1
    }

    // ---- the Rust player ----

    func engineEvent(_ kind: Int32, _ j: [String: Any]) {
        switch Int(kind) {
        case Int(CORE_EVENT_OPENED):
            if let d = (j["duration"] as? NSNumber)?.int64Value, d > 0 {
                durationMs = d / 1000
            }
            let tracks = (j["tracks"] as? [[String: Any]] ?? []).compactMap(TrackInfo.init)
            audioTracks = tracks.filter { $0.kind == "audio" }
            textTracks = tracks.filter { $0.kind == "text" }
            audioID = (j["audio"] as? Int).map(Int32.init)
            textID = (j["text"] as? Int).map(Int32.init)
        case Int(CORE_EVENT_PHASE):
            let p = j["phase"] as? String ?? phase
            phase = p
            if p == "ended" { ended() }
            if p == "failed" { sendDiag() }
            nowPlaying.update(self)
        case Int(CORE_EVENT_VIDEO_SIZE):
            let w = j["width"] as? Double ?? 16, h = j["height"] as? Double ?? 9
            // `aspect` is the pixel aspect ratio (1 for square pixels, 4/3 for anamorphic
            // 1440×1080 HDV, ...): it widens the coded width, it isn't a picture ratio.
            let aspect = j["aspect"] as? Double ?? 0
            let size = Self.displaySize(width: w, height: h, pixelAspect: aspect)
            videoSize = size
            videoSizeKnown = size.width > 0 && size.height > 0
            pixelAspect = aspect.isFinite && aspect > 0 ? aspect : 1
        case Int(CORE_EVENT_NETWORK):
            networkTrouble = j["trouble"] as? Bool ?? false
            filmLate = j["film_late"] as? Bool ?? false
            tooHeavy = j["too_heavy"] as? Bool ?? false
            savedUntilMs = (j["saved_until_ms"] as? NSNumber)?.int64Value
        case Int(CORE_EVENT_ERROR):
            error = j["message"] as? String ?? "Playback failed."
        case Int(CORE_EVENT_TRACKS):
            audioID = (j["audio"] as? Int).map(Int32.init)
            textID = (j["text"] as? Int).map(Int32.init)
        default:
            break
        }
    }

    func engineCues(_ c: [CuePiece]) { cues = c }

    /// A coded picture size shown with pixel aspect `par` (0, NaN or negative: square pixels).
    nonisolated static func displaySize(width w: Double, height h: Double, pixelAspect par: Double) -> CGSize {
        let par = par.isFinite && par > 0 ? par : 1
        return CGSize(width: w * par, height: h)
    }

    /// Setting a value can redraw what reads it even when it is the same value, so it is only
    /// set when it differs: a paused film redraws nothing.
    private func show<T: Equatable>(_ key: ReferenceWritableKeyPath<PlayerModel, T>, _ value: T) {
        if self[keyPath: key] != value { self[keyPath: key] = value }
    }

    private func tick() {
        if let s = rustPlayer.snapshot() {
            if clock.scrubMs == nil { show(\.positionMs, s.position_us / 1000) }
            if s.duration_us > 0 { show(\.durationMs, s.duration_us / 1000) }
            show(\.clock.bufferedMs, s.buffered_us / 1000)
            show(\.playing, s.playing)
        }
        updateMoments()
        if playing, Date().timeIntervalSince(lastReport) > 10 { report(ended: false) }
        if Date().timeIntervalSince(lastDiag) > 30 { sendDiag() }
        if playing, hudVisible, clock.scrubMs == nil, !hoveringTimeline, !showsList,
           Date().timeIntervalSince(lastActivity) > 3 {
            hudVisible = false
        }
        if showStats, Int(Date().timeIntervalSince1970 * 10) % 5 == 0 { stats = rustPlayer.stats() ?? "" }
        nowPlaying.position(self)
    }

    @ObservationIgnored private var lastDiag = Date()

    /// This playback attempt's diagnostics for the server's admin view (`/api/v1/diag`): best
    /// effort, fire and forget, never retried.
    private func sendDiag(closing: Bool = false) {
        lastDiag = Date()
        guard let api = app.api, let rep = rustPlayer.diagnostics(closing: closing),
              let data = rep.data(using: .utf8),
              let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let attempt = obj["attempt"] as? String else { return }
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? ""
        api.postDetached("/api/v1/diag", ["attempt": attempt, "platform": "mac", "app_version": version, "report": obj])
    }

    /// Tells the server where the film is (`/api/v1/progress`). A `final` report (close, end,
    /// episode switch) goes through `ProgressOutbox`, kept on disk until the original server
    /// takes it for the original profile; only periodic reports are fire-and-forget.
    func report(ended: Bool, final: Bool = false) {
        guard let item, let api = progressAPI, durationMs > 0, positionMs > 0 || ended else { return }
        let pos = ended ? durationMs : positionMs
        // Closing a paused window must not supersede a later TV session.
        if final, lastFinal?.matchesStop(id: item.id, position: pos, ended: ended) == true { return }
        lastReport = Date()
        progressSequence += 1
        let report = PendingProgress(server: api.base.absoluteString, profile: profileID, id: item.id, pos: pos,
                                     dur: durationMs, ended: ended, session: progressSession, seq: progressSequence,
                                     at: lastReport.timeIntervalSince1970)
        guard final else {
            lastFinal = nil
            api.postDetached("/api/v1/progress", report.body, profile: profileID)
            return
        }
        lastFinal = report
        outbox.add(report)
        outbox.flush(using: api)
    }

    private func ended() {
        report(ended: true, final: true)
        playing = false
        if next != nil {
            guard nextTask == nil else { return }
            cancelUpNext()
            upNextCountdown = 10
            upNextTimer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated {
                    guard let self, let n = self.upNextCountdown else { return }
                    if n <= 1 { self.playNext() } else { self.upNextCountdown = n - 1 }
                }
            }
        } else {
            window?.close()
        }
    }

    func cancelUpNext() {
        upNextTimer?.invalidate()
        upNextTimer = nil
        upNextCountdown = nil
    }

    // ---- controls ----

    func poke() {
        lastActivity = Date()
        if !hudVisible { hudVisible = true }
    }

    func togglePlay() {
        cancelAdvance()
        poke()
        if playing {
            rustPlayer.pause()
            playing = false
            report(ended: false, final: true)
        } else {
            lastFinal = nil
            rustPlayer.play()
            playing = true
        }
        nowPlaying.update(self)
    }

    func play() { if !playing { togglePlay() } }
    func pause() { if playing { togglePlay() } }

    func skip(seconds: Int64) {
        cancelAdvance()
        poke()
        rustPlayer.skip(ms: seconds * 1000)
        positionMs = max(0, min(durationMs, positionMs + seconds * 1000))
    }

    func seek(toMs ms: Int64) {
        cancelAdvance()
        poke()
        rustPlayer.seek(ms: ms)
        positionMs = ms
    }

    func scrub(toMs ms: Int64) {
        cancelAdvance()
        poke()
        let t = max(0, min(durationMs, ms))
        clock.scrubMs = t
        rustPlayer.scrub(ms: t)
    }

    func endScrub() {
        guard var t = clock.scrubMs else { return }
        // Land on the very picture the preview shows, when the strip knows its time.
        if thumbsReady, let at = thumbStrip?.landing(atMs: t) { t = max(0, min(durationMs, at)) }
        rustPlayer.commitScrub(ms: t)
        positionMs = t
        clock.scrubMs = nil
    }

    func setVolume(_ v: Float) {
        volume = max(0, min(1, v))
        muted = false
        rustPlayer.setVolume(volume)
        UserDefaults.standard.set(Double(volume), forKey: "volume")
        poke()
    }

    func toggleMute() {
        muted.toggle()
        rustPlayer.setVolume(muted ? 0 : volume)
        poke()
    }

    func selectAudio(_ t: TrackInfo) {
        rustPlayer.selectAudio(t.id)
        audioID = t.id
        if !t.lang.isEmpty { UserDefaults.standard.set([t.lang], forKey: "audioLanguages") }
    }

    func selectSubtitle(_ t: TrackInfo?) {
        rustPlayer.selectSubtitle(t?.id)
        textID = t?.id
        UserDefaults.standard.set(t != nil, forKey: "subtitlesOn")
        if t == nil { cues = [] }
    }

    /// One of the lists over the control pill is open.
    var showsList: Bool { showAudio || showSubtitles || showCopies }

    /// Opens or closes one list, closing the others.
    private func toggleList(_ list: ReferenceWritableKeyPath<PlayerModel, Bool>) {
        let opens = !self[keyPath: list]
        poke()
        closeLists()
        self[keyPath: list] = opens
    }

    private func closeLists() {
        showAudio = false
        showSubtitles = false
        showCopies = false
    }

    func toggleFullScreen() { window?.toggleFullScreen(nil) }

    func perform(_ command: PlayerCommand) {
        switch command {
        case .playPause: togglePlay()
        case .back: skip(seconds: -10)
        case .forward: skip(seconds: 10)
        case .louder: setVolume(volume + 0.1)
        case .quieter: setVolume(volume - 0.1)
        case .mute: toggleMute()
        case .fullScreen: toggleFullScreen()
        case .floatOnTop: if !isFullScreen { isFloatingOnTop.toggle(); poke() }
        case .subtitles: toggleList(\.showSubtitles)
        case .audio: toggleList(\.showAudio)
        case .copies: toggleList(\.showCopies)
        case .stats: showStats.toggle(); stats = rustPlayer.stats() ?? ""
        case .escape:
            if showsList { closeLists() }
            else if isFullScreen { toggleFullScreen() } else { window?.close() }
        }
    }
}
