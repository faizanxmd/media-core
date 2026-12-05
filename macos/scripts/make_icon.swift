// Draws the app icon (android/brand/mark.svg's disc on a dark rounded square) at every size
// an .icns needs, into the .iconset folder given: `swift make_icon.swift AppIcon.iconset`.
import AppKit

let out = URL(fileURLWithPath: CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "AppIcon.iconset")
try? FileManager.default.createDirectory(at: out, withIntermediateDirectories: true)

func draw(_ px: Int) -> Data? {
    guard let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
                                     samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                                     colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0),
          let g = NSGraphicsContext(bitmapImageRep: rep) else { return nil }
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = g
    let ctx = g.cgContext
    let s = CGFloat(px)
    // macOS icon grid: an 824/1024 rounded square, centred.
    let inset = s * 100 / 1024
    let tile = CGRect(x: inset, y: inset, width: s - 2 * inset, height: s - 2 * inset)
    let path = CGPath(roundedRect: tile, cornerWidth: tile.width * 0.225, cornerHeight: tile.width * 0.225, transform: nil)
    ctx.addPath(path)
    ctx.clip()
    let space = CGColorSpaceCreateDeviceRGB()
    let bg = CGGradient(colorsSpace: space, colors: [CGColor(red: 0.09, green: 0.10, blue: 0.14, alpha: 1),
                                                      CGColor(red: 0.02, green: 0.02, blue: 0.03, alpha: 1)] as CFArray,
                        locations: [0, 1])!
    ctx.drawLinearGradient(bg, start: CGPoint(x: 0, y: s), end: CGPoint(x: 0, y: 0), options: [])
    // The mark, 108 units wide, scaled to the tile.
    let k = tile.width / 108 * 1.25
    let c = CGPoint(x: s / 2, y: s / 2)
    let blue = CGColor(red: 0.114, green: 0.224, blue: 0.953, alpha: 1)
    let halo = CGGradient(colorsSpace: space, colors: [blue.copy(alpha: 0.7)!, blue.copy(alpha: 0)!] as CFArray,
                          locations: [0, 1])!
    ctx.drawRadialGradient(halo, startCenter: c, startRadius: 0, endCenter: c, endRadius: 20.114 * k, options: [])
    let ring = CGMutablePath()
    ring.addEllipse(in: CGRect(x: c.x - 30 * k, y: c.y - 30 * k, width: 60 * k, height: 60 * k))
    ring.addEllipse(in: CGRect(x: c.x - 18.499 * k, y: c.y - 20.114 * k, width: 36.998 * k, height: 40.228 * k))
    ctx.saveGState()
    ctx.addPath(ring)
    ctx.clip(using: .evenOdd)
    let metal = CGGradient(colorsSpace: space, colors: [CGColor(red: 0.96, green: 0.96, blue: 0.97, alpha: 1),
                                                         CGColor(red: 0.70, green: 0.71, blue: 0.74, alpha: 1)] as CFArray,
                           locations: [0, 1])!
    ctx.drawLinearGradient(metal, start: CGPoint(x: c.x, y: c.y + 30 * k), end: CGPoint(x: c.x, y: c.y - 30 * k), options: [])
    ctx.restoreGState()
    let lamp = CGGradient(colorsSpace: space, colors: [CGColor(red: 0.498, green: 0.635, blue: 1, alpha: 1),
                                                        CGColor(red: 0.227, green: 0.361, blue: 0.973, alpha: 1),
                                                        blue] as CFArray,
                          locations: [0, 0.55, 1])!
    ctx.saveGState()
    ctx.addEllipse(in: CGRect(x: c.x - 11.403 * k, y: c.y - 11.403 * k, width: 22.806 * k, height: 22.806 * k))
    ctx.clip()
    ctx.drawRadialGradient(lamp, startCenter: c, startRadius: 0, endCenter: c, endRadius: 11.403 * k, options: [])
    ctx.restoreGState()
    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])
}

for (pt, scale) in [(16, 1), (16, 2), (32, 1), (32, 2), (128, 1), (128, 2), (256, 1), (256, 2), (512, 1), (512, 2)] {
    let name = scale == 1 ? "icon_\(pt)x\(pt).png" : "icon_\(pt)x\(pt)@2x.png"
    if let png = draw(pt * scale) { try png.write(to: out.appendingPathComponent(name)) }
}
