import SwiftUI

/// Draw over the live root. The clear aperture exposes whichever screen is ready.
struct StudioOpening: View {
    /// Milliseconds from launch, shared with Android and the manager (brand/README.md).
    private enum Studio {
        static let ink = 200.0, pushIn = 360.0, pushOut = 980.0
        static let lettersIn = 400.0, lettersOut = 780.0
        static let filmIn = 760.0, filmOut = 1340.0
        static let throughIn = 1160.0, holeIn = 1240.0, end = 1700.0
    }

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @AppStorage("accent") private var accent = BrandAccent.neutral
    @State private var started = Date.now
    @State private var finished = false

    var body: some View {
        if !finished && !reduceMotion {
            // Look the artwork up once per pass, not inside the per-frame drawing.
            let word = accent.image("studio"), lens = accent.image("lens")
            TimelineView(.animation) { timeline in
                let t = max(0, timeline.date.timeIntervalSince(started) * 1000)
                Canvas { context, size in
                    paint(&context, size, t, word, lens)
                }
            }
            .ignoresSafeArea()
            .accessibilityHidden(true)
            .contentShape(Rectangle())
            .onTapGesture { finished = true }
            .task {
                started = .now
                try? await Task.sleep(for: .milliseconds(Int(Studio.end)))
                finished = true
            }
        }
    }

    private func paint(_ ctx: inout GraphicsContext, _ size: CGSize, _ t: Double, _ word: Image, _ lens: Image) {
        func ease(_ a: Double, _ b: Double, _ time: Double) -> Double {
            let u = max(0, min(1, (time - a) / (b - a)))
            return u * u * (3 - 2 * u)
        }
        let w = Double(size.width), h = Double(size.height)
        let push = ease(Studio.pushIn, Studio.pushOut, t), through = ease(Studio.throughIn, Studio.end, t)
        let width = min(w * 0.69, h * 1.04), end = hypot(w,h) / 2
        let start = width * 47 / 998, stop = min(w,h) * 0.318
        guard start > 0 else { return }
        let radius = start * pow(stop/start, push) * pow(end * 1.4/stop, through)
        let x = w/2 + width * 228/998 * (1 - push), y = h/2
        let rect = CGRect(origin: .zero, size: size)
        if t > Studio.holeIn {
            let hole = end * ease(Studio.holeIn, Studio.end, t)
            var mask = Path(rect)
            mask.addEllipse(in: CGRect(x: x-hole, y: y-hole, width: 2*hole, height: 2*hole))
            ctx.clip(to: mask, style: FillStyle(eoFill: true))
        }
        ctx.fill(Path(rect), with: .color(Color(red: 12/255, green: 13/255, blue: 16/255)))
        ctx.translateBy(x: x, y: y)
        let ink = ease(0, Studio.ink, t), u = radius / 47
        ctx.opacity = ink * (1 - ease(Studio.lettersIn, Studio.lettersOut, t))
        if t < Studio.lettersOut {
            ctx.draw(word, in: CGRect(x: -727*u, y: -59*u, width: 998*u, height: 118*u))
        }
        ctx.opacity = ink
        let r = radius * 1.05
        ctx.draw(lens, in: CGRect(x: -r, y: -r, width: 2*r, height: 2*r))
        ctx.scaleBy(x: radius * 0.009, y: radius * 0.009)
        // Four 26-unit pitches in one glide, so the holes never stop between steps.
        let travel = 104 * ease(Studio.filmIn, Studio.filmOut, t)
        for i in -3...7 {
            let dx = Double(i) * 26 - travel
            guard abs(dx) < 70 else { continue }
            ctx.opacity = ink * (1 - ease(52,70,abs(dx))) * (0.49 - 0.07 * abs(dx) / 52)
            for dy in [-64.0,64.0] {
                let slot = CGRect(x: dx-5.7, y: dy-3.6, width: 11.4, height: 7.2)
                ctx.fill(Path(roundedRect: slot, cornerRadius: 1.8), with: .color(accent.film))
            }
        }
    }
}

private extension BrandAccent {
    var film: Color {
        let rgb: Int = switch self {
        case .neutral: 0xC7C7C9
        case .mulberry: 0xD6B9D0
        case .dustyRose: 0xE0B6BA
        case .sand: 0xDAC4AC
        case .denim: 0xBBC9E2
        }
        return Color(red: Double(rgb >> 16)/255, green: Double((rgb >> 8) & 255)/255, blue: Double(rgb & 255)/255)
    }
}
