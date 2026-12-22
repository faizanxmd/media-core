import SwiftUI

/// Media Core's graphite surfaces: deep ground, crisp white type.
enum Theme {
    static let background = Color(red: 0.043, green: 0.047, blue: 0.059) // #0B0C0F
    static let surface = Color(red: 0.075, green: 0.082, blue: 0.106)    // #13151B
    static let raised = Color(red: 0.110, green: 0.122, blue: 0.153)     // #1C1F27
    /// Dark type on a white pill.
    static let ink = Color(red: 0.043, green: 0.047, blue: 0.059)        // #0B0C0F
    static let paper = Color(red: 0.949, green: 0.957, blue: 0.973)      // #F2F4F8
    static let secondary = Color(red: 0.608, green: 0.631, blue: 0.682)  // #9BA1AE
    static let tertiary = Color(red: 0.408, green: 0.439, blue: 0.494)   // #68707E
    static let hairline = Color.white.opacity(0.08)
}

/// The primary action: an accent pill with dark type (Play, Resume, Add).
struct PrimaryPillStyle: ButtonStyle {
    @Environment(\.isEnabled) private var enabled
    @AppStorage("accent") private var accent = BrandAccent.neutral
    var large = true

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font((large ? Font.body : Font.callout).weight(.semibold))
            .labelStyle(.titleAndIcon)
            .foregroundStyle(Theme.ink)
            .padding(.horizontal, large ? 18 : 12)
            .padding(.vertical, large ? 8 : 4)
            .background(accent.ink.opacity(configuration.isPressed ? 0.78 : 1), in: Capsule())
            .opacity(enabled ? 1 : 0.4)
            .contentShape(Capsule())
    }
}

/// A secondary action: a graphite pill with white type (Details, Start Over).
struct GraphitePillStyle: ButtonStyle {
    @Environment(\.isEnabled) private var enabled
    var large = true

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font((large ? Font.body : Font.callout).weight(.medium))
            .labelStyle(.titleAndIcon)
            .foregroundStyle(Theme.paper)
            .padding(.horizontal, large ? 16 : 12)
            .padding(.vertical, large ? 8 : 4)
            .background(configuration.isPressed ? Theme.surface : Theme.raised, in: Capsule())
            .overlay(Capsule().strokeBorder(Theme.hairline))
            .opacity(enabled ? 1 : 0.4)
            .contentShape(Capsule())
    }
}

extension ButtonStyle where Self == PrimaryPillStyle {
    static var primaryPill: PrimaryPillStyle { PrimaryPillStyle() }
    static var primaryPillSmall: PrimaryPillStyle { PrimaryPillStyle(large: false) }
}

extension ButtonStyle where Self == GraphitePillStyle {
    static var graphitePill: GraphitePillStyle { GraphitePillStyle() }
    static var graphitePillSmall: GraphitePillStyle { GraphitePillStyle(large: false) }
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

    /// A capsule glass pill (floating top search / nav pills).
    @ViewBuilder
    func glassCapsule() -> some View {
        #if compiler(>=6.2)
        if #available(macOS 26, *) {
            self.glassEffect(.regular.interactive(), in: .capsule)
        } else {
            self.background(.ultraThinMaterial, in: Capsule())
                .overlay(Capsule().strokeBorder(Theme.hairline))
        }
        #else
        self.background(.ultraThinMaterial, in: Capsule())
            .overlay(Capsule().strokeBorder(Theme.hairline))
        #endif
    }
}

enum BrandAccent: String, CaseIterable {
    case neutral, mulberry, dustyRose = "dusty_rose", sand, denim

    var label: String { rawValue.replacingOccurrences(of: "_", with: " ").capitalized }

    var ink: Color {
        let rgb: Int
        switch self {
        case .neutral: rgb = 0xEEEDE9
        case .mulberry: rgb = 0xCE94BC
        case .dustyRose: rgb = 0xE79CAF
        case .sand: rgb = 0xD4B896
        case .denim: rgb = 0x91A8D6
        }
        return Color(red: Double(rgb >> 16) / 255, green: Double((rgb >> 8) & 255) / 255,
                     blue: Double(rgb & 255) / 255)
    }

    private var bundle: Bundle {
        // build.sh puts the resources in the signed app. swift run uses SwiftPM's bundle.
        Bundle.main.bundleURL.pathExtension == "app" ? .main : .module
    }

    @MainActor
    func applyDockIcon() {
        guard let url = bundle.url(forResource: "dock_\(rawValue)", withExtension: "png"),
              let icon = NSImage(contentsOf: url) else { return }
        NSApplication.shared.applicationIconImage = icon
    }

    func image(_ name: String) -> Image {
        return Image("\(name)_\(rawValue)", bundle: bundle).renderingMode(.original).resizable()
    }
}

struct DiscMark: View {
    @AppStorage("accent") private var accent = BrandAccent.neutral
    var size: CGFloat = 28

    var body: some View {
        accent.image("horizon")
            .frame(width: size, height: size)
            .accessibilityHidden(true)
    }
}

struct Wordmark: View {
    @AppStorage("accent") private var accent = BrandAccent.neutral
    var size: CGFloat = 15

    var body: some View {
        accent.image("studio")
            .scaledToFit()
            .frame(height: size)
            .accessibilityLabel("Media Core")
    }
}
