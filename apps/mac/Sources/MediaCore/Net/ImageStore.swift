import AppKit
import CryptoKit
import ImageIO

/// Posters and backdrops, fetched with the device key, downsampled off the main thread,
/// and cached in both memory and `Caches/MediaCore/images` for instant cold starts.
@MainActor
final class ImageStore {
    static let shared = ImageStore()
    private let cache = NSCache<NSURL, NSImage>()
    private var inFlight: [URL: Task<NSImage?, Never>] = [:]
    private let diskDir: URL?

    init() {
        cache.totalCostLimit = 160 << 20 // bytes of decoded pictures
        if let base = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first {
            let dir = base.appendingPathComponent("MediaCore/images", isDirectory: true)
            try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            diskDir = dir
            Task.detached(priority: .background) { Self.prune(dir, to: 300 << 20) }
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
        if let img { cache.setObject(img, forKey: url as NSURL, cost: Int(img.size.width * img.size.height) * 4) }
        return img
    }

    /// Deletes the oldest pictures in `dir` until the rest take at most `limit` bytes.
    nonisolated static func prune(_ dir: URL, to limit: Int) {
        let keys: Set<URLResourceKey> = [.fileSizeKey, .contentModificationDateKey]
        let files = (try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: Array(keys))) ?? []
        let sized = files.compactMap { file -> (URL, Int, Date)? in
            guard let v = try? file.resourceValues(forKeys: keys), let size = v.fileSize else { return nil }
            return (file, size, v.contentModificationDate ?? .distantPast)
        }
        var total = 0
        for (file, size, _) in sized.sorted(by: { $0.2 > $1.2 }) {
            total += size
            if total > limit { try? FileManager.default.removeItem(at: file) }
        }
    }

    nonisolated private static func key(_ url: URL) -> String {
        let digest = SHA256.hash(data: Data(url.absoluteString.utf8))
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    nonisolated private static func maxPixel(for url: URL) -> Int {
        let s = url.absoluteString
        if s.contains("w1920") { return 1920 }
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
