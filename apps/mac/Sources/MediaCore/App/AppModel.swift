import AppKit
import Foundation
import SwiftUI

/// Where the app is with its server: finding one, pairing, or ready.
enum Connection: Equatable {
    case starting
    /// No server known or reachable: the connect screen.
    case needsServer(String?)
    /// Showing a code until someone approves it on the server.
    case pairing(code: String, url: String?)
    case ready
}

/// The sidebar's places.
enum Place: String, Hashable, CaseIterable, Identifiable {
    case home, movies, shows
    var id: String { rawValue }

    var title: String {
        switch self {
        case .home: return "Home"
        case .movies: return "Movies"
        case .shows: return "Shows"
        }
    }

    var symbol: String {
        switch self {
        case .home: return "house"
        case .movies: return "film"
        case .shows: return "tv"
        }
    }
}

/// What a player window opens.
struct PlayRequest: Hashable {
    var itemID: String
    /// Where to begin, ms; nil resumes where it was left.
    var startMs: Int64?
}

/// The app's one connection to its server, shared by every window.
@MainActor
final class AppModel: ObservableObject {
    @Published var connection: Connection = .starting
    @Published var serverName = ""
    @Published var role = "player"
    @Published private(set) var api: APIClient?
    /// The port the server sends films on (`core://`).
    @Published private(set) var corePort = 0
    /// Bumped to make every screen load again (the toolbar's refresh, a finished film).
    @Published var reloadToken = 0
    @Published var serverReachable = true
    @Published var profiles: [ProfileInfo] = []
    @Published var profileID: String = UserDefaults.standard.string(forKey: "profile") ?? "default"
    @Published var profilesLoaded = false
    @Published var profilePicked = false

    /// The player window.
    let players = PlayerCoordinator()

    private var pairTask: Task<Void, Never>?
    private let defaults = UserDefaults.standard

    init() {
        if let data = defaults.data(forKey: "cachedProfiles"),
           let cached = try? JSONDecoder().decode([ProfileInfo].self, from: data),
           cached.count > 1 {
            profiles = cached
            profilesLoaded = true
        }
    }

    var isAdmin: Bool { role == "admin" }
    var deviceName: String { Host.current().localizedName ?? "Mac" }

    func selectProfile(_ id: String) {
        become(id)
        reloadToken += 1
    }

    /// Watches as `id` from here on; nothing made ready for the last profile stays.
    private func become(_ id: String) {
        profileID = id
        defaults.set(id, forKey: "profile")
        api?.profileID = id
        ItemStash.shared.clear()
        HeadStarts.shared.cancel()
    }

    func pickProfile(_ id: String) {
        if id != profileID {
            selectProfile(id)
        }
        profilePicked = true
    }

    func refreshProfiles() async {
        guard let api else { return }
        if let list = try? await api.profiles() {
            profiles = list
            if let data = try? JSONEncoder().encode(list) {
                defaults.set(data, forKey: "cachedProfiles")
            }
            if !list.contains(where: { $0.id == profileID }) { become("default") }
            if list.count <= 1 {
                profilePicked = true
            }
        } else if !profilesLoaded {
            profilePicked = true
        }
        profilesLoaded = true
    }

    /// Starts from the last server, else looks for one.
    func start() async {
        guard connection == .starting else { return }
        if let saved = defaults.string(forKey: "server"), await use(saved) { return }
        connection = .starting
        let found = await Discovery.run()
        for f in found {
            for a in f.addresses {
                if await use(a) { return }
            }
        }
        connection = .needsServer(found.isEmpty ? nil : "Found \(found[0].name), but it didn't answer.")
    }

    /// Talks to the server at `address` ("10.0.0.2", "10.0.0.2:8790" or a URL). True once it
    /// answered `hello`; then pairs, or goes straight in with a key it has.
    @discardableResult
    func use(_ address: String) async -> Bool {
        guard let base = Self.normalize(address) else { return false }
        let probe = APIClient(base: base, token: nil)
        guard let hello = try? await probe.hello() else { return false }
        let origin = base.absoluteString
        defaults.set(origin, forKey: "server")
        serverName = hello.name ?? base.host ?? "Media Core"
        corePort = hello.core_port ?? 0
        let key = Keychain.key(for: origin)
        let client = APIClient(base: base, token: key)
        client.profileID = profileID
        api = client
        if key == nil {
            if hello.pair == false {
                connection = .ready
                flushProgress()
                CrashReports.send(using: client)
                await refreshRole()
            } else {
                await beginPairing()
            }
            return true
        }
        do {
            let me = try await api!.me()
            role = me.role ?? "player"
            connection = .ready
            serverReachable = true
            flushProgress()
            CrashReports.send(using: client)
        } catch APIError.pair {
            Keychain.removeKey(for: origin)
            api = APIClient(base: base, token: nil)
            await beginPairing()
        } catch {
            connection = .ready
            serverReachable = false
        }
        return true
    }

    func refreshRole() async {
        guard let api else { return }
        if let me = try? await api.me() {
            role = me.role ?? "player"
        }
    }

    /// "10.0.0.2" → http://10.0.0.2:8790.
    static func normalize(_ s: String) -> URL? {
        var t = s.trimmingCharacters(in: .whitespacesAndNewlines)
            .trimmingCharacters(in: CharacterSet(charactersIn: "/.,;"))
        guard !t.isEmpty else { return nil }
        if !t.contains("://") { t = "http://" + t }
        guard var c = URLComponents(string: t), c.host != nil else { return nil }
        if c.port == nil { c.port = Int(Discovery.port) }
        c.path = ""
        c.query = nil
        return c.url
    }

    // ---- pairing ----

    func beginPairing() async {
        pairTask?.cancel()
        guard let api else { return }
        do {
            let start = try await api.pairStart(name: deviceName)
            connection = .pairing(code: start.code, url: start.url)
            let every = UInt64(max(1, min(10, start.interval ?? 2)))
            pairTask = Task { [weak self] in
                while !Task.isCancelled {
                    try? await Task.sleep(nanoseconds: every * 1_000_000_000)
                    guard !Task.isCancelled, let self else { return }
                    guard let p = try? await api.pairPoll(start.poll) else { continue }
                    guard !Task.isCancelled else { return }
                    switch p.state {
                    case "approved":
                        if let tok = p.token, tok.hasPrefix("mc_") {
                            self.paired(token: tok, role: p.role ?? "player")
                        }
                        return
                    case "denied":
                        self.connection = .needsServer("The server said no to this Mac.")
                        return
                    case "expired":
                        self.pairTask = nil
                        Task { @MainActor [weak self] in await self?.beginPairing() }
                        return
                    default:
                        continue
                    }
                }
            }
        } catch {
            connection = .needsServer(error.localizedDescription)
        }
    }

    private func paired(token: String, role: String) {
        guard let base = api?.base else { return }
        Keychain.setKey(token, for: base.absoluteString)
        let client = APIClient(base: base, token: token)
        client.profileID = profileID
        api = client
        self.role = role
        connection = .ready
        reloadToken += 1
        flushProgress()
        CrashReports.send(using: client)
        Task { await refreshRole() }
    }

    /// Forgets this server and its key.
    func forget() {
        pairTask?.cancel()
        pairTask = nil
        ItemStash.shared.clear()
        HeadStarts.shared.cancel()
        ProgressOutbox.shared.stopRetrying()
        if let base = api?.base { Keychain.removeKey(for: base.absoluteString) }
        defaults.removeObject(forKey: "server")
        defaults.removeObject(forKey: "cachedProfiles")
        api = nil
        role = "player"
        profiles = []
        profilesLoaded = false
        profilePicked = false
        connection = .needsServer(nil)
    }

    /// A request failed: a removed key means pairing again.
    func handle(_ error: Error) {
        if case APIError.pair = error {
            if case .pairing = connection { return }
            if let base = api?.base { Keychain.removeKey(for: base.absoluteString) }
            Task { await beginPairing() }
        } else if (error as? URLError) != nil {
            serverReachable = false
        }
    }

    func reload() {
        reloadToken += 1
        Task {
            if let api, (try? await api.hello()) != nil {
                serverReachable = true
                flushProgress()
            }
            await refreshRole()
        }
    }

    /// Sends final progress this server is still owed (each report keeps its own profile).
    func flushProgress() {
        guard let api, ProgressOutbox.shared.hasPending(server: api.base.absoluteString) else { return }
        ProgressOutbox.shared.flush(using: api)
    }

    // ---- playing ----

    /// Opens the player on an item: from `startMs`, else where it was left.
    func play(_ id: String, from startMs: Int64? = nil) {
        players.open(PlayRequest(itemID: id, startMs: startMs), app: self)
    }

    /// Asks the server which port it sends films on, when it hasn't said yet.
    func learnPlayPort() async {
        guard corePort == 0, let api, let hello = try? await api.hello(), self.api === api else { return }
        corePort = hello.core_port ?? 0
    }

    /// What the player opens to stream an item; nil while there is no server or port to open.
    func playbackURL(_ id: String) -> String? {
        guard let host = api?.base.host, corePort > 0 else { return nil }
        return "core://\(host.contains(":") ? "[\(host)]" : host):\(corePort)/\(id)" // IPv6 in brackets
    }

    /// The item's subtitle files as the Rust player takes them: "uri|mime|language|label|forced|sdh".
    func sidecars(_ item: Item) -> [String] {
        guard let api else { return [] }
        return (item.subs ?? []).enumerated().map { n, s in
            let label = (s.label ?? "").replacingOccurrences(of: "|", with: "/")
            return [api.subtitleURL(item.id, n).absoluteString, s.mime ?? "", s.lang ?? "", label,
                    s.forced == true ? "1" : "0", "0"].joined(separator: "|")
        }
    }
}
