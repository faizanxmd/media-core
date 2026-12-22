import Foundation

/// A final progress report (a pause, a close, a natural end, an episode switch) kept until the server
/// that it belongs to has taken it, so a finished film still counts after a network drop or
/// a quit. Periodic reports stay fire-and-forget: the next one supersedes them.
struct PendingProgress: Codable, Equatable {
    /// The server's origin (`APIClient.base.absoluteString`): it is only ever sent there.
    var server: String
    var profile: String
    var id: String
    var pos: Int64
    var dur: Int64
    var ended: Bool
    /// The player's `(session, seq)`, unchanged on every retry, so the server drops a repeat.
    var session: String
    var seq: Int64
    /// When it happened (unix seconds). Sent on retries so newer progress from elsewhere wins.
    var at: Double
    // Even the first send can wait behind earlier network requests.
    var body: [String: Any] {
        ["id": id, "pos": pos, "dur": dur, "ended": ended, "session": session, "seq": seq, "at": at]
    }

    /// The player's final snapshot can be a fraction of a second ahead of the pause.
    func matchesStop(id: String, position: Int64, ended: Bool) -> Bool {
        self.id == id && self.ended == ended && (ended || abs(pos - position) < 1_000)
    }

    func sameReport(_ o: PendingProgress) -> Bool {
        server == o.server && profile == o.profile && id == o.id && session == o.session && seq == o.seq
    }
}

enum ProgressSendResult: Equatable {
    case done, retry, drop

    /// nil: no answer at all (offline, timed out).
    static func from(status: Int?) -> ProgressSendResult {
        guard let s = status else { return .retry }
        switch s {
        case 200..<300: return .done
        case 401, 408, 429, 500...: return .retry // a key to restore, a busy or failing server
        default: return .drop // 400 bad report, 404 unknown item, 409 profile gone
        }
    }
}

/// Pending final reports, in `Application Support/MediaCore/progress-outbox.json`. Written
/// only when a final report is added or the list changes after a send.
@MainActor
final class ProgressOutbox {
    static let shared = ProgressOutbox(file: ProgressOutbox.defaultFile())

    static let maxEntries = 100
    static let maxAge: TimeInterval = 30 * 24 * 3600

    private(set) var pending: [PendingProgress]
    private let file: URL?
    private var retryTask: Task<Void, Never>?
    private var retryDelay: TimeInterval = 30

    init(file: URL?, now: @escaping () -> Date = Date.init) {
        self.file = file
        var list: [PendingProgress] = []
        if let file, let data = try? Data(contentsOf: file),
           let saved = try? JSONDecoder().decode([PendingProgress].self, from: data) {
            let oldest = now().timeIntervalSince1970 - Self.maxAge
            list = saved.filter { $0.at >= oldest }
        }
        pending = list
    }

    nonisolated static func defaultFile() -> URL? {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first?
            .appendingPathComponent("MediaCore/progress-outbox.json")
    }

    /// Keeps `p`. It replaces older reports of the same playback session, except that a
    /// completion is never replaced by a later part-way report (a rewatch after the end).
    func add(_ p: PendingProgress) {
        pending.removeAll {
            $0.server == p.server && $0.profile == p.profile && $0.id == p.id && $0.session == p.session
                && $0.seq < p.seq && !($0.ended && !p.ended)
        }
        if !pending.contains(where: { $0.sameReport(p) }) { pending.append(p) }
        if pending.count > Self.maxEntries {
            pending.sort { $0.at < $1.at }
            pending.removeFirst(pending.count - Self.maxEntries)
        }
        save()
    }

    /// Sends `server`'s pending reports, oldest first, one at a time (after any send already
    /// under way, so one report is never in flight twice).
    func flush(server: String, send: (PendingProgress) async -> ProgressSendResult) async {
        for p in pending.filter({ $0.server == server }).sorted(by: { $0.at < $1.at }) {
            guard !Task.isCancelled else { return }
            guard pending.contains(where: { $0.sameReport(p) }) else { continue }
            let result = await send(p)
            guard let i = pending.firstIndex(where: { $0.sameReport(p) }) else { continue }
            switch result {
            case .done, .drop:
                pending.remove(at: i)
                save()
            case .retry:
                break
            }
        }
    }

    func hasPending(server: String) -> Bool { pending.contains { $0.server == server } }

    /// Sends what `api`'s server is owed, then keeps retrying with backoff (30 s up to 15 min)
    /// while any of it is left.
    func flush(using api: APIClient) {
        let server = api.base.absoluteString
        let previous = retryTask
        previous?.cancel()
        retryTask = Task { [weak self] in
            await previous?.value
            guard let self else { return }
            while !Task.isCancelled {
                await self.flush(server: server) { p in
                    ProgressSendResult.from(status: await api.postStatus("/api/v1/progress", p.body, profile: p.profile))
                }
                guard !Task.isCancelled else { return }
                guard self.hasPending(server: server) else { self.retryDelay = 30; return }
                let delay = self.retryDelay
                self.retryDelay = min(delay * 2, 900)
                try? await Task.sleep(for: .seconds(delay))
            }
        }
    }

    /// Keep pending reports for a reconnect, but stop using the forgotten credentials.
    func stopRetrying() {
        retryTask?.cancel()
        retryTask = nil
        retryDelay = 30
    }

    private func save() {
        guard let file else { return }
        do {
            if pending.isEmpty {
                try? FileManager.default.removeItem(at: file)
                return
            }
            try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
            try JSONEncoder().encode(pending).write(to: file, options: .atomic)
        } catch {
            NSLog("Media Core: couldn't save pending progress: \(error)")
        }
    }
}
