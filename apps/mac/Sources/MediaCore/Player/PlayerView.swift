import AppKit
import AVFoundation
import SwiftUI

/// The player window's content for one request.
struct PlayerWindow: View {
    @EnvironmentObject private var app: AppModel
    let request: PlayRequest

    var body: some View {
        PlayerHost(app: app, request: request)
    }
}

private struct PlayerHost: View {
    @StateObject private var model: PlayerModel
    @State private var keyMonitor: Any?

    init(app: AppModel, request: PlayRequest) {
        _model = StateObject(wrappedValue: PlayerModel(app: app, request: request))
    }

    var body: some View {
        GeometryReader { geo in
            let video = fit(model.videoSize, in: geo.size)
            ZStack {
                Color.black
                // Anamorphic (non-square pixels): shaped to the display aspect, so the picture is
                // widened even when the stream itself doesn't flag its pixel aspect. Square
                // pixels keep the layer's own aspect fit, which honours any ratio in the stream.
                VideoSurface(layer: model.rustPlayer.displayLayer, video: model.anamorphic ? video : nil)
                // Dedicated click/double-click target on the video surface only (below HUD & Overlays),
                // so clicking HUD chrome never toggles play/pause and dragging Timeline never drags the window.
                Color.clear
                    .contentShape(Rectangle())
                    .onTapGesture(count: 2) { model.toggleFullScreen() }
                    .onTapGesture { model.togglePlay() }
                SubtitleOverlay(cues: model.cues, video: video, hudUp: model.hudVisible)
                if model.phase == "opening" || model.phase == "buffering" || model.networkTrouble {
                    Loading(model: model)
                }
                if let e = model.error {
                    ErrorCard(message: e) { model.window?.close() }
                }
                HUD(model: model)
                    .opacity(model.hudVisible ? 1 : 0)
                    .allowsHitTesting(model.hudVisible)
                    .animation(.easeInOut(duration: 0.25), value: model.hudVisible)
                Overlays(model: model)
                if let message = model.nextError {
                    HStack(spacing: 12) {
                        Text(message)
                        Button("Retry") { model.playNext() }
                        Button("Dismiss") { model.nextError = nil }
                    }
                    .padding(12)
                    .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 12))
                    .padding(.top, 64)
                    .frame(maxHeight: .infinity, alignment: .top)
                }
                if model.showStats { StatsPanel(text: model.stats) }
            }
            .frame(width: geo.size.width, height: geo.size.height)
        }
        .ignoresSafeArea()
        .background(WindowAccessor { w in
            model.window = w
            w.backgroundColor = .black
            w.titlebarAppearsTransparent = true
            w.titleVisibility = .hidden
            w.isMovableByWindowBackground = false
            w.collectionBehavior.insert(.fullScreenPrimary)
            w.title = model.title
        })
        .onContinuousHover { phase in
            if case .active = phase { model.poke() }
        }
        .navigationTitle(model.title)
        .task { await model.start() }
        .onAppear {
            keyMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak m = model] e in
                let handled = MainActor.assumeIsolated { () -> Bool in
                    guard let m, e.window === m.window, !(e.window?.firstResponder is NSTextView) else { return false }
                    return m.key(e)
                }
                return handled ? nil : e
            }
        }
        .onDisappear {
            if let m = keyMonitor { NSEvent.removeMonitor(m) }
            keyMonitor = nil
            model.close()
        }
        .onChange(of: model.title) { model.window?.title = model.title }
    }

    private func fit(_ v: CGSize, in box: CGSize) -> CGRect {
        guard v.width > 0, v.height > 0, box.width > 0, box.height > 0 else { return CGRect(origin: .zero, size: box) }
        let s = min(box.width / v.width, box.height / v.height)
        let size = CGSize(width: v.width * s, height: v.height * s)
        return CGRect(x: (box.width - size.width) / 2, y: (box.height - size.height) / 2,
                      width: size.width, height: size.height)
    }
}

/// The AVSampleBufferDisplayLayer the Rust player's pictures go to. With the picture's rect
/// (`video`, its display aspect already fitted to the view) the layer fills exactly that rect,
/// stretched to it, which is how a non-square pixel aspect is shown; otherwise it fills the
/// view keeping the decoded picture's own shape.
struct VideoSurface: NSViewRepresentable {
    let layer: AVSampleBufferDisplayLayer
    var video: CGRect? = nil

    final class Host: NSView {
        var video: AVSampleBufferDisplayLayer?
        var target: CGRect?
        override var isFlipped: Bool { true }
        override func layout() {
            super.layout()
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            if let t = target, t.width > 0, t.height > 0 {
                video?.videoGravity = .resize
                video?.frame = t
            } else {
                video?.videoGravity = .resizeAspect
                video?.frame = bounds
            }
            CATransaction.commit()
        }
    }

    func makeNSView(context: Context) -> Host {
        let v = Host()
        v.wantsLayer = true
        v.layer?.backgroundColor = NSColor.black.cgColor
        layer.frame = v.bounds
        v.layer?.addSublayer(layer)
        v.video = layer
        v.target = video
        return v
    }

    func updateNSView(_ v: Host, context: Context) {
        v.target = video
        v.needsLayout = true
    }
}

/// Hands the hosting NSWindow to `found` once the view is in one.
struct WindowAccessor: NSViewRepresentable {
    let found: (NSWindow) -> Void

    final class Probe: NSView {
        var found: ((NSWindow) -> Void)?
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            if let w = window { found?(w) }
        }
    }

    func makeNSView(context: Context) -> Probe {
        let p = Probe()
        p.found = found
        return p
    }

    func updateNSView(_ p: Probe, context: Context) {}
}

// ---- subtitles ----

struct SubtitleOverlay: View {
    let cues: [CuePiece]
    let video: CGRect
    let hudUp: Bool

    var body: some View {
        let scale = video.height / 1080
        let topTexts = cues.compactMap { c -> (Int, String)? in
            if case .text(let id, let t, true) = c { return (id, t) }
            return nil
        }
        let bottomTexts = cues.compactMap { c -> (Int, String)? in
            if case .text(let id, let t, false) = c { return (id, t) }
            return nil
        }
        ZStack(alignment: .topLeading) {
            ForEach(cues) { c in
                if case .bitmap(_, let image, let rect, let canvas) = c {
                    let kw = canvas.width > 0 ? video.width / canvas.width : 1
                    let kh = canvas.height > 0 ? video.height / canvas.height : kw
                    let k = min(kw, kh)
                    let bw = rect.width * k
                    let bh = rect.height * k
                    let cx = video.minX + (video.width - canvas.width * k) / 2 + rect.midX * k
                    let cy = min(video.maxY - bh / 2, max(video.minY + bh / 2, video.minY + (video.height - canvas.height * k) / 2 + rect.midY * k))
                    Image(decorative: image, scale: 1)
                        .resizable()
                        .interpolation(.high)
                        .frame(width: bw, height: bh)
                        .position(x: cx, y: cy)
                }
            }
            if !topTexts.isEmpty {
                VStack(spacing: 4) {
                    ForEach(topTexts, id: \.0) { _, text in
                        subtitleLine(text, scale: scale)
                    }
                }
                .frame(width: video.width * 0.86)
                .position(x: video.midX, y: video.minY + video.height * 0.1)
            }
            if !bottomTexts.isEmpty {
                VStack(spacing: 4) {
                    ForEach(bottomTexts, id: \.0) { _, text in
                        subtitleLine(text, scale: scale)
                    }
                }
                .frame(width: video.width * 0.86)
                .position(x: video.midX, y: video.maxY - video.height * (hudUp ? 0.17 : 0.08))
                .animation(.easeOut(duration: 0.2), value: hudUp)
            }
        }
        .allowsHitTesting(false)
    }

    private func subtitleLine(_ text: String, scale: CGFloat) -> some View {
        Text(styled(text))
            .font(.system(size: max(16, 46 * scale), weight: .medium))
            .foregroundStyle(.white)
            .multilineTextAlignment(.center)
            .shadow(color: .black.opacity(0.95), radius: 2, x: 0, y: 1)
            .shadow(color: .black.opacity(0.6), radius: 6)
            .padding(.horizontal, 6 * scale)
    }

    /// The Rust player keeps italics as <i>…</i>; anything else tag-like is dropped.
    private func styled(_ s: String) -> AttributedString {
        var out = AttributedString()
        var italic = false
        var rest = Substring(s)
        func add(_ text: Substring) {
            var piece = AttributedString(String(text))
            if italic { piece.inlinePresentationIntent = .emphasized }
            out += piece
        }
        while !rest.isEmpty {
            guard let open = rest.firstIndex(of: "<"), let close = rest[open...].firstIndex(of: ">") else {
                add(rest)
                break
            }
            add(rest[..<open])
            let tag = rest[rest.index(after: open)..<close].lowercased()
            if tag == "i" { italic = true } else if tag == "/i" { italic = false }
            rest = rest[rest.index(after: close)...]
        }
        return out
    }
}

// ---- the HUD ----

private struct HUD: View {
    @AppStorage("accent") private var accent = BrandAccent.neutral
    @ObservedObject var model: PlayerModel

    var body: some View {
        ZStack {
            // Subtle edge scrims so white controls stay legible on bright scenes.
            VStack(spacing: 0) {
                LinearGradient(colors: [.black.opacity(0.55), .clear], startPoint: .top, endPoint: .bottom)
                    .frame(height: 110)
                Spacer()
                LinearGradient(colors: [.clear, .black.opacity(0.72)], startPoint: .top, endPoint: .bottom)
                    .frame(height: 190)
            }
            .allowsHitTesting(false)

            // Center Apple TV transport controls: Back 10s, Play/Pause, Forward 10s.
            HStack(spacing: 40) {
                Button { model.skip(seconds: -10) } label: {
                    Image(systemName: "gobackward.10")
                        .font(.system(size: 22, weight: .semibold))
                        .frame(width: 54, height: 54)
                        .glassCircle()
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .clipShape(Circle())
                .focusEffectDisabled()
                .help("Back 10 s (←)")

                Button { model.togglePlay() } label: {
                    Image(systemName: model.playing ? "pause.fill" : "play.fill")
                        .font(.system(size: 30, weight: .semibold))
                        .frame(width: 72, height: 72)
                        .glassCircle()
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .clipShape(Circle())
                .focusEffectDisabled()
                .help("Play/Pause (Space)")

                Button { model.skip(seconds: 10) } label: {
                    Image(systemName: "goforward.10")
                        .font(.system(size: 22, weight: .semibold))
                        .frame(width: 54, height: 54)
                        .glassCircle()
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .clipShape(Circle())
                .focusEffectDisabled()
                .help("Forward 10 s (→)")
            }

            // Top bar + bottom Apple TV bar.
            VStack {
                HStack(alignment: .center) {
                    HStack(spacing: 4) {
                        control("xmark", size: 13, help: "Close (Esc)") { model.window?.close() }
                        control(
                            model.isFullScreen ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right",
                            size: 13,
                            help: "Full Screen (F)"
                        ) { model.toggleFullScreen() }
                    }
                    .padding(.horizontal, 6)
                    .padding(.vertical, 3)
                    .glassPanel(cornerRadius: 18)

                    Spacer()

                    // Top-right Apple TV Volume capsule.
                    HStack(spacing: 8) {
                        Slider(
                            value: Binding(
                                get: { Double(model.muted ? 0 : model.volume) },
                                set: { model.setVolume(Float($0)) }
                            ),
                            in: 0...1
                        )
                        .frame(width: 104)
                        .controlSize(.small)
                        .tint(accent.ink)
                        Button { model.toggleMute() } label: {
                            Image(systemName: volumeSymbol)
                                .font(.system(size: 13, weight: .semibold))
                                .frame(width: 22, height: 22)
                        }
                        .buttonStyle(.plain)
                        .focusEffectDisabled()
                        .help("Mute (M)")
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 7)
                    .glassPanel(cornerRadius: 18)
                }
                .padding(.top, 36)
                .padding(.horizontal, 22)

                Spacer()

                // Bottom title + grouped track pill, then full-width Apple TV timeline capsule.
                VStack(spacing: 12) {
                    HStack(alignment: .bottom) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(model.title)
                                .font(.system(size: 22, weight: .bold))
                                .lineLimit(1)
                            if let s = model.subtitle {
                                Text(s)
                                    .font(.callout)
                                    .foregroundStyle(.white.opacity(0.72))
                                    .lineLimit(1)
                            }
                            if let s = model.outageNote {
                                Text(s).font(.callout).foregroundStyle(.white.opacity(0.72))
                            }
                        }
                        Spacer()
                        HStack(spacing: 4) {
                            control(model.textID == nil ? "captions.bubble" : "captions.bubble.fill", size: 15, help: "Subtitles (S)") {
                                model.showSubtitles.toggle(); model.showAudio = false
                            }
                            .popover(isPresented: $model.showSubtitles, arrowEdge: .top) {
                                TrackList(title: "Subtitles", tracks: model.textTracks, selected: model.textID, allowOff: true) {
                                    model.selectSubtitle($0)
                                    model.showSubtitles = false
                                }
                            }

                            control("waveform", size: 15, help: "Audio (A)") {
                                model.showAudio.toggle(); model.showSubtitles = false
                            }
                            .popover(isPresented: $model.showAudio, arrowEdge: .top) {
                                TrackList(title: "Audio", tracks: model.audioTracks, selected: model.audioID, allowOff: false) {
                                    if let t = $0 { model.selectAudio(t) }
                                    model.showAudio = false
                                }
                            }

                            if model.next != nil {
                                control("forward.end.fill", size: 14, help: "Next Episode") { model.playNext() }
                            }
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .glassPanel(cornerRadius: 18)
                    }

                    // Full-width Apple TV timeline capsule: elapsed · track · -remaining
                    HStack(spacing: 14) {
                        Text(Format.clock(ms: model.shownMs))
                            .font(.caption.monospacedDigit().weight(.medium))
                            .foregroundStyle(.white.opacity(0.75))
                            .frame(minWidth: 52, alignment: .leading)
                        Timeline(model: model)
                        Text("-\(Format.clock(ms: max(0, model.durationMs - model.shownMs)))")
                            .font(.caption.monospacedDigit().weight(.medium))
                            .foregroundStyle(.white.opacity(0.75))
                            .frame(minWidth: 56, alignment: .trailing)
                    }
                    .padding(.horizontal, 18)
                    .padding(.vertical, 10)
                    .glassPanel(cornerRadius: 20)
                }
                .padding(.horizontal, 22)
                .padding(.bottom, 20)
            }
        }
        .foregroundStyle(.white)
    }

    private var volumeSymbol: String {
        if model.muted || model.volume == 0 { return "speaker.slash.fill" }
        return model.volume < 0.5 ? "speaker.wave.1.fill" : "speaker.wave.3.fill"
    }

    private func control(_ symbol: String, size: CGFloat = 16, help: String, _ action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: size, weight: .semibold))
                .frame(width: 32, height: 32)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .focusEffectDisabled()
        .help(help)
    }
}

/// The Apple TV scrubbing bar: hover anywhere with the pointer for a single thumbnail preview,
/// drag/click to seek.
private struct Timeline: View {
    @AppStorage("accent") private var accent = BrandAccent.neutral
    @ObservedObject var model: PlayerModel
    @State private var hoverX: CGFloat?

    var body: some View {
        GeometryReader { g in
            let w = max(1, g.size.width)
            let total = Double(max(1, model.durationMs))
            let played = CGFloat(Double(model.shownMs) / total) * w
            let loaded = CGFloat(Double(model.bufferedMs) / total) * w
            let previewX: CGFloat? = model.scrubMs != nil ? played : hoverX
            ZStack(alignment: .leading) {
                Capsule().fill(.white.opacity(0.20)).frame(height: 5)
                Capsule().fill(.white.opacity(0.34)).frame(width: min(w, max(0, loaded)), height: 5)
                Capsule().fill(accent.ink).frame(width: min(w, max(0, played)), height: 5)
                Circle().fill(accent.ink)
                    .frame(width: model.scrubMs != nil ? 15 : 13, height: model.scrubMs != nil ? 15 : 13)
                    .shadow(color: .black.opacity(0.5), radius: 3)
                    .offset(x: min(w, max(0, played)) - (model.scrubMs != nil ? 7.5 : 6.5))

                if let px = previewX, model.durationMs > 0 {
                    let targetMs = model.scrubMs ?? Int64(Double(min(max(0, px), w) / w) * total)
                    let boxW: CGFloat = 200
                    let clampedX = min(max(0, px - boxW / 2), max(0, w - boxW))
                    VStack(spacing: 6) {
                        if model.thumbsReady, let img = model.thumb(atMs: targetMs) {
                            Image(nsImage: img)
                                .resizable()
                                .aspectRatio(16 / 9, contentMode: .fill)
                                .frame(width: boxW, height: 112)
                                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                                .overlay(
                                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                                        .strokeBorder(.white.opacity(0.28), lineWidth: 1)
                                )
                                .shadow(color: .black.opacity(0.65), radius: 14, y: 6)
                        }
                        Text(Format.clock(ms: targetMs))
                            .font(.caption.monospacedDigit().weight(.semibold))
                            .padding(.horizontal, 8)
                            .padding(.vertical, 3)
                            .glassPanel(cornerRadius: 8)
                    }
                    .frame(width: boxW)
                    .offset(x: clampedX, y: model.thumbsReady ? -84 : -28)
                    .allowsHitTesting(false)
                }
            }
            .frame(height: 22)
            .contentShape(Rectangle())
            .gesture(DragGesture(minimumDistance: 0)
                .onChanged { v in model.scrub(toMs: Int64(Double(min(max(0, v.location.x), w) / w) * total)) }
                .onEnded { _ in model.endScrub() })
            .onContinuousHover { phase in
                switch phase {
                case .active(let p):
                    hoverX = p.x
                    model.hoveringTimeline = true
                    model.poke()
                case .ended:
                    hoverX = nil
                    model.hoveringTimeline = false
                }
            }
        }
        .frame(height: 22)
    }
}

private struct TrackList: View {
    let title: String
    let tracks: [TrackInfo]
    let selected: Int32?
    let allowOff: Bool
    let pick: (TrackInfo?) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title).font(.headline).padding(.horizontal, 12).padding(.top, 10).padding(.bottom, 4)
            if allowOff { row("Off", on: selected == nil, enabled: true) { pick(nil) } }
            ForEach(tracks) { t in
                row(t.label, on: t.id == selected, enabled: t.playable) { pick(t) }
            }
            if tracks.isEmpty && !allowOff {
                Text("No other tracks").foregroundStyle(Theme.tertiary).padding(12)
            }
        }
        .padding(.bottom, 8)
        .frame(minWidth: 280)
    }

    private func row(_ label: String, on: Bool, enabled: Bool, _ action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack {
                Image(systemName: "checkmark").opacity(on ? 1 : 0).foregroundStyle(.white)
                Text(label).lineLimit(1)
                Spacer()
            }
            .padding(.horizontal, 12).padding(.vertical, 6)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
    }
}

/// Skip Intro and Up Next.
private struct Overlays: View {
    @ObservedObject var model: PlayerModel

    var body: some View {
        VStack {
            Spacer()
            HStack {
                Spacer()
                if let intro = model.skipIntro {
                    Button { model.seek(toMs: Int64(intro.end * 1000)) } label: {
                        Label("Skip Intro", systemImage: "forward.fill")
                            .font(.headline)
                            .padding(.horizontal, 18).padding(.vertical, 11)
                            .glassPanel(cornerRadius: 14)
                    }
                    .buttonStyle(.plain)
                    .focusEffectDisabled()
                    .transition(.opacity.combined(with: .move(edge: .trailing)))
                } else if model.upNextVisible, let n = model.next {
                    UpNextCard(model: model, next: n)
                        .transition(.opacity.combined(with: .move(edge: .trailing)))
                }
            }
            .padding(.trailing, 30)
            .padding(.bottom, model.hudVisible ? 150 : 40)
        }
        .animation(.easeInOut(duration: 0.3), value: model.skipIntro != nil)
        .animation(.easeInOut(duration: 0.3), value: model.upNextVisible)
        .animation(.easeInOut(duration: 0.25), value: model.hudVisible)
    }
}

private struct UpNextCard: View {
    @AppStorage("accent") private var accent = BrandAccent.neutral
    @EnvironmentObject private var app: AppModel
    @ObservedObject var model: PlayerModel
    let next: Item

    var body: some View {
        HStack(spacing: 14) {
            RemoteImage(url: app.api?.image(next.meta?.still?.isEmpty == false ? next.meta?.still : next.meta?.backdrop,
                                            size: "w500"))
                .frame(width: 160, height: 90)
                .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
            VStack(alignment: .leading, spacing: 4) {
                Text("UP NEXT").font(.caption.weight(.bold)).tracking(1).foregroundStyle(accent.ink)
                Text(next.episodeCode).font(.caption.monospacedDigit()).foregroundStyle(Theme.secondary)
                Text(next.title).font(.headline).lineLimit(2).frame(maxWidth: 220, alignment: .leading)
                HStack {
                    Button { model.playNext() } label: {
                        Label(model.upNextCountdown.map { "Play in \($0)" } ?? "Play", systemImage: "play.fill")
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(accent.ink)
                    if model.upNextCountdown != nil {
                        Button("Cancel") { model.cancelUpNext() }.buttonStyle(.bordered)
                    }
                }
                .controlSize(.small)
            }
        }
        .padding(12)
        .glassPanel(cornerRadius: 16)
    }
}

private struct Loading: View {
    @ObservedObject var model: PlayerModel
    var body: some View {
        VStack(spacing: 14) {
            ProgressView().controlSize(.large)
            if model.networkTrouble || model.filmLate {
                Text(model.filmLate ? "Waiting for the internet · Still trying…" : "The network is slow · Still trying…")
                    .font(.callout).foregroundStyle(Theme.secondary)
            }
        }
        .padding(24)
        .glassPanel(cornerRadius: 18)
        .allowsHitTesting(false)
    }
}

private struct ErrorCard: View {
    let message: String
    let close: () -> Void
    var body: some View {
        VStack(spacing: 14) {
            Image(systemName: "exclamationmark.triangle.fill").font(.largeTitle).foregroundStyle(.orange)
            Text("Can't Play This").font(.title2.weight(.semibold))
            Text(message).foregroundStyle(Theme.secondary).multilineTextAlignment(.center).frame(maxWidth: 420)
            Button("Close", action: close).keyboardShortcut(.cancelAction)
        }
        .padding(30)
        .glassPanel(cornerRadius: 20)
    }
}

private struct StatsPanel: View {
    let text: String
    var body: some View {
        VStack {
            HStack {
                Text(pretty)
                    .font(.system(size: 11, design: .monospaced))
                    .padding(12)
                    .glassPanel(cornerRadius: 10)
                Spacer()
            }
            Spacer()
        }
        .padding(.top, 100)
        .padding(.leading, 22)
        .allowsHitTesting(false)
    }

    private var pretty: String {
        guard let d = text.data(using: .utf8),
              let o = (try? JSONSerialization.jsonObject(with: d)) as? [String: Any] else { return text }
        return o.keys.sorted().map { key in "\(key): \(o[key].map { value in "\(value)" } ?? "")" }
            .joined(separator: "\n")
    }
}
