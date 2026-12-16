import Foundation

// The apps' API as core-engine sends it (`player/server/src/api.rs`). Every field is optional: the server
// leaves out what it doesn't know, and older servers have fewer fields.

struct ProfileInfo: Codable, Hashable, Identifiable {
    var id: String
    var name: String
    var `default`: Bool?
}

struct ProfileList: Codable {
    var profiles: [ProfileInfo]
}

struct Span: Codable, Hashable {
    var start: Double
    var end: Double
}

struct MediaInfo: Codable, Hashable {
    var res: String?
    var w: Int?
    var h: Int?
    var ar: Double?
    var hdr: String?
    var mbps: Double?
    var audio: String?
    var vcodec: String?
    var vbits: Int?
    var tracks: [String]?
    var subs: [String]?
    var dur: Double?
    var fps: Double?
}

struct Person: Codable, Hashable, Identifiable {
    var name: String
    var role: String?
    var photo: String?
    var id: String { name + "|" + (role ?? "") }
}

struct Meta: Codable, Hashable {
    var title: String?
    var year: Int?
    var overview: String?
    var tagline: String?
    var poster: String?
    var backdrop: String?
    var logo: String?
    var still: String?
    var rating: Double?
    var genres: [String]?
    var cast: [Person]?
    var runtime: Int?
    var cert: String?
    var date: String?
    var studio: String?
    var director: [String]?
}

struct WatchState: Codable, Hashable {
    var pos: Int64?
    var dur: Int64?
    var watched: Bool?
}

struct SubFile: Codable, Hashable {
    var lang: String?
    var label: String?
    var mime: String?
    var forced: Bool?
}

struct Item: Codable, Hashable, Identifiable {
    var id: String
    var type: String
    var title: String
    var year: Int?
    var show_id: String?
    var show: String?
    var season: Int?
    var episode: Int?
    var added: Int64?
    var size: Int64?
    var info: MediaInfo?
    var subs: [SubFile]?
    var thumbs: Int?
    var intro: Span?
    var credits: Span?
    var count: Int?
    var unseen: Int?
    var meta: Meta?
    var watch: WatchState?
    var seasons: [Item]?
    var episodes: [Item]?

    var isShow: Bool { type == "show" }
    var isSeason: Bool { type == "season" }
    var isEpisode: Bool { type == "episode" }
    var isPlayable: Bool { type == "movie" || type == "episode" }

    var displayTitle: String {
        if !isEpisode, let t = meta?.title, !t.isEmpty { return t }
        return title
    }
    var displayYear: Int? { (year ?? 0) > 0 ? year : meta?.year }
    var positionMs: Int64 { watch?.pos ?? 0 }
    var watched: Bool { watch?.watched == true }
    var durationMs: Int64 {
        if let d = watch?.dur, d > 0 { return d }
        return Int64((info?.dur ?? 0) * 1000)
    }
    /// How far along, 0…1; 0 when not started.
    var progress: Double {
        let d = durationMs
        guard positionMs > 0, d > 0 else { return 0 }
        return min(1, max(0, Double(positionMs) / Double(d)))
    }
    var inProgress: Bool { progress > 0.005 && !watched }
    var episodeCode: String {
        guard let s = season, let e = episode else { return "" }
        return "S\(s) · E\(e)"
    }
    /// "4K", "Dolby Vision 8.1", "HDR10" and the like, for badges.
    var badges: [String] {
        var b: [String] = []
        if let r = info?.res, !r.isEmpty { b.append(r) }
        if let h = info?.hdr, !h.isEmpty {
            b.append(h.hasPrefix("Dolby Vision") ? "DV" : h)
        }
        return b
    }
}

struct HomeFeed: Codable {
    var `continue`: [Item]?
    var recent: [Item]?
    var movies: [Item]?
    var shows: [Item]?
}

struct ItemList: Codable {
    var items: [Item]?
}

struct ItemPage: Codable {
    var item: Item
    var next: Item?
    var up_next: Item?
}

struct WatchedReply: Codable {
    var item: Item?
}

struct Hello: Codable {
    var name: String?
    var lan: [String]?
    var api: Int?
    var pair: Bool?
    var version: String?
    var core_port: Int?
}

struct Me: Codable {
    var id: String?
    var name: String?
    var role: String?
    var kind: String?
}

struct PairStart: Codable {
    var code: String
    var poll: String
    var url: String?
    var expires_in: Int?
    var interval: Int?
}

struct PairPoll: Codable {
    var state: String?
    var token: String?
    var role: String?
    var name: String?
}

// ---- admin ----

struct Job: Codable, Identifiable, Hashable {
    var id: String
    var url: String?
    var kind: String?
    var title: String?
    var year: Int?
    var season: Int?
    var episode: Int?
    var state: String?
    var total_bytes: Int64?
    var done_bytes: Int64?
    var speed_bps: Int64?
    var error: String?

    var fraction: Double {
        guard let t = total_bytes, t > 0 else { return 0 }
        return min(1, Double(done_bytes ?? 0) / Double(t))
    }
    /// queued, downloading, paused, unpacking, placing, then done, failed or cancelled.
    var isActive: Bool { ["queued", "downloading", "unpacking", "placing"].contains(state ?? "") }
    var isPaused: Bool { state == "paused" }
    var isFinished: Bool { ["done", "failed", "cancelled"].contains(state ?? "") }
}

struct JobList: Codable {
    var jobs: [Job]?
}

struct Device: Codable, Identifiable, Hashable {
    var id: String
    var name: String?
    var kind: String?
    var role: String?
    var created: Int64?
    var seen: Int64?
}

struct WaitingDevice: Codable, Identifiable, Hashable {
    var code: String
    var name: String?
    var kind: String?
    var address: String?
    var age_s: Int?
    var id: String { code }
}

struct DeviceList: Codable {
    var devices: [Device]?
    var waiting: [WaitingDevice]?
}

struct Playing: Codable, Identifiable, Hashable {
    var device: String?
    var device_kind: String?
    var id: String?
    var type: String?
    var title: String?
    var show: String?
    var season: Int?
    var episode: Int?
    var pos: Int64?
    var dur: Int64?
    var since: Int64?
    var rowID: String { (device ?? "") + "|" + (id ?? "") }
}

struct PlayingList: Codable {
    var playing: [Playing]?
}

struct SystemInfo: Codable {
    struct Disk: Codable { var total: Int64?; var free: Int64? }
    struct Memory: Codable { var total: Int64?; var available: Int64?; var engine: Int64? }
    struct Machine: Codable {
        var disk: Disk?
        var memory: Memory?
        var cpu: Double?
        var load: Double?
        var cpus: Int?
    }
    struct Update: Codable { var latest: String?; var available: Bool?; var checking: Bool? }
    var name: String?
    var version: String?
    var update: Update?
    var uptime: Int64?
    var machine: Machine?
    var movies: Int?
    var shows: Int?
    var library_bytes: Int64?
    var playing: Int?
    var problems: Int?
    var connections: Int?
    var bytes_out: Int64?
    var jobs_active: Int?
    var aria2_ok: Bool?
    var tmdb_ok: Bool?
}

// ---- formatting ----

enum Format {
    /// 1:02:03 or 2:03.
    static func clock(ms: Int64) -> String {
        let s = max(0, ms / 1000)
        if s >= 3600 { return String(format: "%d:%02d:%02d", s / 3600, s / 60 % 60, s % 60) }
        return String(format: "%d:%02d", s / 60, s % 60)
    }

    /// "2 h 17 min", "58 min".
    static func runtime(minutes: Int) -> String {
        minutes >= 60 ? "\(minutes / 60) h \(minutes % 60) min" : "\(minutes) min"
    }

    static func bytes(_ b: Int64) -> String {
        ByteCountFormatter.string(fromByteCount: b, countStyle: .file)
    }

    static func rate(_ bps: Int64) -> String {
        ByteCountFormatter.string(fromByteCount: bps, countStyle: .file) + "/s"
    }

    static func uptime(_ s: Int64) -> String {
        let d = s / 86400, h = s / 3600 % 24, m = s / 60 % 60
        if d > 0 { return "\(d) d \(h) h" }
        if h > 0 { return "\(h) h \(m) min" }
        return "\(m) min"
    }
}
