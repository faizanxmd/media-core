import SwiftUI

/// The subtitles on screen now: words at the foot (or top), Blu-ray pictures where the disc put them.
struct SubtitleOverlay: View {
    let cues: [CuePiece]
    let video: CGRect
    let hudUp: Bool

    var body: some View {
        let scale = video.height / 1080
        let topTexts = cues.compactMap { c -> (Int, String)? in
            if case .text(let id, let t, true) = c { return (id, t) }
            return nil
        }
        let bottomTexts = cues.compactMap { c -> (Int, String)? in
            if case .text(let id, let t, false) = c { return (id, t) }
            return nil
        }
        ZStack(alignment: .topLeading) {
            ForEach(cues) { c in
                if case .bitmap(_, let image, let rect, let canvas) = c {
                    let kw = canvas.width > 0 ? video.width / canvas.width : 1
                    let kh = canvas.height > 0 ? video.height / canvas.height : kw
                    let k = min(kw, kh)
                    let bw = rect.width * k
                    let bh = rect.height * k
                    let cx = video.minX + (video.width - canvas.width * k) / 2 + rect.midX * k
                    let cy = min(video.maxY - bh / 2, max(video.minY + bh / 2, video.minY + (video.height - canvas.height * k) / 2 + rect.midY * k))
                    Image(decorative: image, scale: 1)
                        .resizable()
                        .interpolation(.high)
                        .frame(width: bw, height: bh)
                        .position(x: cx, y: cy)
                }
            }
            if !topTexts.isEmpty {
                VStack(spacing: 4) {
                    ForEach(topTexts, id: \.0) { _, text in
                        subtitleLine(text, scale: scale)
                    }
                }
                .frame(width: video.width * 0.86)
                .position(x: video.midX, y: video.minY + video.height * 0.1)
            }
            if !bottomTexts.isEmpty {
                VStack(spacing: 4) {
                    ForEach(bottomTexts, id: \.0) { _, text in
                        subtitleLine(text, scale: scale)
                    }
                }
                .frame(width: video.width * 0.86)
                .position(x: video.midX, y: video.maxY - video.height * (hudUp ? 0.17 : 0.08))
                .animation(.easeOut(duration: 0.2), value: hudUp)
            }
        }
        .allowsHitTesting(false)
    }

    private func subtitleLine(_ text: String, scale: CGFloat) -> some View {
        Text(styled(text))
            .font(.system(size: max(16, 46 * scale), weight: .medium))
            .foregroundStyle(.white)
            .multilineTextAlignment(.center)
            .shadow(color: .black.opacity(0.95), radius: 2, x: 0, y: 1)
            .shadow(color: .black.opacity(0.6), radius: 6)
            .padding(.horizontal, 6 * scale)
    }

    /// The Rust player keeps italics as <i>…</i>; anything else tag-like is dropped.
    private func styled(_ s: String) -> AttributedString {
        var out = AttributedString()
        var italic = false
        var rest = Substring(s)
        func add(_ text: Substring) {
            var piece = AttributedString(String(text))
            if italic { piece.inlinePresentationIntent = .emphasized }
            out += piece
        }
        while !rest.isEmpty {
            guard let open = rest.firstIndex(of: "<"), let close = rest[open...].firstIndex(of: ">") else {
                add(rest)
                break
            }
            add(rest[..<open])
            let tag = rest[rest.index(after: open)..<close].lowercased()
            if tag == "i" { italic = true } else if tag == "/i" { italic = false }
            rest = rest[rest.index(after: close)...]
        }
        return out
    }
}
