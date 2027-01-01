import AppKit
import SwiftUI

/// Everything drawn over the picture. Each part reads only what it shows, so a tick of the clock
/// redraws the timeline and nothing else.
struct PlayerOverlay: View {
    let model: PlayerModel

    var body: some View {
        ZStack {
            Subtitles(model: model)
            Status(model: model)
            HUD(model: model)
            Overlays(model: model)
            SwitchError(model: model)
            StatsPanel(model: model)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .coordinateSpace(.named(ClickAreas.space))
        .ignoresSafeArea()
    }
}

/// The SwiftUI controls over the picture. A hosting view takes every click inside it, even where
/// nothing is drawn; this one takes only those on a control (`takesClicks`), and the rest reach
/// the picture.
final class PlayerControlsHost: NSHostingView<AnyView> {
    private final class Areas { var rects: [CGRect] = [] }
    private let areas: Areas

    init(model: PlayerModel, app: AppModel) {
        let areas = Areas()
        self.areas = areas
        super.init(rootView: AnyView(
            PlayerOverlay(model: model)
                .onPreferenceChange(ClickAreas.self) { rects in
                    MainActor.assumeIsolated { areas.rects = rects }
                }
                .environmentObject(app)
        ))
        // The window's size is the window's business.
        sizingOptions = []
    }

    @available(*, unavailable)
    required init(rootView: AnyView) { fatalError("use init(model:app:)") }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("not from a nib") }

    override var mouseDownCanMoveWindow: Bool { false }

    override func hitTest(_ point: NSPoint) -> NSView? {
        let place = convert(point, from: superview)
        return areas.rects.contains { $0.contains(place) } ? super.hitTest(point) : nil
    }
}

/// Where the controls on screen are.
struct ClickAreas: PreferenceKey {
    static let space = "player"
    static let defaultValue: [CGRect] = []
    static func reduce(value: inout [CGRect], nextValue: () -> [CGRect]) { value += nextValue() }
}

extension View {
    /// Clicks here are for this control, not for the picture behind it.
    func takesClicks(_ takes: Bool = true) -> some View {
        background(GeometryReader { place in
            Color.clear.preference(key: ClickAreas.self,
                                   value: takes ? [place.frame(in: .named(ClickAreas.space))] : [])
        })
    }
}

private struct Subtitles: View {
    let model: PlayerModel
    var body: some View {
        GeometryReader { place in
            SubtitleOverlay(cues: model.cues, video: PlayerVideoView.fit(model.videoSize, in: place.size),
                            hudUp: model.hudVisible)
        }
        .allowsHitTesting(false)
    }
}

/// Loading, or what went wrong.
private struct Status: View {
    let model: PlayerModel

    var body: some View {
        if let message = model.error {
            VStack(spacing: 14) {
                Image(systemName: "exclamationmark.triangle.fill").font(.largeTitle).foregroundStyle(.orange)
                Text("Can't Play This").font(.title2.weight(.semibold))
                Text(message).foregroundStyle(Theme.secondary).multilineTextAlignment(.center).frame(maxWidth: 420)
                Button("Close") { model.window?.close() }.keyboardShortcut(.cancelAction)
            }
            .padding(30)
            .glassPanel(cornerRadius: 20)
            .takesClicks()
        } else if model.phase == "opening" || model.phase == "buffering" || model.networkTrouble {
            VStack(spacing: 14) {
                ProgressView().controlSize(.large)
                if model.networkTrouble || model.filmLate {
                    Text(model.filmLate ? "Waiting for the internet · Still trying…" : "The network is slow · Still trying…")
                        .font(.callout).foregroundStyle(Theme.secondary)
                } else if model.tooHeavy {
                    Text("This film is a bit heavy for your connection · Loading more so it plays smoothly")
                        .font(.callout).foregroundStyle(Theme.secondary).multilineTextAlignment(.center).frame(maxWidth: 420)
                }
            }
            .padding(24)
            .glassPanel(cornerRadius: 18)
            // Above the play button, which stays usable meanwhile.
            .offset(y: model.hudVisible ? -110 : 0)
            .allowsHitTesting(false)
        }
    }
}

/// The next episode or another copy didn't come; what was playing goes on.
private struct SwitchError: View {
    let model: PlayerModel

    var body: some View {
        if let message = model.nextError ?? model.copyError {
            HStack(spacing: 12) {
                Text(message)
                if model.nextError != nil { Button("Retry") { model.playNext() } }
                Button("Dismiss") {
                    model.nextError = nil
                    model.copyError = nil
                }
            }
            .padding(12)
            .glassPanel(cornerRadius: 14)
            .takesClicks()
            .padding(.top, 64)
            .frame(maxHeight: .infinity, alignment: .top)
        }
    }
}

private struct StatsPanel: View {
    let model: PlayerModel
    var body: some View {
        if model.showStats {
            Text(pretty(model.stats))
                .font(.system(size: 11, design: .monospaced))
                .padding(12)
                .glassPanel(cornerRadius: 10)
                .padding(.top, 60)
                .padding(.leading, 22)
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .allowsHitTesting(false)
        }
    }

    private func pretty(_ text: String) -> String {
        guard let d = text.data(using: .utf8),
              let o = (try? JSONSerialization.jsonObject(with: d)) as? [String: Any] else { return text }
        return o.keys.sorted().map { key in "\(key): \(o[key].map { value in "\(value)" } ?? "")" }
            .joined(separator: "\n")
    }
}
