import AppKit

/// The scrub pictures of a film (`MCT2`, from `/api/v1/thumbs/{id}?v=2`), each with its exact time (µs, a real
/// keyframe). They are decoded when shown.
final class ThumbStrip {
    private let data: Data
    private let everySecs: Int
    private let offsets: [Int]
    private let pts: [Int64]
    private let cache = NSCache<NSNumber, NSImage>()
    /// A picture never shows for a place further from it than this (µs).
    private static let farthest: Int64 = 61_000_000

    init?(data: Data) {
        guard data.count >= 12,
              data.prefix(4) == Data("MCT2".utf8) else { return nil }
        let every = Self.readI32(data, 4)
        let n = Self.readI32(data, 8)
        guard every > 0, n > 0 else { return nil }
        let offsetsEnd = 12 + (n + 1) * 8
        let tableEnd = offsetsEnd + n * 8
        guard data.count >= tableEnd else { return nil }
        var offs: [Int] = []
        offs.reserveCapacity(n + 1)
        for i in 0...n {
            let o = Self.readI64(data, 12 + i * 8)
            guard o >= tableEnd, o <= data.count else { return nil }
            offs.append(o)
        }
        let times = (0..<n).map { Int64(Self.readI64(data, offsetsEnd + $0 * 8)) }
        guard zip(times, times.dropFirst()).allSatisfy({ $0 < $1 }) else { return nil }
        self.data = data
        self.everySecs = every
        self.offsets = offs
        self.pts = times
        cache.countLimit = 48
    }

    var count: Int { offsets.count - 1 }

    /// The picture shown for `ms`: the one nearest in time.
    private func slot(_ ms: Int64) -> Int {
        let p = pts, us = ms * 1000
        var lo = 0, hi = p.count // first index with p[i] >= us
        while lo < hi {
            let mid = (lo + hi) / 2
            if p[mid] < us { lo = mid + 1 } else { hi = mid }
        }
        if lo == 0 { return 0 }
        if lo >= p.count { return p.count - 1 }
        return us - p[lo - 1] <= p[lo] - us ? lo - 1 : lo
    }

    /// Where a scrub showing the picture for `ms` should land: that picture's time in ms, rounded up so a
    /// keyframe seek lands on it. Nil when that picture is only standing in from nearby.
    func landing(atMs ms: Int64) -> Int64? {
        let at = pts[slot(ms)]
        guard abs(at - ms * 1000) <= Int64(everySecs) * 1_000_000 else { return nil }
        return (at + 999) / 1000
    }

    func image(atMs ms: Int64) -> NSImage? {
        let idx = slot(ms)
        guard abs(pts[idx] - ms * 1000) <= Self.farthest else { return nil }
        let key = NSNumber(value: idx)
        if let hit = cache.object(forKey: key) { return hit }
        let start = offsets[idx], end = offsets[idx + 1]
        guard end > start else { return nil }
        guard let img = NSImage(data: data.subdata(in: start..<end)) else { return nil }
        cache.setObject(img, forKey: key)
        return img
    }

    private static func readI32(_ d: Data, _ at: Int) -> Int {
        Int(Int32(bigEndian: d.subdata(in: at..<(at + 4)).withUnsafeBytes { $0.load(as: Int32.self) }))
    }

    private static func readI64(_ d: Data, _ at: Int) -> Int {
        Int(Int64(bigEndian: d.subdata(in: at..<(at + 8)).withUnsafeBytes { $0.load(as: Int64.self) }))
    }
}
