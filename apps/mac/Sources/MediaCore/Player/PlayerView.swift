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
