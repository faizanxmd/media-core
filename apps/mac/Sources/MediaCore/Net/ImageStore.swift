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
