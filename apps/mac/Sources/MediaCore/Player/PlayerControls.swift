import SwiftUI

/// The player's controls: volume on top, play and skip in the middle, title, tracks and timeline
/// below. Closing, minimizing and full screen are the window's own buttons.
struct HUD: View {
    @AppStorage("accent") private var accent = BrandAccent.neutral
    @Bindable var model: PlayerModel

    var body: some View {
        ZStack {
            // Edge scrims so white controls stay legible on bright scenes.
            VStack(spacing: 0) {
                LinearGradient(colors: [.black.opacity(0.5), .clear], startPoint: .top, endPoint: .bottom)
                    .frame(height: 110)
                Spacer()
                LinearGradient(colors: [.clear, .black.opacity(0.7)], startPoint: .top, endPoint: .bottom)
                    .frame(height: 190)
            }
            .allowsHitTesting(false)

            if model.error == nil {
                HStack(spacing: 40) {
                    transport("gobackward.10", size: 22, box: 54, help: "Back 10 s (←)") { model.skip(seconds: -10) }
                    transport(model.playing ? "pause.fill" : "play.fill", size: 30, box: 72, help: "Play/Pause (Space)") { model.togglePlay() }
                    transport("goforward.10", size: 22, box: 54, help: "Forward 10 s (→)") { model.skip(seconds: 10) }
                }
            }

            VStack(spacing: 12) {
                HStack(spacing: 8) {
                    Spacer()
                    if !model.isFullScreen { float }
                    volume
                }
                Spacer()
                HStack(alignment: .bottom) {
                    titles
                    Spacer()
                    tracks
                }
                TimelineBar(model: model)
                    .takesClicks(model.hudVisible)
            }
            .padding(.top, 36)
            .padding(.horizontal, 22)
            .padding(.bottom, 20)
        }
        .foregroundStyle(.white)
        .opacity(model.hudVisible ? 1 : 0)
        .allowsHitTesting(model.hudVisible)
        .animation(.easeInOut(duration: 0.25), value: model.hudVisible)
    }

    private var float: some View {
        control(model.isFloatingOnTop ? "pin.fill" : "pin", size: 12, help: "Float on Top (⌥⌘P)") {
            model.perform(.floatOnTop)
        }
        .accessibilityAddTraits(model.isFloatingOnTop ? .isSelected : [])
        .glassPanel(cornerRadius: 16)
        .takesClicks(model.hudVisible)
    }

    private var volume: some View {
        HStack(spacing: 8) {
            Slider(value: Binding(get: { Double(model.muted ? 0 : model.volume) },
                                  set: { model.setVolume(Float($0)) }), in: 0...1)
                .frame(width: 104)
                .controlSize(.small)
                .tint(accent.ink)
                .accessibilityLabel("Volume")
            Button { model.toggleMute() } label: {
                Image(systemName: volumeSymbol)
                    .font(.system(size: 13, weight: .semibold))
                    .frame(width: 22, height: 22)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .focusEffectDisabled()
            .help("Mute (M)")
            .accessibilityLabel("Mute")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 7)
        .glassPanel(cornerRadius: 18)
        .takesClicks(model.hudVisible)
    }

    private var titles: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(model.title)
                .font(.system(size: 22, weight: .bold))
                .lineLimit(1)
            if let s = model.subtitle {
                Text(s).font(.callout).foregroundStyle(.white.opacity(0.72)).lineLimit(1)
            }
            if let s = model.outageNote {
                Text(s).font(.callout).foregroundStyle(.white.opacity(0.72))
            }
        }
        .allowsHitTesting(false)
    }

    private var tracks: some View {
        HStack(spacing: 4) {
            control(model.textID == nil ? "captions.bubble" : "captions.bubble.fill", size: 15, help: "Subtitles (S)") {
                model.perform(.subtitles)
            }
            .popover(isPresented: $model.showSubtitles, arrowEdge: .top) {
                TrackList(title: "Subtitles", tracks: model.textTracks, selected: model.textID, allowOff: true) {
                    model.selectSubtitle($0)
                    model.showSubtitles = false
                }
            }

            control("waveform", size: 15, help: "Audio (A)") { model.perform(.audio) }
                .popover(isPresented: $model.showAudio, arrowEdge: .top) {
                    TrackList(title: "Audio", tracks: model.audioTracks, selected: model.audioID, allowOff: false) {
                        if let t = $0 { model.selectAudio(t) }
                        model.showAudio = false
                    }
                }

            if model.copies.count > 1 {
                control("rectangle.stack", size: 15, help: "Quality") { model.perform(.copies) }
                    .popover(isPresented: $model.showCopies, arrowEdge: .top) {
                        CopyMenu(copies: model.copies, playing: model.copyID) { model.pickCopy($0) }
                    }
            }

            if model.next != nil {
                control("forward.end.fill", size: 14, help: "Next Episode") { model.playNext() }
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .glassPanel(cornerRadius: 18)
        .takesClicks(model.hudVisible)
    }

    private var volumeSymbol: String {
        if model.muted || model.volume == 0 { return "speaker.slash.fill" }
        return model.volume < 0.5 ? "speaker.wave.1.fill" : "speaker.wave.3.fill"
    }

    private func transport(_ symbol: String, size: CGFloat, box: CGFloat, help: String, _ action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: size, weight: .semibold))
                .frame(width: box, height: box)
                .glassCircle()
                .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .focusEffectDisabled()
        .help(help)
        .accessibilityLabel(help)
        .takesClicks(model.hudVisible)
    }

    private func control(_ symbol: String, size: CGFloat, help: String, _ action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: size, weight: .semibold))
                .frame(width: 32, height: 32)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .focusEffectDisabled()
        .help(help)
        .accessibilityLabel(help)
    }
}

/// Elapsed · track · -remaining: with `ScrubBar`, all that is drawn again as the film plays.
private struct TimelineBar: View {
    let model: PlayerModel

    var body: some View {
        HStack(spacing: 14) {
            time(Format.clock(ms: model.clock.shownMs)).frame(minWidth: 52, alignment: .leading)
            ScrubBar(model: model)
            time("-" + Format.clock(ms: max(0, model.clock.durationMs - model.clock.shownMs)))
                .frame(minWidth: 56, alignment: .trailing)
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 10)
        .glassPanel(cornerRadius: 20)
    }

    private func time(_ text: String) -> some View {
        Text(text)
            .font(.caption.monospacedDigit().weight(.medium))
            .foregroundStyle(.white.opacity(0.75))
    }
}

/// The scrubbing bar: hover anywhere with the pointer for a single thumbnail preview,
/// drag/click to seek.
private struct ScrubBar: View {
    @AppStorage("accent") private var accent = BrandAccent.neutral
    let model: PlayerModel
    @State private var hoverX: CGFloat?

    var body: some View {
        GeometryReader { g in
            let w = max(1, g.size.width)
            let total = Double(max(1, model.clock.durationMs))
            let played = CGFloat(Double(model.clock.shownMs) / total) * w
            let loaded = CGFloat(Double(model.clock.bufferedMs) / total) * w
            let previewX: CGFloat? = model.clock.scrubMs != nil ? played : hoverX
            ZStack(alignment: .leading) {
                Capsule().fill(.white.opacity(0.20)).frame(height: 5)
                Capsule().fill(.white.opacity(0.34)).frame(width: min(w, max(0, loaded)), height: 5)
                Capsule().fill(accent.ink).frame(width: min(w, max(0, played)), height: 5)
                Circle().fill(accent.ink)
                    .frame(width: model.clock.scrubMs != nil ? 15 : 13, height: model.clock.scrubMs != nil ? 15 : 13)
                    .shadow(color: .black.opacity(0.5), radius: 3)
                    .offset(x: min(w, max(0, played)) - (model.clock.scrubMs != nil ? 7.5 : 6.5))

                if let px = previewX, model.clock.durationMs > 0 {
                    let targetMs = model.clock.scrubMs ?? Int64(Double(min(max(0, px), w) / w) * total)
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
            if allowOff { ChoiceRow(label: "Off", on: selected == nil) { pick(nil) } }
            ForEach(tracks) { t in
                ChoiceRow(label: t.label, on: t.id == selected, enabled: t.playable) { pick(t) }
            }
            if tracks.isEmpty && !allowOff {
                Text("No other tracks").foregroundStyle(Theme.tertiary).padding(12)
            }
        }
        .padding(.bottom, 8)
        .frame(minWidth: 280)
    }
}

private struct CopyMenu: View {
    let copies: [Item]
    let playing: String?
    let pick: (Item) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text("Quality").font(.headline).padding(.horizontal, 12).padding(.top, 10).padding(.bottom, 4)
            ForEach(copies) { copy in
                ChoiceRow(label: copy.copyName, detail: copy.copyDetail, on: copy.id == playing) { pick(copy) }
            }
        }
        .padding(.bottom, 8)
        .frame(minWidth: 280)
    }
}

/// One line of a list over the control pill, checked when it is what plays now.
private struct ChoiceRow: View {
    let label: String
    var detail = ""
    let on: Bool
    var enabled = true
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack {
                Image(systemName: "checkmark").opacity(on ? 1 : 0).foregroundStyle(.white)
                VStack(alignment: .leading, spacing: 1) {
                    Text(label).lineLimit(1)
                    if !detail.isEmpty {
                        Text(detail).font(.caption).foregroundStyle(Theme.secondary).lineLimit(1)
                    }
                }
                Spacer()
            }
            .padding(.horizontal, 12).padding(.vertical, 6)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
        .accessibilityAddTraits(on ? .isSelected : [])
    }
}

/// Skip Intro and Up Next.
struct Overlays: View {
    let model: PlayerModel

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
                    .takesClicks()
                    .transition(.opacity.combined(with: .move(edge: .trailing)))
                } else if model.upNextVisible, let n = model.next {
                    UpNextCard(model: model, next: n)
                        .takesClicks()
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
    let model: PlayerModel
    let next: Item

    var body: some View {
        HStack(spacing: 14) {
            RemoteImage(url: app.api?.image(next.widePicture, size: "w500"))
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
                    .buttonStyle(.primaryPillSmall)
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
