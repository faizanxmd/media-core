import SwiftUI

/// A film or show: backdrop, Play, details, cast, seasons and episodes. While it is open, what
/// Play would start is made ready (`HeadStarts`), so the player starts at once.
struct DetailView: View {
    @EnvironmentObject private var app: AppModel
    @Environment(\.openWindow) private var openWindow
    let id: String
    @State private var page: ItemPage?
    @State private var failed: String?
    @State private var season: String?
    @State private var showSpecs = false
    /// Whether the page is on screen: a load that finishes after leaving starts no warm-up.
    @State private var visible = true
    /// This page's claim on its head start, let go when it leaves.
    @State private var warmOwner = UUID()

    private var item: Item? { page?.item }
    /// What Play starts: the film, or the show's episode in progress or next.
    private var playTarget: Item? {
        guard let item else { return nil }
        return item.isPlayable ? item : page?.up_next
    }

    var body: some View {
        Group {
            if let item {
                ScrollView {
                    VStack(alignment: .leading, spacing: 30) {
                        header(item)
                        if let cast = item.meta?.cast, !cast.isEmpty {
                            CastStrip(people: cast)
                        }
                        if item.isShow, let seasons = item.seasons, !seasons.isEmpty {
                            seasonsSection(seasons)
                        }
                    }
                    .padding(.bottom, 36)
                }
                .ignoresSafeArea(edges: .top)
                .sheet(isPresented: $showSpecs) { SpecsSheet(item: specsItem(item)) }
            } else if let failed {
                Notice(symbol: "exclamationmark.triangle", title: "Can't Open This", detail: failed)
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .reloading(app) {
            guard let api = app.api else { return }
            do {
                page = try await api.item(id)
                failed = nil
                if season == nil { season = defaultSeason() }
                giveHeadStart()
            } catch {
                failed = error.localizedDescription
                throw error
            }
        }
        .onAppear { visible = true }
        .onDisappear {
            visible = false
            HeadStarts.shared.release(owner: warmOwner)
        }
    }

    private func specsItem(_ i: Item) -> Item { i.info != nil ? i : (playTarget ?? i) }

    private func defaultSeason() -> String? {
        guard let item, item.isShow else { return nil }
        if let n = page?.up_next?.season, let s = item.seasons?.first(where: { $0.season == n }) { return s.id }
        return item.seasons?.first?.id
    }

    private func giveHeadStart() {
        guard visible, let t = playTarget else { return }
        PlayerModel.giveHeadStart(app: app, item: t, owner: warmOwner)
    }

    private func play(_ t: Item, fromStart: Bool = false) {
        PlayAction(open: openWindow)(t.id, from: fromStart ? 0 : nil)
    }

    // ---- header ----

    @ViewBuilder
    private func header(_ item: Item) -> some View {
        ZStack(alignment: .bottomLeading) {
            RemoteImage(url: app.api?.image(item.meta?.backdrop, size: "original"), alignment: .top)
                .frame(height: 520)
                .frame(maxWidth: .infinity)
                .clipped()
                .overlay(LinearGradient(colors: [.clear, Theme.background.opacity(0.7), Theme.background],
                                        startPoint: .init(x: 0.5, y: 0.35), endPoint: .bottom))
                .overlay(LinearGradient(colors: [Theme.background.opacity(0.9), .clear],
                                        startPoint: .leading, endPoint: .init(x: 0.65, y: 0.5)))
            HStack(alignment: .bottom, spacing: 28) {
                RemoteImage(url: app.api?.image(item.meta?.poster, size: "w342"))
                    .frame(width: 180, height: 270)
                    .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(Theme.hairline))
                    .shadow(color: .black.opacity(0.5), radius: 20, y: 10)
                VStack(alignment: .leading, spacing: 12) {
                    if let logo = app.api?.image(item.meta?.logo, size: "w500") {
                        RemoteImage(url: logo, contentMode: .fit, placeholder: false)
                            .frame(maxWidth: 420, maxHeight: 130, alignment: .bottomLeading)
                    } else {
                        Text(item.displayTitle).font(.system(size: 42, weight: .bold)).lineLimit(2)
                    }
                    metaRow(item)
                    if let tag = item.meta?.tagline, !tag.isEmpty {
                        Text(tag).font(.title3).italic().foregroundStyle(Theme.secondary)
                    }
                    if let o = item.meta?.overview, !o.isEmpty {
                        Text(o).foregroundStyle(Theme.secondary).lineSpacing(2)
                            .frame(maxWidth: 640, alignment: .leading)
                            .textSelection(.enabled)
                    }
                    credits(item)
                    actions(item)
                }
            }
            .padding(.horizontal, 36)
            .padding(.top, 64)
            .padding(.bottom, 24)
        }
    }

    private func metaRow(_ item: Item) -> some View {
        HStack(spacing: 10) {
            if let y = item.displayYear { Text(String(y)) }
            if let r = item.meta?.runtime, r > 0 { Text(Format.runtime(minutes: r)) }
            if let c = item.meta?.cert, !c.isEmpty {
                Text(c).font(.caption.weight(.semibold)).padding(.horizontal, 5).padding(.vertical, 1)
                    .overlay(RoundedRectangle(cornerRadius: 3).strokeBorder(Theme.tertiary))
            }
            if let r = item.meta?.rating, r > 0 {
                Label(String(format: "%.1f", r), systemImage: "star.fill").labelStyle(.titleAndIcon)
            }
            ForEach((specsItem(item)).badges, id: \.self) { Badge(text: $0) }
            if let g = item.meta?.genres, !g.isEmpty { Text(g.prefix(3).joined(separator: ", ")) }
        }
        .font(.callout.monospacedDigit())
        .foregroundStyle(Theme.secondary)
    }

    @ViewBuilder
    private func credits(_ item: Item) -> some View {
        if let d = item.meta?.director, !d.isEmpty {
            (Text("Directed by ").foregroundStyle(Theme.tertiary) + Text(d.joined(separator: ", ")))
                .font(.callout)
        }
    }

    private func actions(_ item: Item) -> some View {
        HStack(spacing: 12) {
            if let t = playTarget {
                Button { play(t) } label: {
                    Label(playLabel(t, show: item.isShow), systemImage: "play.fill").frame(minWidth: 110)
                }
                .buttonStyle(.primaryPill)
                .keyboardShortcut(.defaultAction)
                if t.inProgress {
                    Button { play(t, fromStart: true) } label: { Label("Start Over", systemImage: "backward.end.fill") }
                        .buttonStyle(.graphitePill)
                }
            }
            Button { toggleWatched(item) } label: {
                Label(item.watched ? "Watched" : "Mark Watched",
                      systemImage: item.watched ? "checkmark.circle.fill" : "checkmark.circle")
            }
            .buttonStyle(.graphitePill)
            if specsItem(item).info != nil {
                Button { showSpecs = true } label: { Label("Technical Details", systemImage: "info.circle") }
                    .buttonStyle(.graphitePill)
            }
        }
        .padding(.top, 6)
    }

    private func playLabel(_ t: Item, show: Bool) -> String {
        let verb = t.inProgress ? "Resume" : "Play"
        return show ? "\(verb) \(t.episodeCode)" : verb
    }

    private func toggleWatched(_ item: Item) {
        Task {
            guard let api = app.api else { return }
            do {
                if let updated = try await api.setWatched(item.id, !item.watched) { page?.item = updated }
                if let p = try? await api.item(id) { page = p }
                giveHeadStart()
            } catch { app.handle(error) }
        }
    }

    // ---- seasons ----

    @ViewBuilder
    private func seasonsSection(_ seasons: [Item]) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text("Episodes").font(.title3.weight(.semibold))
                Spacer()
                if seasons.count > 1 {
                    Picker("Season", selection: Binding(get: { season ?? seasons[0].id }, set: { season = $0 })) {
                        ForEach(seasons) { s in Text(s.season.map { "Season \($0)" } ?? s.title).tag(s.id) }
                    }
                    .pickerStyle(.menu)
                    .fixedSize()
                }
            }
            let current = seasons.first { $0.id == season } ?? seasons[0]
            LazyVStack(spacing: 10) {
                ForEach(current.episodes ?? []) { e in EpisodeRow(episode: e) { play(e) } }
            }
        }
        .padding(.horizontal, 36)
    }
}

struct EpisodeRow: View {
    @EnvironmentObject private var app: AppModel
    let episode: Item
    let play: () -> Void
    @State private var hover = false

    var body: some View {
        Button(action: play) {
            HStack(alignment: .top, spacing: 16) {
                RemoteImage(url: app.api?.image(episode.meta?.still?.isEmpty == false ? episode.meta?.still : episode.meta?.backdrop,
                                                size: "w500"))
                    .frame(width: 208, height: 117)
                    .overlay(alignment: .bottom) {
                        if episode.progress > 0 { ProgressLine(value: episode.progress).padding(8) }
                    }
                    .overlay {
                        Image(systemName: "play.fill").font(.title3).frame(width: 40, height: 40)
                            .glassCircle().opacity(hover ? 1 : 0)
                    }
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                VStack(alignment: .leading, spacing: 5) {
                    HStack {
                        Text("\(episode.episode ?? 0). \(episode.title)").font(.headline).lineLimit(1)
                        if episode.watched {
                            Image(systemName: "checkmark.circle.fill").foregroundStyle(Theme.paper)
                        }
                        Spacer()
                        if episode.durationMs > 0 {
                            Text(Format.runtime(minutes: Int(episode.durationMs / 60_000)))
                                .font(.callout.monospacedDigit()).foregroundStyle(Theme.tertiary)
                        }
                    }
                    if let o = episode.meta?.overview, !o.isEmpty {
                        Text(o).font(.callout).foregroundStyle(Theme.secondary).lineLimit(3)
                    }
                }
            }
            .padding(10)
            .background(hover ? Theme.raised : Theme.surface.opacity(0.6),
                        in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hover = $0 }
    }
}

struct CastStrip: View {
    @EnvironmentObject private var app: AppModel
    let people: [Person]

    var body: some View {
        Shelf(title: "Cast") {
            ForEach(people.prefix(24)) { p in
                VStack(spacing: 6) {
                    RemoteImage(url: app.api?.image(p.photo, size: "w185"), alignment: .top)
                        .frame(width: 92, height: 92)
                        .clipShape(Circle())
                        .overlay(Circle().strokeBorder(Theme.hairline))
                        .overlay {
                            if p.photo?.isEmpty != false {
                                Text(initials(p.name)).font(.title3.weight(.semibold)).foregroundStyle(Theme.secondary)
                            }
                        }
                    Text(p.name).font(.caption.weight(.medium)).lineLimit(1)
                    Text(p.role ?? "").font(.caption2).foregroundStyle(Theme.tertiary).lineLimit(1)
                }
                .frame(width: 104)
            }
        }
    }

    private func initials(_ s: String) -> String {
        s.split(separator: " ").prefix(2).compactMap(\.first).map(String.init).joined()
    }
}

/// Technical details: picture, sound, subtitles, size.
struct SpecsSheet: View {
    @Environment(\.dismiss) private var dismiss
    let item: Item

    var body: some View {
        let i = item.info
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text("Technical Details").font(.title2.weight(.semibold))
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            Grid(alignment: .leading, horizontalSpacing: 18, verticalSpacing: 10) {
                row("Resolution", i?.res)
                row("Aspect ratio", aspectRatio)
                row("Dynamic range", i?.hdr?.isEmpty == false ? i?.hdr : "SDR")
                row("Video codec", i?.vcodec)
                row("Bit depth", bitDepth)
                row("Frame rate", i?.fps.map(Self.fps))
                row("Bitrate", i?.mbps.map { String(format: "%.1f Mbit/s", $0) })
                row("Audio", i?.audio)
                row("Duration", i?.dur.map { Format.clock(ms: Int64($0 * 1000)) })
                row("File size", item.size.map(Format.bytes))
            }
            if let t = i?.tracks, !t.isEmpty {
                section("Sound tracks", t)
            }
            if let s = i?.subs, !s.isEmpty {
                section("Subtitles", s)
            }
        }
        .padding(24)
        .frame(width: 520)
        .font(.callout.monospacedDigit())
    }

    /// A frame rate as films are labelled: 23.976, 29.97, 24, 25 and 59.94 fps (up to three
    /// decimals, trailing zeros dropped), not rounded to two significant digits.
    static func fps(_ f: Double) -> String {
        guard f.isFinite, f > 0 else { return "" }
        var s = String(format: "%.3f", f)
        while s.hasSuffix("0") { s.removeLast() }
        if s.hasSuffix(".") { s.removeLast() }
        return "\(s) fps"
    }

    private var aspectRatio: String? {
        guard let i = item.info else { return nil }
        let ratio: Double?
        if let ar = i.ar, ar > 0 {
            ratio = ar
        } else if let w = i.w, let h = i.h, w > 0, h > 0 {
            ratio = Double(w) / Double(h)
        } else {
            ratio = nil
        }
        return ratio.map { String(format: "%.2f : 1", $0) }
    }

    private var bitDepth: String? {
        guard let b = item.info?.vbits, b > 0 else { return nil }
        return "\(b)-bit"
    }

    @ViewBuilder
    private func row(_ k: String, _ v: String?) -> some View {
        if let v, !v.isEmpty {
            GridRow {
                Text(k).foregroundStyle(Theme.tertiary)
                Text(v).textSelection(.enabled)
            }
        }
    }

    private func section(_ title: String, _ lines: [String]) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.headline)
            ForEach(Array(lines.enumerated()), id: \.offset) { _, l in
                Text(l).foregroundStyle(Theme.secondary)
            }
        }
    }
}
