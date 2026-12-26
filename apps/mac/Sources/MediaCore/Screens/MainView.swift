import SwiftUI

/// The library window: macOS's own sidebar, toolbar and search field around the pages.
struct MainView: View {
    @EnvironmentObject private var app: AppModel
    @State private var navigation = LibraryNavigation()
    @State private var feed = LibraryFeed()

    var body: some View {
        NavigationSplitView {
            List(selection: $navigation.selection) {
                Section("Library") {
                    ForEach(Place.allCases) { place in
                        Label(place.title, systemImage: place.symbol).tag(place)
                    }
                }
            }
            .navigationSplitViewColumnWidth(min: 170, ideal: 200, max: 280)
        } detail: {
            NavigationStack(path: $navigation.path) {
                page
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(Theme.background)
                    .navigationDestination(for: Route.self) { route in
                        switch route {
                        case .item(let id): DetailView(id: id).background(Theme.background)
                        }
                    }
            }
            .toolbar { tools }
        }
        .searchable(text: $navigation.query, isPresented: $navigation.searching, placement: .toolbar,
                    prompt: "Films & Shows")
        .focusedSceneValue(navigation)
        .onChange(of: navigation.query) { if navigation.hasQuery { navigation.path = [] } }
        .reloading(app) {
            guard let api = app.api else { return }
            try await feed.load(api)
        }
        .task(id: app.reloadToken) { await app.refreshProfiles() }
    }

    @ViewBuilder
    private var page: some View {
        if navigation.hasQuery {
            SearchView(query: navigation.query)
        } else if let home = feed.home {
            switch navigation.place {
            case .home: HomeView(feed: home, loads: feed.loads)
            case .movies: PosterGridView(place: .movies, items: home.movies ?? [])
            case .shows: PosterGridView(place: .shows, items: home.shows ?? [])
            }
        } else if let failed = feed.failed {
            Notice(symbol: "wifi.exclamationmark", title: "Can't Load the Library", detail: failed,
                   action: ("Try Again", { app.reload() }))
        } else {
            ProgressView()
        }
    }

    @ToolbarContentBuilder
    private var tools: some ToolbarContent {
        if navigation.place == .home, !navigation.hasQuery { FlexibleToolbarSpace() }
        ToolbarItem {
            Button { app.reload() } label: { Label("Refresh", systemImage: "arrow.clockwise") }
                .help("Refresh the library (⌘R)")
        }
        if app.profiles.count > 1 {
            ToolbarItem {
                Menu {
                    Picker("Profile", selection: Binding(get: { app.profileID }, set: { app.selectProfile($0) })) {
                        ForEach(app.profiles) { Text($0.name).tag($0.id) }
                    }
                    .pickerStyle(.inline)
                } label: {
                    Label(app.profiles.first { $0.id == app.profileID }?.name ?? "Profile",
                          systemImage: "person.crop.circle")
                }
                .help("Who's watching")
            }
        }
    }
}

extension View {
    /// Loads `load` when shown, when the library is refreshed, and reports failures.
    func reloading(_ app: AppModel, _ load: @escaping () async throws -> Void) -> some View {
        task(id: app.reloadToken) {
            do { try await load(); app.serverReachable = true } catch is CancellationError {
                // View went away; ignore.
            } catch {
                app.handle(error)
                app.serverReachable = false
            }
        }
    }
}
