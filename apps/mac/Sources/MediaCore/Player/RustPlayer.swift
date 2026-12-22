import AppKit
import AVFoundation
import CCorePlayer
import CoreMedia
import CoreVideo
import Foundation

/// A track as the Rust player lists it (`CORE_EVENT_OPENED`).
struct TrackInfo: Identifiable, Hashable {
    var id: Int32
    var kind: String
    var lang: String
    var name: String
    var codec: String
    var channels: Int
    var isDefault: Bool
    var forced: Bool
    var sdh: Bool
    var commentary: Bool
    var playable: Bool

    init?(_ j: [String: Any]) {
        guard let id = j["id"] as? Int, let kind = j["kind"] as? String else { return nil }
        self.id = Int32(id)
        self.kind = kind
        lang = j["lang"] as? String ?? ""
        name = j["name"] as? String ?? ""
        codec = j["codec"] as? String ?? ""
        channels = j["channels"] as? Int ?? 0
        isDefault = j["default"] as? Bool ?? false
        forced = j["forced"] as? Bool ?? false
        sdh = j["sdh"] as? Bool ?? false
        commentary = j["commentary"] as? Bool ?? false
        playable = j["playable"] as? Bool ?? true
    }

    /// Clean human-readable label (strips release/site junk like "- XDMovies.com" and noisy subtitle codec tags).
    var label: String {
        var parts: [String] = []
        let language = Locale.current.localizedString(forLanguageCode: lang) ?? lang
        if !language.isEmpty { parts.append(language.capitalized) }
        let cleaned = Self.cleanName(name)
        let lowerCleaned = cleaned.lowercased()
        if !cleaned.isEmpty, lowerCleaned != language.lowercased() { parts.append(cleaned) }
        let isSub = kind == "sub" || kind == "text" || kind == "subtitle"
        if !isSub, !codec.isEmpty { parts.append(codec) }
        if forced, !lowerCleaned.contains("forced") { parts.append("Forced") }
        if sdh, !lowerCleaned.contains("sdh") { parts.append("SDH") }
        if commentary, !lowerCleaned.contains("commentary") { parts.append("Commentary") }
        return parts.isEmpty ? "Track \(id)" : parts.joined(separator: " · ")
    }

    private static func cleanName(_ raw: String) -> String {
        guard !raw.isEmpty else { return "" }
        var s = raw
        let patterns = [
            #"(?i)https?://\S+"#,
            #"(?i)\b(?:www\.)?[a-z0-9-]+\.(?:com|org|net|cc|to|in|tv|me|xyz|info|io|co|club|pro|site|online)\b"#,
            #"(?i)\.?\b(?:srt|ass|ssa|vtt|subrip|pgs|sub)\b"#,
            #"\([\s\-–—|·•]*\)|\[[\s\-–—|·•]*\]"#,
            #"\s*[-–—|·•]+\s*$"#,
            #"^\s*[-–—|·•]+\s*"#,
            #"\s{2,}"#,
        ]
        for p in patterns {
            s = s.replacingOccurrences(of: p, with: p == #"\s{2,}"# ? " " : "", options: .regularExpression)
        }
        return s.trimmingCharacters(in: CharacterSet(charactersIn: " .-–—|·•"))
    }
}

/// One subtitle on screen.
enum CuePiece: Identifiable {
    case text(id: Int, text: String, top: Bool)
    /// A Blu-ray picture placed at (x, y, w, h) on a cw x ch canvas.
    case bitmap(id: Int, image: CGImage, rect: CGRect, canvas: CGSize)

    var id: Int {
        switch self {
        case .text(let id, _, _), .bitmap(let id, _, _, _): return id
        }
    }
}

/// What the Rust player says, on the main thread.
@MainActor
protocol RustPlayerDelegate: AnyObject {
    func engineEvent(_ kind: Int32, _ json: [String: Any])
    func engineCues(_ cues: [CuePiece])
}

/// What a film is opened with (`CoreOpenOptions`), holding its C strings.
final class OpenOptions {
    private var owned: [UnsafeMutablePointer<CChar>] = []
    private var sidecarPtrs: [UnsafePointer<CChar>?] = []
    private var c = CoreOpenOptions()

    @MainActor
    init(url: String, authorization: String?, startMs: Int64, audioLanguages: [String],
         subtitleLanguages: [String], subtitlesOn: Bool?, sidecars: [String]) {
        c.url = dup(url)
        c.authorization = authorization.map(dup)
        c.start_us = max(0, startMs) * 1000
        c.audio_languages = dup(audioLanguages.joined(separator: ","))
        c.subtitle_languages = dup(subtitleLanguages.joined(separator: ","))
        // Neither turned on nor off: the file's default subtitles show.
        c.subtitles_on = subtitlesOn == true
        c.default_subtitles = subtitlesOn == nil
        c.sdh = false
        sidecarPtrs = sidecars.map(dup)
        c.refresh_hz = Double(NSScreenRefresh.current())
        c.max_channels = 0
        c.memory_bytes = ProcessInfo.processInfo.physicalMemory
    }

    private func dup(_ s: String) -> UnsafePointer<CChar> {
        let p = strdup(s)!
        owned.append(p)
        return UnsafePointer(p)
    }

    func withPointer<R>(_ body: (UnsafePointer<CoreOpenOptions>) -> R) -> R {
        sidecarPtrs.withUnsafeBufferPointer { buf in
            var copy = c
            copy.sidecars = buf.baseAddress
            copy.sidecar_count = buf.count
            return withUnsafePointer(to: &copy) { body($0) }
        }
    }

    deinit { owned.forEach { free($0) } }
}

enum NSScreenRefresh {
    /// The main display's refresh rate in Hz.
    @MainActor
    static func current() -> Int {
        let hz = NSScreen.main?.maximumFramesPerSecond ?? 60
        return hz > 0 ? hz : 60
    }
}

/// What the C callbacks reach: lives from `core_player_create` until after
/// `core_player_destroy`, so no callback can find it gone.
private final class CallbackBox {
    let renderer: AVSampleBufferVideoRenderer
    weak var delegate: RustPlayerDelegate?
    private let lock = NSLock()
    private var format: CMVideoFormatDescription?

    init(renderer: AVSampleBufferVideoRenderer) { self.renderer = renderer }

    func event(_ kind: Int32, _ json: String) {
        let obj = (try? JSONSerialization.jsonObject(with: Data(json.utf8))) as? [String: Any] ?? [:]
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated { self?.delegate?.engineEvent(kind, obj) }
        }
    }

    func cues(_ json: String, _ bitmaps: UnsafeBufferPointer<CoreBitmap>) {
        let items = (try? JSONSerialization.jsonObject(with: Data(json.utf8))) as? [[String: Any]] ?? []
        var pieces: [CuePiece] = []
        for (n, c) in items.enumerated() {
            if let text = c["text"] as? String {
                pieces.append(.text(id: n, text: text, top: c["top"] as? Bool ?? false))
            } else if let i = c["bitmap"] as? Int, i < bitmaps.count, let img = Self.image(bitmaps[i]) {
                let f = { (k: String) in CGFloat(c[k] as? Int ?? 0) }
                pieces.append(.bitmap(id: n, image: img, rect: CGRect(x: f("x"), y: f("y"), width: f("w"), height: f("h")),
                                      canvas: CGSize(width: f("cw"), height: f("ch"))))
            }
        }
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated { self?.delegate?.engineCues(pieces) }
        }
    }

    /// ARGB words (native order, straight alpha) as a CGImage; the pixels are copied.
    private static func image(_ b: CoreBitmap) -> CGImage? {
        let (w, h) = (Int(b.width), Int(b.height))
        guard w > 0, h > 0, let px = b.argb else { return nil }
        let data = Data(bytes: px, count: w * h * 4)
        guard let provider = CGDataProvider(data: data as CFData) else { return nil }
        let info = CGBitmapInfo(rawValue: CGImageAlphaInfo.first.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)
        return CGImage(width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: w * 4,
                       space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
                       bitmapInfo: info, provider: provider, decode: nil, shouldInterpolate: true,
                       intent: .defaultIntent)
    }

    /// A decoded picture, queued on the display layer for host time `atNs`.
    func frame(_ pb: CVPixelBuffer, atNs: Int64) {
        lock.lock()
        defer { lock.unlock() }
        if format == nil || !CMVideoFormatDescriptionMatchesImageBuffer(format!, imageBuffer: pb) {
            var desc: CMVideoFormatDescription?
            CMVideoFormatDescriptionCreateForImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: pb,
                                                         formatDescriptionOut: &desc)
            format = desc
        }
        guard let format else { return }
        var timing = CMSampleTimingInfo(duration: .invalid,
                                        presentationTimeStamp: CMTime(value: atNs, timescale: 1_000_000_000),
                                        decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        CMSampleBufferCreateReadyWithImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: pb,
                                                 formatDescription: format, sampleTiming: &timing,
                                                 sampleBufferOut: &sample)
        guard let sample else { return }
        if atNs <= 0, let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true) {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
        }
        if renderer.status == .failed || renderer.requiresFlushToResumeDecoding {
            renderer.flush()
        }
        renderer.enqueue(sample)
    }

    func flush() {
        lock.lock()
        defer { lock.unlock() }
        renderer.flush()
    }
}

private func box(_ ctx: UnsafeMutableRawPointer?) -> CallbackBox? {
    ctx.map { Unmanaged<CallbackBox>.fromOpaque($0).takeUnretainedValue() }
}

private let onEvent: @convention(c) (UnsafeMutableRawPointer?, Int32, UnsafePointer<CChar>?) -> Void = { ctx, kind, json in
    guard let b = box(ctx), let json else { return }
    b.event(kind, String(cString: json))
}

private let onCues: @convention(c) (UnsafeMutableRawPointer?, UnsafePointer<CChar>?, UnsafePointer<CoreBitmap>?, Int) -> Void = { ctx, json, bitmaps, count in
    guard let b = box(ctx), let json else { return }
    b.cues(String(cString: json), UnsafeBufferPointer(start: bitmaps, count: bitmaps == nil ? 0 : count))
}

private let onFrame: @convention(c) (UnsafeMutableRawPointer?, UnsafeMutableRawPointer?, Int64, Int64) -> Void = { ctx, pb, _, at in
    guard let b = box(ctx), let pb else { return }
    b.frame(Unmanaged<CVPixelBuffer>.fromOpaque(pb).takeUnretainedValue(), atNs: at)
}

private let onFlush: @convention(c) (UnsafeMutableRawPointer?) -> Void = { ctx in
    box(ctx)?.flush()
}

/// Core Player for one window: the Rust player, and the layer it draws on.
final class RustPlayer {
    let displayLayer = AVSampleBufferDisplayLayer()
    private let callbacks: CallbackBox
    private let context: UnsafeMutableRawPointer
    private var handle: OpaquePointer?

    @MainActor
    init(delegate: RustPlayerDelegate) {
        displayLayer.videoGravity = .resizeAspect
        displayLayer.backgroundColor = CGColor(gray: 0, alpha: 1)
        // The layer's clock is the host clock, the one the Rust player schedules pictures on.
        var tb: CMTimebase?
        let host = CMClockGetHostTimeClock()
        CMTimebaseCreateWithSourceClock(allocator: kCFAllocatorDefault, sourceClock: host, timebaseOut: &tb)
        if let tb {
            CMTimebaseSetTime(tb, time: CMClockGetTime(host))
            CMTimebaseSetRate(tb, rate: 1)
            displayLayer.controlTimebase = tb
        }
        callbacks = CallbackBox(renderer: displayLayer.sampleBufferRenderer)
        callbacks.delegate = delegate
        context = Unmanaged.passRetained(callbacks).toOpaque()
        let cb = CoreCallbacks(context: context, on_event: onEvent, on_cues: onCues,
                               on_frame: onFrame, on_video_flush: onFlush)
        handle = core_player_create(cb)
    }

    deinit {
        core_player_destroy(handle)
        Unmanaged<CallbackBox>.fromOpaque(context).release()
    }

    static var version: String { String(cString: core_version()) }

    @discardableResult
    func open(_ o: OpenOptions) -> Bool {
        o.withPointer { core_player_open(handle, $0) }
    }

    /// Plays what `warm` made ready (taking it).
    @discardableResult
    func openPrepared(_ warm: OpaquePointer, _ o: OpenOptions) -> Bool {
        o.withPointer { core_player_open_prepared(handle, warm, $0) }
    }

    func stop() { core_player_stop(handle) }
    func play() { core_player_play(handle) }
    func pause() { core_player_pause(handle) }
    func seek(ms: Int64, exact: Bool = true) { core_player_seek(handle, ms * 1000, exact) }
    func skip(ms: Int64) { core_player_skip(handle, ms * 1000) }
    func scrub(ms: Int64) { core_player_scrub_to(handle, max(0, ms) * 1000) }
    func commitScrub(ms: Int64) { core_player_commit_scrub(handle, max(0, ms) * 1000, false) }
    func selectAudio(_ id: Int32) { core_player_select_audio(handle, id) }
    func selectSubtitle(_ id: Int32?) { core_player_select_subtitle(handle, id ?? -1) }
    func setVolume(_ v: Float) { core_player_set_volume(handle, v) }

    func snapshot() -> CoreSnapshot? {
        var s = CoreSnapshot()
        return core_player_snapshot(handle, &s) ? s : nil
    }

    func stats() -> String? {
        guard let p = core_player_stats(handle) else { return nil }
        defer { core_string_free(p) }
        return String(cString: p)
    }

    /// This attempt's diagnostics JSON, for `/api/v1/diag`.
    func diagnostics(closing: Bool = false) -> String? {
        guard let p = core_player_diagnostics(handle, closing) else { return nil }
        defer { core_string_free(p) }
        return String(cString: p)
    }
}

/// One film made ready before Play (a title page is open), handed to the player that opens
/// the same item and start, or let go. Only one is kept: a stale one, or one for anything but
/// what is opened, is cancelled rather than left holding a connection and buffers.
@MainActor
final class HeadStarts {
    static let shared = HeadStarts()
    /// How long a head start stays good: its resume point and signed URL age.
    static let maxAge: TimeInterval = 120
    private var warm: (key: String, handle: OpaquePointer, options: OpenOptions, at: Date)?
    /// The screens that want the current head start; when the last lets go, it is cancelled.
    private var owners: Set<UUID> = []

    private func fresh(_ at: Date) -> Bool { Date().timeIntervalSince(at) < Self.maxAge }

    /// Warms `key` for `owner` (a screen). The same key, still fresh, is shared rather than
    /// started again; anything else warm is cancelled first.
    func start(key: String, options: OpenOptions, owner: UUID? = nil) {
        if let w = warm, w.key == key, fresh(w.at) {
            if let owner { owners.insert(owner) }
            return
        }
        cancel()
        guard let h = options.withPointer({ core_head_start_begin($0) }) else { return }
        warm = (key, h, options, Date())
        if let owner { owners.insert(owner) }
    }

    /// The head start for `key`, if it is fresh; the caller hands it to `openPrepared`. Whatever
    /// else is warm (another item or start, or too old) is cancelled, since the player is now
    /// opening something it can't use.
    func take(key: String) -> OpaquePointer? {
        guard let w = warm else { return nil }
        guard w.key == key, fresh(w.at) else {
            cancel()
            return nil
        }
        warm = nil
        owners.removeAll()
        return w.handle
    }

    /// `owner` (a screen leaving) no longer wants the head start: it is cancelled once no screen
    /// does, so leaving one page never cancels what the next page just started or shares.
    func release(owner: UUID) {
        guard owners.remove(owner) != nil, owners.isEmpty else { return }
        cancel()
    }

    func cancel() {
        if let w = warm { core_head_start_cancel(w.handle) }
        warm = nil
        owners.removeAll()
    }
}

/// Full items the library screens already loaded, so a player window can open the film
/// at once instead of first asking the server for it again (it still asks, in parallel,
/// for what plays next).
@MainActor
final class ItemStash {
    static let shared = ItemStash()
    private var items: [String: (item: Item, at: Date)] = [:]

    func put(_ item: Item) {
        items[item.id] = (item, Date())
        if items.count > 32 {
            items = items.filter { Date().timeIntervalSince($0.value.at) < 120 }
        }
    }

    /// The item, if it was stashed in the last two minutes (its resume point is still good).
    func get(_ id: String) -> Item? {
        guard let e = items[id], Date().timeIntervalSince(e.at) < 120 else { return nil }
        return e.item
    }

    func clear() {
        items.removeAll()
    }
}
