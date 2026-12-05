import SwiftUI

/// Media Core's restrained cinema look: near-black, one blue, white type.
enum Theme {
    static let background = Color(red: 0.035, green: 0.039, blue: 0.051)
    static let surface = Color(red: 0.075, green: 0.082, blue: 0.105)
    static let raised = Color(red: 0.11, green: 0.12, blue: 0.15)
    static let accent = Color(red: 0.227, green: 0.361, blue: 0.973)   // #3A5CF8, the mark's lamp
    static let accentHi = Color(red: 0.498, green: 0.635, blue: 1.0)   // #7FA2FF
    static let paper = Color(red: 0.957, green: 0.961, blue: 0.973)   // #F4F5F8, the mark's ring
    static let secondary = Color.white.opacity(0.62)
    static let tertiary = Color.white.opacity(0.38)
    static let hairline = Color.white.opacity(0.08)
}

extension View {
    /// A translucent panel: Liquid Glass on macOS 26, the ultra-thin material before it.
    @ViewBuilder
    func glassPanel(cornerRadius: CGFloat = 16) -> some View {
        #if compiler(>=6.2)
        if #available(macOS 26, *) {
            self.glassEffect(.regular, in: .rect(cornerRadius: cornerRadius))
        } else {
            self.background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: cornerRadius, style: .continuous).strokeBorder(Theme.hairline))
        }
        #else
        self.background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: cornerRadius, style: .continuous).strokeBorder(Theme.hairline))
        #endif
    }

    /// A round glass control (the player's buttons).
    @ViewBuilder
    func glassCircle() -> some View {
        #if compiler(>=6.2)
        if #available(macOS 26, *) {
            self.glassEffect(.regular.interactive(), in: .circle)
        } else {
            self.background(.ultraThinMaterial, in: Circle())
        }
        #else
        self.background(.ultraThinMaterial, in: Circle())
        #endif
    }
}

/// The O of the wordmark: a machined ring around a blue lamp (android/brand/mark.svg).
struct DiscMark: View {
    var size: CGFloat = 28

    var body: some View {
        Canvas { ctx, sz in
            let s = min(sz.width, sz.height) / 108
            let c = CGPoint(x: sz.width / 2, y: sz.height / 2)
            func circle(_ r: CGFloat) -> Path {
                Path(ellipseIn: CGRect(x: c.x - r * s, y: c.y - r * s, width: 2 * r * s, height: 2 * r * s))
            }
            ctx.fill(circle(20.114), with: .radialGradient(
                Gradient(colors: [Theme.accent.opacity(0.7), Theme.accent.opacity(0)]),
                center: c, startRadius: 0, endRadius: 20.114 * s))
            var ring = circle(30)
            ring.addPath(Path(ellipseIn: CGRect(x: c.x - 18.499 * s, y: c.y - 20.114 * s,
                                                width: 36.998 * s, height: 40.228 * s)))
            ctx.fill(ring, with: .linearGradient(
                Gradient(colors: [Theme.paper, Color(white: 0.74)]),
                startPoint: CGPoint(x: c.x, y: c.y - 30 * s), endPoint: CGPoint(x: c.x, y: c.y + 30 * s)),
                     style: FillStyle(eoFill: true))
            ctx.fill(circle(11.403), with: .radialGradient(
                Gradient(colors: [Theme.accentHi, Theme.accent, Color(red: 0.114, green: 0.224, blue: 0.953)]),
                center: c, startRadius: 0, endRadius: 11.403 * s))
        }
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }
}

/// "MEDIA CORE" beside the mark, for the sidebar and the connect screen.
struct Wordmark: View {
    var size: CGFloat = 15
    var body: some View {
        HStack(spacing: size * 0.45) {
            DiscMark(size: size * 1.9)
            Text("MEDIA CORE")
                .font(.system(size: size, weight: .semibold, design: .default))
                .tracking(size * 0.22)
                .foregroundStyle(Theme.paper)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Media Core")
    }
}
