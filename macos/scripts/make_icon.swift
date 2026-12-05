// Draws the app icon, the machined Graphite disc (Theme.swift's DiscMark, android/brand/make_icons.py)
// on a graphite rounded square, at every size an .icns needs, into the .iconset folder given:
// `swift make_icon.swift AppIcon.iconset`.
import AppKit

let out = URL(fileURLWithPath: CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "AppIcon.iconset")
try? FileManager.default.createDirectory(at: out, withIntermediateDirectories: true)

func hex(_ v: UInt32, _ a: CGFloat = 1) -> CGColor {
    CGColor(red: CGFloat((v >> 16) & 0xFF) / 255, green: CGFloat((v >> 8) & 0xFF) / 255,
            blue: CGFloat(v & 0xFF) / 255, alpha: a)
}

/// The ring's sweep, clockwise on screen from 3 o'clock after turning it by `start` degrees.
let start: CGFloat = 20
let sweep: [(CGFloat, UInt32)] = [
    (0, 0x2A2D33), (0.078, 0x8D929C), (0.194, 0x2B2E34), (0.333, 0x17191D), (0.472, 0x6F747E),
    (0.556, 0xCFD3DA), (0.653, 0x4A4E56), (0.806, 0x16181C), (0.93, 0x5C6069), (1, 0x2A2D33),
]

func sweepColor(_ t: CGFloat) -> CGColor {
    for (a, b) in zip(sweep, sweep.dropFirst()) where t <= b.0 {
        let k = b.0 == a.0 ? 0 : (t - a.0) / (b.0 - a.0)
        let ca = hex(a.1).components!, cb = hex(b.1).components!
        return CGColor(red: ca[0] + (cb[0] - ca[0]) * k, green: ca[1] + (cb[1] - ca[1]) * k,
                       blue: ca[2] + (cb[2] - ca[2]) * k, alpha: 1)
    }
    return hex(sweep.last!.1)
}

func draw(_ px: Int) -> Data? {
    guard let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
                                     samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                                     colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0),
          let g = NSGraphicsContext(bitmapImageRep: rep) else { return nil }
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = g
    let ctx = g.cgContext
    let space = CGColorSpaceCreateDeviceRGB()
    let s = CGFloat(px)

    // macOS icon grid: an 824/1024 rounded square, centred, with a soft drop shadow.
    let inset = s * 100 / 1024
    let tile = CGRect(x: inset, y: inset, width: s - 2 * inset, height: s - 2 * inset)
    let tilePath = CGPath(roundedRect: tile, cornerWidth: tile.width * 0.225, cornerHeight: tile.width * 0.225, transform: nil)
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -s * 0.01), blur: s * 0.025, color: hex(0x000000, 0.45))
    ctx.addPath(tilePath)
    ctx.setFillColor(hex(0x0B0C0F))
    ctx.fillPath()
    ctx.restoreGState()

    ctx.saveGState()
    ctx.addPath(tilePath)
    ctx.clip()
    let ground = CGGradient(colorsSpace: space, colors: [hex(0x1C1F27), hex(0x0B0C0F)] as CFArray, locations: [0, 1])!
    ctx.drawLinearGradient(ground, start: CGPoint(x: 0, y: tile.maxY), end: CGPoint(x: 0, y: tile.minY), options: [])
    ctx.restoreGState()
    ctx.addPath(tilePath)
    ctx.setStrokeColor(hex(0xFFFFFF, 0.08))
    ctx.setLineWidth(max(1, s * 0.004))
    ctx.strokePath()

    // The disc. CoreGraphics is y-up: a clockwise-on-screen angle θ is -θ here.
    let c = CGPoint(x: s / 2, y: s / 2)
    let r = tile.width * 0.36
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -r * 0.04), blur: r * 0.12, color: hex(0x000000, 0.6))
    ctx.addEllipse(in: CGRect(x: c.x - r, y: c.y - r, width: 2 * r, height: 2 * r))
    ctx.setFillColor(hex(0x17191D))
    ctx.fillPath()
    ctx.restoreGState()

    ctx.saveGState()
    ctx.addEllipse(in: CGRect(x: c.x - r, y: c.y - r, width: 2 * r, height: 2 * r))
    ctx.clip()
    let steps = 720
    for i in 0..<steps {
        let t0 = CGFloat(i) / CGFloat(steps), t1 = CGFloat(i + 1) / CGFloat(steps)
        let a0 = -(start + t0 * 360) * .pi / 180, a1 = -(start + t1 * 360 + 0.3) * .pi / 180
        // A thin triangle past the rim (the clip rounds it off).
        let far = r * 1.1
        ctx.move(to: c)
        ctx.addLine(to: CGPoint(x: c.x + far * cos(a0), y: c.y + far * sin(a0)))
        ctx.addLine(to: CGPoint(x: c.x + far * cos(a1), y: c.y + far * sin(a1)))
        ctx.closePath()
        ctx.setFillColor(sweepColor((t0 + t1) / 2))
        ctx.fillPath()
    }
    ctx.restoreGState()
    let edge = max(0.5, r * 0.036)
    ctx.addEllipse(in: CGRect(x: c.x - r + edge / 2, y: c.y - r + edge / 2, width: 2 * r - edge, height: 2 * r - edge))
    ctx.setStrokeColor(hex(0xFFFFFF, 0.22))
    ctx.setLineWidth(edge)
    ctx.strokePath()

    // The well: dark, its centre a little above the middle.
    let wr = r * 0.46
    let well = CGRect(x: c.x - wr, y: c.y - wr, width: 2 * wr, height: 2 * wr)
    ctx.saveGState()
    ctx.addEllipse(in: well)
    ctx.clip()
    let wellGrad = CGGradient(colorsSpace: space, colors: [hex(0x16181D), hex(0x07080A)] as CFArray, locations: [0, 1])!
    let wc = CGPoint(x: c.x, y: c.y + wr * 0.18)
    ctx.drawRadialGradient(wellGrad, startCenter: wc, startRadius: 0, endCenter: wc, endRadius: wr,
                           options: [.drawsAfterEndLocation])
    ctx.restoreGState()
    ctx.addEllipse(in: well.insetBy(dx: edge / 2, dy: edge / 2))
    ctx.setStrokeColor(hex(0xFFFFFF, 0.24))
    ctx.setLineWidth(edge)
    ctx.strokePath()

    // The hub: glowing blue core matching web.html's machined graphite disc.
    let hr = r * 0.26
    ctx.saveGState()
    ctx.addEllipse(in: CGRect(x: c.x - hr, y: c.y - hr, width: 2 * hr, height: 2 * hr))
    ctx.clip()
    let hubGrad = CGGradient(
        colorsSpace: space,
        colors: [hex(0xE8EEFF), hex(0x9DB4FF), hex(0x5677F5), hex(0x2A3FC4), hex(0x16226E)] as CFArray,
        locations: [0.06, 0.14, 0.40, 0.72, 1.0],
    )!
    let hc = CGPoint(x: c.x - hr * 0.28, y: c.y + hr * 0.36)
    ctx.drawRadialGradient(hubGrad, startCenter: hc, startRadius: 0, endCenter: hc, endRadius: hr * 1.25,
                           options: [.drawsBeforeStartLocation, .drawsAfterEndLocation])
    ctx.restoreGState()

    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])
}

for (pt, scale) in [(16, 1), (16, 2), (32, 1), (32, 2), (128, 1), (128, 2), (256, 1), (256, 2), (512, 1), (512, 2)] {
    let name = scale == 1 ? "icon_\(pt)x\(pt).png" : "icon_\(pt)x\(pt)@2x.png"
    if let png = draw(pt * scale) { try png.write(to: out.appendingPathComponent(name)) }
}
