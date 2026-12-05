import SwiftUI

enum Route: Hashable {
    case item(String)
}

/// The library window: sidebar, toolbar with search, and the selected place.
struct MainView: View {
    @EnvironmentObject private var app: AppModel
    @State private var place: Place? = .home
    @State private var query = ""
    @State private var path = NavigationPath()

    var body: some View {
        NavigationSplitView {
            List(selection: $place) {
                Section {
                    ForEach([Place.home, .movies, .shows]) { p in
                        SidebarRow(place: p, selected: place == p).tag(Place?.some(p))
                    }
                }
                if app.isAdmin {
                    Section("Admin") {
                        ForEach([Place.downloads, .devices, .server]) { p in
                            SidebarRow(place: p, selected: place == p).tag(Place?.some(p))
                        }
                    }
                }
            }
            .listStyle(.sidebar)
            .tint(Color(white: 0.34)) // neutral graphite selection, not the system accent
            .safeAreaInset(edge: .top) {
                Wordmark(size: 12).frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal, 18).padding(.vertical, 10)
            }
            .safeAreaInset(edge: .bottom) {
                ConnectionPill().frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal, 10).padding(.bottom, 10)
            }
            .navigationSplitViewColumnWidth(min: 190, ideal: 220, max: 280)
        } detail: {
            NavigationStack(path: $path) {
                Group {
                    if !query.trimmingCharacters(in: .whitespaces).isEmpty {
                        SearchView(query: query)
                    } else {
                        switch place ?? .home {
                        case .home: HomeView()
                        case .movies: LibraryView(kind: .movies)
                        case .shows: LibraryView(kind: .shows)
                        case .downloads: DownloadsView()
                        case .devices: DevicesView()
                        case .server: ServerView()
                        }
                    }
                }
                .navigationDestination(for: Route.self) { r in
                    switch r {
                    case .item(let id): DetailView(id: id)
                    }
                }
            }
            .background(Theme.background)
        }
        .searchable(text: $query, placement: .toolbar, prompt: "Films, shows and people")
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button { app.reload() } label: { Label("Refresh", systemImage: "arrow.clockwise") }
                    .help("Load the library again (⌘R)")
            }
        }
        .onChange(of: place) { path = NavigationPath() }
        .onChange(of: app.isAdmin) { if !app.isAdmin, place?.adminOnly == true { place = .home } }
    }
}

/// A sidebar entry whose icon stays monochrome white/grey, whatever accent colour macOS is set to.
struct SidebarRow: View {
    let place: Place
    let selected: Bool

    var body: some View {
        Label {
            Text(place.title)
        } icon: {
            Image(systemName: place.symbol)
                .symbolRenderingMode(.monochrome)
                .foregroundStyle(selected ? Theme.paper : Theme.secondary)
        }
    }
}

/// The server's name with a light that says whether it answers (foot of the sidebar), plus profile switcher.
struct ConnectionPill: View {
    @EnvironmentObject private var app: AppModel

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if app.profiles.count > 1 {
                Menu {
                    ForEach(app.profiles) { p in
                        Button {
                            app.selectProfile(p.id)
                        } label: {
                            if p.id == app.profileID {
                                Label(p.name, systemImage: "checkmark")
                            } else {
                                Text(p.name)
                            }
                        }
                    }
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "person.circle")
                            .symbolRenderingMode(.monochrome)
                            .foregroundStyle(Theme.secondary)
                        Text(app.profiles.first(where: { $0.id == app.profileID })?.name ?? "Default")
                            .font(.callout.weight(.medium))
                            .foregroundStyle(Theme.paper)
                        Spacer()
                        Image(systemName: "chevron.up.chevron.down")
                            .font(.caption2)
                            .foregroundStyle(Theme.tertiary)
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                    .background(Theme.surface, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .menuStyle(.borderlessButton)
            }
            HStack(spacing: 7) {
                Circle()
                    .fill(app.serverReachable ? Color.green : Color.orange)
                    .frame(width: 7, height: 7)
                    .shadow(color: (app.serverReachable ? Color.green : Color.orange).opacity(0.7), radius: 3)
                Text(app.serverName.isEmpty ? "Media Core" : app.serverName)
                    .font(.callout.weight(.medium))
                if app.isAdmin {
                    Text("ADMIN").font(.system(size: 9, weight: .bold)).tracking(0.6).foregroundStyle(Theme.secondary)
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 4)
            .help(app.serverReachable ? "Connected to \(app.api?.base.absoluteString ?? "")" : "The server isn't answering")
        }
        .task(id: app.reloadToken) { await app.refreshProfiles() }
    }
}

/// Opens a player window.
struct PlayAction {
    let open: OpenWindowAction
    func callAsFunction(_ id: String, from startMs: Int64? = nil) {
        open(id: "player", value: PlayRequest(itemID: id, startMs: startMs))
    }
}

extension View {
    /// Loads `load` when shown, when the library is refreshed, and reports failures.
    func reloading(_ app: AppModel, _ load: @escaping () async throws -> Void) -> some View {
        task(id: app.reloadToken) {
            do { try await load(); app.serverReachable = true } catch is CancellationError {
            } catch { app.handle(error) }
        }
    }
}
