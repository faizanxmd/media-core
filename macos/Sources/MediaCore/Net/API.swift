import AppKit
import CryptoKit
import Foundation
import ImageIO
import os

enum APIError: LocalizedError {
    /// No key, or a removed one: pair again.
    case pair
    /// A player key on an admin route.
    case admin
    /// Nobody has set the server up yet.
    case setup
    case server(String)
    case http(Int)

    var errorDescription: String? {
        switch self {
        case .pair: return "This Mac isn't paired with the server."
        case .admin: return "That needs an admin device."
        case .setup: return "The server hasn't been set up yet. Open its website to set it up."
        case .server(let m): return m
        case .http(let c): return "The server answered \(c)."
        }
    }
}

/// The apps' API on core-engine (`/api/v1/…`, see `player/server/src/api.rs`) and, for admin devices, its admin
/// routes (`/api/…`). JSON in, JSON out, the device key as `Authorization: Bearer`.
final class APIClient: @unchecked Sendable {
    let base: URL
    let token: String?
    private let profileLock = OSAllocatedUnfairLock(initialState: "default")
    private let session: URLSession

    var profileID: String {
        get { profileLock.withLock { $0 } }
        set { profileLock.withLock { $0 = newValue } }
    }

    init(base: URL, token: String?) {
        self.base = base
        self.token = token
        let cfg = URLSessionConfiguration.default
        cfg.timeoutIntervalForRequest = 15
        cfg.waitsForConnectivity = false
        cfg.requestCachePolicy = .reloadIgnoringLocalCacheData
        session = URLSession(configuration: cfg)
    }

    var authorization: String? { token.map { "Bearer \($0)" } }

    func url(_ path: String) -> URL {
        URL(string: base.absoluteString.trimmingCharacters(in: CharacterSet(charactersIn: "/")) + path) ?? base
    }

    private func request(_ path: String, method: String = "GET", body: Data? = nil, profile: String? = nil) -> URLRequest {
        var r = URLRequest(url: url(path))
        r.httpMethod = method
        if let a = authorization { r.setValue(a, forHTTPHeaderField: "Authorization") }
        let prof = profile ?? profileID
        if !prof.isEmpty, prof != "default" { r.setValue(prof, forHTTPHeaderField: "X-Media-Core-Profile") }
        if let body {
            r.httpBody = body
            r.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        r.setValue("application/json", forHTTPHeaderField: "Accept")
        return r
    }

    private func send(_ r: URLRequest) async throws -> Data {
        let (data, resp) = try await session.data(for: r)
        let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
        if (200..<300).contains(code) { return data }
        let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        let err = obj?["error"] as? String
        switch (code, err) {
        case (401, _): throw APIError.pair
        case (403, "admin"): throw APIError.admin
        case (403, "setup"): throw APIError.setup
        default:
            if let m = obj?["message"] as? String ?? err { throw APIError.server(m) }
            throw APIError.http(code)
        }
    }

    func get<T: Decodable>(_ path: String, as type: T.Type = T.self, profile: String? = nil) async throws -> T {
        try JSONDecoder().decode(T.self, from: try await send(request(path, profile: profile)))
    }

    func postFor<T: Decodable>(_ path: String, _ body: [String: Any] = [:], as type: T.Type = T.self) async throws -> T {
        let data = try JSONSerialization.data(withJSONObject: body)
        return try JSONDecoder().decode(T.self, from: try await send(request(path, method: "POST", body: data)))
    }

    /// A POST whose answer only matters for its status.
    func post(_ path: String, _ body: [String: Any] = [:]) async throws {
        let data = try JSONSerialization.data(withJSONObject: body)
        _ = try await send(request(path, method: "POST", body: data))
    }

    /// Fire-and-forget POST (watch progress while a window closes).
    func postDetached(_ path: String, _ body: [String: Any], profile: String? = nil) {
        guard let data = try? JSONSerialization.data(withJSONObject: body) else { return }
        session.dataTask(with: request(path, method: "POST", body: data, profile: profile)).resume()
    }

    /// A POST for the HTTP status alone: nil when no answer came (offline, timed out).
    func postStatus(_ path: String, _ body: [String: Any], profile: String? = nil) async -> Int? {
        guard let data = try? JSONSerialization.data(withJSONObject: body),
              let answer = try? await session.data(for: request(path, method: "POST", body: data, profile: profile))
        else { return nil }
        return (answer.1 as? HTTPURLResponse)?.statusCode
    }

    /// TMDB artwork through the server: `/api/v1/img/<size><path>`.
    func image(_ path: String?, size: String) -> URL? {
        guard let path, !path.isEmpty else { return nil }
        return url("/api/v1/img/\(size)\(path.hasPrefix("/") ? path : "/" + path)")
    }

    func imageData(_ url: URL) async throws -> Data {
        var r = URLRequest(url: url)
        if let a = authorization { r.setValue(a, forHTTPHeaderField: "Authorization") }
        r.cachePolicy = .returnCacheDataElseLoad
        return try await send(r)
    }

    // ---- the apps' API ----

    func hello() async throws -> Hello { try await get("/api/v1/hello") }
    func me() async throws -> Me { try await get("/api/v1/me") }
    func profiles() async throws -> [ProfileInfo] { try await get("/api/v1/profiles", as: ProfileList.self).profiles }
    /// The scrub pictures there are by now, and whether that is all of them. Nil when the server has
    /// no more than the `have` we got before: it makes them while the film plays.
    func thumbs(_ id: String, have: Int) async throws -> (strip: Data, whole: Bool)? {
        var r = URLRequest(url: url("/api/v1/thumbs/\(escape(id))?v=2&have=\(have)"))
        if let a = authorization { r.setValue(a, forHTTPHeaderField: "Authorization") }
        let (data, resp) = try await session.data(for: r)
        guard let http = resp as? HTTPURLResponse, http.statusCode == 200 else { return nil }
        return (data, http.value(forHTTPHeaderField: "X-Thumbs-Partial") != "1")
    }
    func home() async throws -> HomeFeed { try await get("/api/v1/home") }
    func item(_ id: String, profile: String? = nil) async throws -> ItemPage {
        try await get("/api/v1/item/\(escape(id))", profile: profile)
    }

    func search(_ q: String) async throws -> [Item] {
        var c = URLComponents()
        c.path = "/api/v1/search"
        c.queryItems = [URLQueryItem(name: "q", value: q)]
        return try await get(c.string ?? "/api/v1/search", as: ItemList.self).items ?? []
    }

    func setWatched(_ id: String, _ on: Bool) async throws -> Item? {
        try await postFor("/api/v1/watched", ["id": id, "watched": on], as: WatchedReply.self).item
    }

    func pairStart(name: String) async throws -> PairStart {
        try await postFor("/api/v1/pair/start", ["kind": "macos", "name": name])
    }

    /// pending, approved, denied or expired.
    func pairPoll(_ poll: String) async throws -> PairPoll {
        var r = request("/api/v1/pair/poll", method: "POST",
                        body: try JSONSerialization.data(withJSONObject: ["poll": poll]))
        r.setValue(nil, forHTTPHeaderField: "Authorization")
        let (data, resp) = try await session.data(for: r)
        var p = (try? JSONDecoder().decode(PairPoll.self, from: data)) ?? PairPoll()
        if p.state == nil { p.state = (resp as? HTTPURLResponse)?.statusCode == 404 ? "expired" : "pending" }
        return p
    }

    func subtitleURL(_ id: String, _ n: Int) -> URL { url("/api/v1/sub/\(escape(id))/\(n)") }
    func streamURL(_ id: String) -> URL { url("/api/v1/stream/\(escape(id))") }

    // ---- admin ----

    func jobs() async throws -> [Job] { try await get("/api/jobs", as: JobList.self).jobs ?? [] }
    func addJob(url: String) async throws { try await post("/api/jobs", ["url": url]) }
    func job(_ id: String, _ action: String) async throws { try await post("/api/jobs/\(escape(id))/\(action)") }
    func clearJobs() async throws { try await post("/api/clear") }
    func devices() async throws -> DeviceList { try await get("/api/devices") }
    func approve(code: String, role: String) async throws { try await post("/api/pair/approve", ["code": code, "role": role]) }
    func deny(code: String) async throws { try await post("/api/pair/deny", ["code": code]) }
    func revoke(_ id: String) async throws { try await post("/api/devices/\(escape(id))/revoke") }
    func rescan() async throws { try await post("/api/library/rescan") }
    func tmdbSync() async throws { try await post("/api/tmdb/sync") }
    func playing() async throws -> [Playing] { try await get("/api/playing", as: PlayingList.self).playing ?? [] }
    func system() async throws -> SystemInfo { try await get("/api/system") }

    private func escape(_ s: String) -> String {
        s.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed.subtracting(CharacterSet(charactersIn: "/"))) ?? s
    }
}

/// Posters and backdrops, fetched with the device key, downsampled off the main thread,
/// and cached in both memory and `Caches/MediaCore/images` for instant cold starts.
@MainActor
final class ImageStore {
    static let shared = ImageStore()
    private let cache = NSCache<NSURL, NSImage>()
    private var inFlight: [URL: Task<NSImage?, Never>] = [:]
    private let diskDir: URL?

    init() {
        cache.countLimit = 600
        if let base = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first {
            let dir = base.appendingPathComponent("MediaCore/images", isDirectory: true)
            try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            diskDir = dir
        } else {
            diskDir = nil
        }
    }

    func cached(_ url: URL) -> NSImage? { cache.object(forKey: url as NSURL) }

    func load(_ url: URL, api: APIClient) async -> NSImage? {
        if let i = cached(url) { return i }
        if let t = inFlight[url] { return await t.value }
        let file = diskDir.map { $0.appendingPathComponent(Self.key(url)) }
        let maxPx = Self.maxPixel(for: url)
        let t = Task.detached(priority: .userInitiated) { () -> NSImage? in
            if let file, let data = try? Data(contentsOf: file), let img = Self.decode(data, maxPixel: maxPx) {
                return img
            }
            guard let data = try? await api.imageData(url) else { return nil }
            if let file { try? data.write(to: file, options: .atomic) }
            return Self.decode(data, maxPixel: maxPx)
        }
        inFlight[url] = t
        let img = await t.value
        inFlight[url] = nil
        if let img { cache.setObject(img, forKey: url as NSURL) }
        return img
    }

    nonisolated private static func key(_ url: URL) -> String {
        let digest = SHA256.hash(data: Data(url.absoluteString.utf8))
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    nonisolated private static func maxPixel(for url: URL) -> Int {
        let s = url.absoluteString
        if s.contains("original") { return 1600 }
        if s.contains("w780") || s.contains("w500") { return 800 }
        return 520
    }

    nonisolated private static func decode(_ data: Data, maxPixel: Int) -> NSImage? {
        guard let src = CGImageSourceCreateWithData(data as CFData, nil) else {
            return NSImage(data: data)
        }
        let opts: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixel,
        ]
        if let cg = CGImageSourceCreateThumbnailAtIndex(src, 0, opts as CFDictionary) {
            return NSImage(cgImage: cg, size: NSSize(width: cg.width, height: cg.height))
        }
        return NSImage(data: data)
    }
}
