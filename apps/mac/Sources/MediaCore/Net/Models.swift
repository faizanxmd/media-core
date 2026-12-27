import Foundation

// The apps' API as core-engine sends it (`server/src/doors/api.rs`). Every field is optional: the server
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
    var dar: Double?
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
    /// The cut this copy is of, and its name when it isn't the ordinary one.
    var edition_id: String?
    var edition: String?
    /// Among a title's copies: the one that was asked for.
    var asked: Bool?

    var isShow: Bool { type == "show" }
    var isEpisode: Bool { type == "episode" }
    var isPlayable: Bool { type == "movie" || type == "episode" }

    var displayTitle: String {
        if !isEpisode, let t = meta?.title, !t.isEmpty { return t }
        return title
    }
    /// Whose page this opens: an episode's show, else itself.
    var pageID: String { isEpisode ? (show_id ?? id) : id }
    /// The 16:9 picture: an episode's still, else the backdrop.
    var widePicture: String? { meta?.still?.isEmpty == false ? meta?.still : meta?.backdrop }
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

    /// A copy's name in the quality list: "4K · HDR10 · Extended".
    var copyName: String {
        let parts = [info?.res, info?.hdr, edition].compactMap { $0 }.filter { !$0.isEmpty }
        return parts.isEmpty ? "Copy" : parts.joined(separator: " · ")
    }

    /// What else tells it from the others: "TrueHD 7.1 · 60 Mb/s · 54.2 GB".
    var copyDetail: String {
        var parts: [String] = []
        if let a = info?.audio, !a.isEmpty { parts.append(a) }
        if let r = info?.mbps, r > 0 { parts.append(String(format: "%.0f Mb/s", max(1, r))) }
        if let s = size, s > 0 { parts.append(Format.bytes(s)) }
        return parts.joined(separator: " · ")
    }

    /// Whether a place in this copy is the same place in `other`: one edition, or as good as
    /// the same length.
    func sameCut(as other: Item) -> Bool {
        if let a = edition_id, a == other.edition_id { return true }
        guard let a = info?.dur, let b = other.info?.dur, a > 0, b > 0 else { return false }
        return abs(a - b) < 3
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

struct CopyList: Codable {
    var copies: [Item]?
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
    var interval: Int?
}

struct PairPoll: Codable {
    var state: String?
    var token: String?
    var role: String?
    var name: String?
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
}
