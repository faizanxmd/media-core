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
                VideoSurface(layer: model.engine.displayLayer)
                SubtitleOverlay(cues: model.cues, video: video, hudUp: model.hudVisible)
                if model.phase == "opening" || model.phase == "buffering" || model.networkTrouble {
                    Loading(model: model)
                }
                if let e = model.error {
                    ErrorCard(message: e) { model.window?.close() }
                }
                HUD(model: model)
                    .opacity(model.hudVisible ? 1 : 0)
                    .animation(.easeInOut(duration: 0.25), value: model.hudVisible)
                Overlays(model: model)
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
            w.isMovableByWindowBackground = true
            w.collectionBehavior.insert(.fullScreenPrimary)
            w.title = model.title
        })
        .onContinuousHover { _ in model.poke() }
        .onTapGesture(count: 2) { model.toggleFullScreen() }
        .onTapGesture { model.togglePlay() }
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

/// The AVSampleBufferDisplayLayer the engine's pictures go to, filling the view.
struct VideoSurface: NSViewRepresentable {
    let layer: AVSampleBufferDisplayLayer

    final class Host: NSView {
        var video: AVSampleBufferDisplayLayer?
        override var isFlipped: Bool { true }
        override func layout() {
            super.layout()
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            video?.frame = bounds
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
        return v
    }

    func updateNSView(_ v: Host, context: Context) {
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
        ZStack(alignment: .topLeading) {
            ForEach(cues) { c in
                switch c {
                case .bitmap(_, let image, let rect, let canvas):
                    let k = canvas.width > 0 ? video.width / canvas.width : 1
                    Image(decorative: image, scale: 1)
                        .resizable()
                        .interpolation(.high)
                        .frame(width: rect.width * k, height: rect.height * k)
                        .position(x: video.minX + (rect.midX) * k, y: video.minY + rect.midY * k)
                case .text(_, let text, let top):
                    Text(styled(text))
                        .font(.system(size: max(16, 46 * scale), weight: .medium))
                        .foregroundStyle(.white)
                        .multilineTextAlignment(.center)
                        .shadow(color: .black.opacity(0.95), radius: 2, x: 0, y: 1)
                        .shadow(color: .black.opacity(0.6), radius: 6)
                        .padding(.horizontal, 6 * scale)
                        .frame(width: video.width * 0.86)
                        .position(x: video.midX,
                                  y: top ? video.minY + video.height * 0.1
                                         : video.maxY - video.height * (hudUp ? 0.17 : 0.08))
                        .animation(.easeOut(duration: 0.2), value: hudUp)
                }
            }
        }
        .allowsHitTesting(false)
    }

    /// The engine keeps italics as <i>…</i>; anything else tag-like is dropped.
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
    @ObservedObject var model: PlayerModel

    var body: some View {
        VStack {
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(model.title).font(.title3.weight(.semibold))
                    if let s = model.subtitle { Text(s).font(.callout).foregroundStyle(Theme.secondary) }
                }
                .padding(.horizontal, 18).padding(.vertical, 10)
                .glassPanel(cornerRadius: 14)
                Spacer()
                Button { model.window?.close() } label: {
                    Image(systemName: "xmark").font(.system(size: 14, weight: .semibold)).frame(width: 36, height: 36)
                }
                .buttonStyle(.plain)
                .glassCircle()
                .help("Close (Esc)")
            }
            .padding(.top, 34)
            .padding(.horizontal, 22)
            Spacer()
            VStack(spacing: 10) {
                Timeline(model: model)
                HStack(spacing: 14) {
                    control(model.playing ? "pause.fill" : "play.fill", size: 20, help: "Play/Pause (Space)") { model.togglePlay() }
                    control("gobackward.10", help: "Back 10 s (←)") { model.skip(seconds: -10) }
                    control("goforward.10", help: "Forward 10 s (→)") { model.skip(seconds: 10) }
                    Text("\(Format.clock(ms: model.shownMs)) / \(Format.clock(ms: model.durationMs))")
                        .font(.callout.monospacedDigit())
                        .foregroundStyle(Theme.secondary)
                    Spacer()
                    if model.next != nil {
                        control("forward.end.fill", help: "Next Episode") { model.playNext() }
                    }
                    control("speaker.wave.2", help: "Audio (A)") { model.showAudio.toggle(); model.showSubtitles = false }
                        .popover(isPresented: $model.showAudio, arrowEdge: .top) {
                            TrackList(title: "Audio", tracks: model.audioTracks, selected: model.audioID, allowOff: false) {
                                if let t = $0 { model.selectAudio(t) }
                                model.showAudio = false
                            }
                        }
                    control(model.textID == nil ? "captions.bubble" : "captions.bubble.fill", help: "Subtitles (S)") {
                        model.showSubtitles.toggle(); model.showAudio = false
                    }
                    .popover(isPresented: $model.showSubtitles, arrowEdge: .top) {
                        TrackList(title: "Subtitles", tracks: model.textTracks, selected: model.textID, allowOff: true) {
                            model.selectSubtitle($0)
                            model.showSubtitles = false
                        }
                    }
                    HStack(spacing: 6) {
                        Button { model.toggleMute() } label: {
                            Image(systemName: volumeSymbol).frame(width: 20)
                        }
                        .buttonStyle(.plain)
                        .help("Mute (M)")
                        Slider(value: Binding(get: { Double(model.muted ? 0 : model.volume) },
                                              set: { model.setVolume(Float($0)) }), in: 0...1)
                            .frame(width: 90)
                            .controlSize(.small)
                    }
                    control(model.isFullScreen ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right",
                            help: "Full Screen (F)") { model.toggleFullScreen() }
                }
            }
            .padding(.horizontal, 22)
            .padding(.vertical, 16)
            .glassPanel(cornerRadius: 22)
            .padding(.horizontal, 22)
            .padding(.bottom, 20)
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
                .frame(width: 34, height: 34)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(help)
    }
}

/// The scrubbing bar: drag to see keyframes live, let go to play from there.
private struct Timeline: View {
    @ObservedObject var model: PlayerModel
    @State private var hoverX: CGFloat?

    var body: some View {
        GeometryReader { g in
            let w = max(1, g.size.width)
            let total = Double(max(1, model.durationMs))
            let played = CGFloat(Double(model.shownMs) / total) * w
            let loaded = CGFloat(Double(model.bufferedMs) / total) * w
            ZStack(alignment: .leading) {
                Capsule().fill(.white.opacity(0.18)).frame(height: 5)
                Capsule().fill(.white.opacity(0.32)).frame(width: min(w, max(0, loaded)), height: 5)
                Capsule().fill(Theme.accent).frame(width: min(w, max(0, played)), height: 5)
                Circle().fill(.white)
                    .frame(width: model.scrubMs != nil ? 16 : 12, height: model.scrubMs != nil ? 16 : 12)
                    .shadow(radius: 3)
                    .offset(x: min(w, max(0, played)) - (model.scrubMs != nil ? 8 : 6))
                if let x = hoverX, model.scrubMs == nil {
                    Text(Format.clock(ms: Int64(Double(x / w) * total)))
                        .font(.caption.monospacedDigit())
                        .padding(.horizontal, 6).padding(.vertical, 2)
                        .glassPanel(cornerRadius: 6)
                        .offset(x: min(max(0, x - 24), w - 52), y: -22)
                }
            }
            .frame(height: 22)
            .contentShape(Rectangle())
            .gesture(DragGesture(minimumDistance: 0)
                .onChanged { v in model.scrub(toMs: Int64(Double(min(max(0, v.location.x), w) / w) * total)) }
                .onEnded { _ in model.endScrub() })
            .onContinuousHover { phase in
                switch phase {
                case .active(let p): hoverX = p.x
                case .ended: hoverX = nil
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
                Image(systemName: "checkmark").opacity(on ? 1 : 0).foregroundStyle(Theme.accent)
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
                    }
                    .buttonStyle(.plain)
                    .glassPanel(cornerRadius: 14)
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
                Text("UP NEXT").font(.caption.weight(.bold)).tracking(1).foregroundStyle(Theme.accentHi)
                Text(next.episodeCode).font(.caption.monospacedDigit()).foregroundStyle(Theme.secondary)
                Text(next.title).font(.headline).lineLimit(2).frame(maxWidth: 220, alignment: .leading)
                HStack {
                    Button { model.playNext() } label: {
                        Label(model.upNextCountdown.map { "Play in \($0)" } ?? "Play", systemImage: "play.fill")
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(Theme.accent)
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
            if model.networkTrouble {
                Text("The network is slow — still trying…").font(.callout).foregroundStyle(Theme.secondary)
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
