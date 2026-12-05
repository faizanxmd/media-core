import SwiftUI

/// Media Core's restrained monochrome Graphite look: deep ground, crisp white type.
enum Theme {
    static let background = Color(red: 0.043, green: 0.047, blue: 0.059) // #0B0C0F
    static let surface = Color(red: 0.075, green: 0.082, blue: 0.106)    // #13151B
    static let raised = Color(red: 0.110, green: 0.122, blue: 0.153)     // #1C1F27
    static let accent = Color(red: 0.431, green: 0.549, blue: 0.984)     // #6E8CFB
    static let accentHi = Color(red: 0.486, green: 0.608, blue: 1.0)   // #7C9BFF
    static let paper = Color(red: 0.949, green: 0.957, blue: 0.973)      // #F2F4F8
    static let secondary = Color(red: 0.608, green: 0.631, blue: 0.682)  // #9BA1AE
    static let tertiary = Color(red: 0.408, green: 0.439, blue: 0.494)   // #68707E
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

/// Machined graphite disc mark (matches the Graphite admin site & mobile app).
struct DiscMark: View {
    var size: CGFloat = 28

    var body: some View {
        Canvas { ctx, sz in
            let s = min(sz.width, sz.height)
            let c = CGPoint(x: sz.width / 2, y: sz.height / 2)
            let outer = Path(ellipseIn: CGRect(x: c.x - s / 2, y: c.y - s / 2, width: s, height: s))
            ctx.fill(outer, with: .conicGradient(
                Gradient(colors: [
                    Color(red: 0.165, green: 0.176, blue: 0.200),
                    Color(red: 0.553, green: 0.573, blue: 0.612),
                    Color(red: 0.169, green: 0.180, blue: 0.204),
                    Color(red: 0.090, green: 0.098, blue: 0.114),
                    Color(red: 0.435, green: 0.455, blue: 0.494),
                    Color(red: 0.812, green: 0.827, blue: 0.855),
                    Color(red: 0.290, green: 0.306, blue: 0.337),
                    Color(red: 0.086, green: 0.094, blue: 0.110),
                    Color(red: 0.361, green: 0.376, blue: 0.412),
                    Color(red: 0.165, green: 0.176, blue: 0.200),
                ]),
                center: c,
                angle: .degrees(20),
            ))
            ctx.stroke(outer, with: .color(.white.opacity(0.22)), lineWidth: max(0.5, s * 0.018))
            let wellR = s * 0.23
            let well = Path(ellipseIn: CGRect(x: c.x - wellR, y: c.y - wellR, width: wellR * 2, height: wellR * 2))
            ctx.fill(well, with: .radialGradient(
                Gradient(colors: [Color(red: 0.086, green: 0.094, blue: 0.114), Color(red: 0.027, green: 0.031, blue: 0.039)]),
                center: CGPoint(x: c.x, y: c.y - wellR * 0.18), startRadius: 0, endRadius: wellR))
            ctx.stroke(well, with: .color(.white.opacity(0.24)), lineWidth: max(0.5, s * 0.018))
            let coreR = s * 0.13
            let core = Path(ellipseIn: CGRect(x: c.x - coreR, y: c.y - coreR, width: coreR * 2, height: coreR * 2))
            ctx.fill(core, with: .radialGradient(
                Gradient(colors: [Color(white: 0.94), Color(white: 0.62), Color(white: 0.26)]),
                center: CGPoint(x: c.x - coreR * 0.25, y: c.y - coreR * 0.25), startRadius: 0, endRadius: coreR))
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
