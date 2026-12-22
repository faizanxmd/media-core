import SwiftUI

/// Home: a full-bleed hero, then Continue Watching, Recently Added, Movies and Shows.
struct HomeView: View {
    @EnvironmentObject private var app: AppModel
    @Environment(\.openWindow) private var openWindow
    @State private var feed: HomeFeed?
    @State private var failed: String?
    /// Whether Home is on screen: a hero warm-up that finishes after leaving is not started.
    @State private var visible = true
    /// Home's claim on the hero's head start, let go when Home leaves.
    @State private var warmOwner = UUID()

    var body: some View {
        Group {
            if let feed {
                ScrollView {
                    VStack(alignment: .leading, spacing: 26) {
                        if let hero = heroItem(feed) { Hero(item: hero) }
                        if let c = feed.continue, !c.isEmpty {
                            Shelf(title: "Continue Watching") {
                                ForEach(c) { i in
                                    Button { PlayAction(open: openWindow)(i.id) } label: { WideCard(item: i) }
                                        .buttonStyle(.plain)
                                        .contextMenu { details(i) }
                                }
                            }
                        }
                        shelf("Recently Added", feed.recent)
                        shelf("Movies", feed.movies)
                        shelf("Shows", feed.shows)
                    }
                    .padding(.bottom, 32)
                }
                .ignoresSafeArea(edges: .top)
            } else if let failed {
                Notice(symbol: "wifi.exclamationmark", title: "Can't Load the Library", detail: failed,
                       action: ("Try Again", { app.reload() }))
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .reloading(app) {
            guard let api = app.api else { return }
            do { feed = try await api.home(); failed = nil } catch { if feed == nil { failed = error.localizedDescription }; throw error }
            await warmHero()
        }
        .onAppear {
            visible = true
            // Back from a film's page (which let the warm-up go): warm the hero again.
            if let id = feed.flatMap(heroItem)?.id, let i = ItemStash.shared.get(id) {
                PlayerModel.giveHeadStart(app: app, item: i, owner: warmOwner)
            }
        }
        .onDisappear {
            visible = false
            HeadStarts.shared.release(owner: warmOwner)
        }
    }

    /// Gets the hero ready to play, so its Play / Resume starts as fast as on the film's page.
    private func warmHero() async {
        guard let api = app.api, let hero = feed.flatMap(heroItem), hero.isPlayable,
              let page = try? await api.item(hero.id) else { return }
        // Left Home while asking: starting now would cancel the next screen's own warm-up.
        guard visible, !Task.isCancelled else { return }
        PlayerModel.giveHeadStart(app: app, item: page.item, owner: warmOwner)
    }

    private func heroItem(_ f: HomeFeed) -> Item? {
        let candidates = (f.continue ?? []) + (f.recent ?? [])
        return candidates.first { $0.meta?.backdrop?.isEmpty == false } ?? candidates.first
    }

    @ViewBuilder
    private func shelf(_ title: String, _ items: [Item]?) -> some View {
        if let items, !items.isEmpty {
            Shelf(title: title) {
                ForEach(items.prefix(40)) { i in
                    NavigationLink(value: Route.item(i.isEpisode ? (i.show_id ?? i.id) : i.id)) { PosterCard(item: i) }
                        .buttonStyle(.plain)
                }
            }
        }
    }

    private func details(_ i: Item) -> some View {
        NavigationLink("Details", value: Route.item(i.isEpisode ? (i.show_id ?? i.id) : i.id))
    }
}

/// The big picture at the top of Home.
struct Hero: View {
    @EnvironmentObject private var app: AppModel
    @Environment(\.openWindow) private var openWindow
    let item: Item

    var body: some View {
        ZStack(alignment: .bottomLeading) {
            RemoteImage(url: app.api?.image(item.meta?.backdrop, size: "original"), alignment: .top)
                .frame(height: 460)
                .frame(maxWidth: .infinity)
                .clipped()
                .overlay(LinearGradient(colors: [.clear, Theme.background.opacity(0.65), Theme.background],
                                        startPoint: .center, endPoint: .bottom))
                .overlay(LinearGradient(colors: [Theme.background.opacity(0.85), .clear],
                                        startPoint: .leading, endPoint: .center))
            VStack(alignment: .leading, spacing: 12) {
                if let logo = app.api?.image(item.meta?.logo, size: "w500") {
                    RemoteImage(url: logo, contentMode: .fit, placeholder: false)
                        .frame(maxWidth: 380, maxHeight: 120, alignment: .bottomLeading)
                } else {
                    Text(item.isEpisode ? (item.show ?? item.displayTitle) : item.displayTitle)
                        .font(.system(size: 44, weight: .bold))
                }
                Text(metaLine).font(.callout.monospacedDigit()).foregroundStyle(Theme.secondary)
                if let o = item.meta?.overview, !o.isEmpty {
                    Text(o).lineLimit(3).foregroundStyle(Theme.secondary).frame(maxWidth: 560, alignment: .leading)
                }
                HStack(spacing: 12) {
                    if item.isPlayable {
                        Button { PlayAction(open: openWindow)(item.id) } label: {
                            Label(item.inProgress ? "Resume" : "Play", systemImage: "play.fill").frame(minWidth: 96)
                        }
                        .buttonStyle(.primaryPill)
                        NavigationLink(value: Route.item(item.isEpisode ? (item.show_id ?? item.id) : item.id)) {
                            Label("Details", systemImage: "info.circle")
                        }
                        .buttonStyle(.graphitePill)
                    } else {
                        NavigationLink(value: Route.item(item.id)) {
                            Label("Open", systemImage: "play.fill").frame(minWidth: 96)
                        }
                        .buttonStyle(.primaryPill)
                    }
                }
                .padding(.top, 4)
            }
            .padding(.horizontal, 36)
            .padding(.bottom, 28)
        }
    }

    private var metaLine: String {
        var parts: [String] = []
        if item.isEpisode { parts.append(item.episodeCode) }
        if let y = item.displayYear { parts.append(String(y)) }
        if let r = item.meta?.runtime, r > 0 { parts.append(Format.runtime(minutes: r)) }
        parts += item.badges
        return parts.joined(separator: "  ·  ")
    }
}
