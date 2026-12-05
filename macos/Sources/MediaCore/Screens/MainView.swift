import SwiftUI

enum Route: Hashable {
    case item(String)
}

/// The library window: full-bleed artwork with no sidebar and no opaque top bar —
/// just a floating Liquid Glass search pill (plus compact admin/profile controls when needed).
struct MainView: View {
    @EnvironmentObject private var app: AppModel
    @State private var place: Place = .home
    @State private var query = ""
    @State private var path = NavigationPath()

    private var searching: Bool { !query.trimmingCharacters(in: .whitespaces).isEmpty }

    var body: some View {
        ZStack(alignment: .top) {
            NavigationStack(path: $path) {
                Group {
                    if searching {
                        SearchView(query: query)
                            .contentMargins(.top, 56, for: .scrollContent)
                    } else {
                        switch place {
                        case .home, .movies, .shows:
                            HomeView()
                        case .downloads:
                            DownloadsView().contentMargins(.top, 56, for: .scrollContent)
                        case .devices:
                            DevicesView().contentMargins(.top, 56, for: .scrollContent)
                        case .server:
                            ServerView().contentMargins(.top, 56, for: .scrollContent)
                        }
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(Theme.background)
                .toolbar(.hidden, for: .windowToolbar)
                .navigationDestination(for: Route.self) { r in
                    switch r {
                    case .item(let id):
                        DetailView(id: id)
                            .navigationBarBackButtonHidden(true)
                            .toolbar(.hidden, for: .windowToolbar)
                    }
                }
            }
            .ignoresSafeArea(edges: .top)

            floatingTopBar
                .ignoresSafeArea(edges: .top)
        }
        .background(Theme.background.ignoresSafeArea())
        .onChange(of: place) { path = NavigationPath() }
        .onChange(of: query) { if searching, !path.isEmpty { path = NavigationPath() } }
        .onChange(of: app.isAdmin) { if !app.isAdmin, place.adminOnly { place = .home } }
        .task(id: app.reloadToken) { await app.refreshProfiles() }
    }

    /// Transparent Liquid Glass controls floating over the top of the window (clear of traffic lights).
    private var floatingTopBar: some View {
        HStack(spacing: 10) {
            if !path.isEmpty {
                Button {
                    path.removeLast()
                } label: {
                    Image(systemName: "chevron.left")
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(Theme.paper)
                        .frame(width: 32, height: 32)
                        .glassCircle()
                }
                .buttonStyle(.plain)
                .help("Back")
            } else if app.isAdmin {
                adminSwitcher
            }

            Spacer(minLength: 12)

            if app.profiles.count > 1 {
                profileMenu
            }

            searchPill

            Button { app.reload() } label: {
                Image(systemName: "arrow.clockwise")
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(Theme.paper)
                    .frame(width: 32, height: 32)
                    .glassCircle()
            }
            .buttonStyle(.plain)
            .help("Refresh library (⌘R)")
        }
        .padding(.leading, 82)
        .padding(.trailing, 18)
        .padding(.top, 10)
    }

    private var adminSwitcher: some View {
        HStack(spacing: 2) {
            ForEach([Place.home, .downloads, .devices, .server]) { p in
                let active = !searching && place == p
                Button {
                    query = ""
                    place = p
                } label: {
                    Text(p == .devices ? "Devices" : p.title)
                        .font(.callout.weight(active ? .semibold : .medium))
                        .foregroundStyle(active ? Theme.ink : Theme.paper.opacity(0.88))
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(active ? Theme.paper : Color.clear, in: Capsule())
                }
                .buttonStyle(.plain)
            }
        }
        .padding(3)
        .glassCapsule()
    }

    private var searchPill: some View {
        HStack(spacing: 7) {
            Image(systemName: "magnifyingglass")
                .font(.system(size: 12.5, weight: .medium))
                .foregroundStyle(Theme.paper.opacity(0.75))
            TextField("Search films & shows", text: $query)
                .textFieldStyle(.plain)
                .font(.callout)
                .foregroundStyle(Theme.paper)
                .frame(width: 190)
            if !query.isEmpty {
                Button { query = "" } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 13))
                        .foregroundStyle(Theme.secondary)
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 7)
        .glassCapsule()
    }

    private var profileMenu: some View {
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
            HStack(spacing: 5) {
                Image(systemName: "person.fill")
                    .font(.system(size: 11.5))
                Text(app.profiles.first(where: { $0.id == app.profileID })?.name ?? "Default")
                    .font(.callout.weight(.medium))
            }
            .foregroundStyle(Theme.paper)
            .padding(.horizontal, 12)
            .padding(.vertical, 6.5)
            .glassCapsule()
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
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
                // View went away; ignore.
            } catch {
                app.handle(error)
                app.serverReachable = false
            }
        }
    }
}
