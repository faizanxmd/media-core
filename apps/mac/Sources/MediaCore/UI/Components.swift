import AppKit
import SwiftUI

/// Artwork from the server (it needs the device key, so not AsyncImage).
struct RemoteImage: View {
    @EnvironmentObject private var app: AppModel
    let url: URL?
    var contentMode: ContentMode = .fill
    var alignment: Alignment = .center
    /// The graphite fill behind artwork while it loads. Off for title logos: they are
    /// transparent PNGs and must sit straight on the backdrop with no box behind them.
    var placeholder = true
    @State private var image: NSImage?

    var body: some View {
        Group {
            if contentMode == .fill {
                Color.clear
                    .background(placeholder ? Theme.raised : Color.clear)
                    .overlay(alignment: alignment) {
                        if let image {
                            Image(nsImage: image)
                                .resizable()
                                .aspectRatio(contentMode: .fill)
                                .transition(.opacity)
                        }
                    }
                    .clipped()
            } else {
                ZStack(alignment: alignment) {
                    if placeholder { Theme.raised } else { Color.clear }
                    if let image {
                        Image(nsImage: image)
                            .resizable()
                            .aspectRatio(contentMode: .fit)
                            .transition(.opacity)
                    }
                }
            }
        }
        .task(id: url) {
            guard let url, let api = app.api else { image = nil; return }
            if let c = ImageStore.shared.cached(url) { image = c; return }
            let img = await ImageStore.shared.load(url, api: api)
            guard !Task.isCancelled else { return }
            withAnimation(.easeOut(duration: 0.25)) { image = img }
        }
    }
}

/// The wide picture at the top of Home and of a title's page, fading into the page. On macOS 26
/// it carries on, blurred, under the sidebar.
struct Backdrop: View {
    @EnvironmentObject private var app: AppModel
    let path: String?
    let height: CGFloat

    var body: some View {
        picture
            .overlay(LinearGradient(colors: [.clear, Theme.background.opacity(0.65), Theme.background],
                                    startPoint: .init(x: 0.5, y: 0.4), endPoint: .bottom))
            .overlay(LinearGradient(colors: [Theme.background.opacity(0.85), .clear],
                                    startPoint: .leading, endPoint: .init(x: 0.6, y: 0.5)))
    }

    @ViewBuilder
    private var picture: some View {
        let image = RemoteImage(url: app.api?.image(path, size: "w1920"), alignment: .top)
            .frame(height: height)
            .frame(maxWidth: .infinity)
            .clipped()
        #if compiler(>=6.2)
        if #available(macOS 26, *) { image.backgroundExtensionEffect() } else { image }
        #else
        image
        #endif
    }
}

extension View {
    /// For pages with a `Backdrop`: the picture runs up behind the toolbar, which shows its
    /// buttons alone. `title` still names the window.
    func backdropPage(_ title: String) -> some View {
        navigationTitle(title)
            .toolbar(removing: .title)
            .toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
    }
}

/// Keeps the toolbar buttons after it on the right, on pages with no title to push them there.
struct FlexibleToolbarSpace: ToolbarContent {
    var body: some ToolbarContent {
        #if compiler(>=6.2)
        if #available(macOS 26, *) {
            ToolbarSpacer(.flexible)
        } else {
            ToolbarItem { Spacer() }
        }
        #else
        ToolbarItem { Spacer() }
        #endif
    }
}

/// A small label on artwork: "4K", "DV", "HDR10".
struct Badge: View {
    let text: String
    var body: some View {
        Text(text)
            .font(.system(size: 9.5, weight: .bold))
            .tracking(0.4)
            .padding(.horizontal, 5)
            .padding(.vertical, 2)
            .background(text == "DV" ? AnyShapeStyle(Theme.paper) : AnyShapeStyle(.black.opacity(0.62)),
                        in: RoundedRectangle(cornerRadius: 4, style: .continuous))
            .foregroundStyle(text == "DV" ? Theme.ink : .white)
    }
}

struct ProgressLine: View {
    @AppStorage("accent") private var accent = BrandAccent.neutral
    let value: Double
    var height: CGFloat = 3
    var body: some View {
        GeometryReader { g in
            ZStack(alignment: .leading) {
                Capsule().fill(.white.opacity(0.22))
                Capsule().fill(accent.ink).frame(width: max(height, g.size.width * value))
            }
        }
        .frame(height: height)
    }
}

/// A poster with hover lift, badges and a progress line; without a width it fills its column.
struct PosterCard: View {
    @EnvironmentObject private var app: AppModel
    let item: Item
    var width: CGFloat? = 160
    @State private var hover = false

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            RemoteImage(url: app.api?.image(item.meta?.poster, size: "w342"))
                .aspectRatio(2 / 3, contentMode: .fit)
                .frame(width: width)
                .overlay(alignment: .topLeading) {
                    HStack(spacing: 4) { ForEach(item.badges, id: \.self) { Badge(text: $0) } }.padding(7)
                }
                .overlay(alignment: .topTrailing) {
                    if item.watched {
                        Image(systemName: "checkmark.circle.fill")
                            .symbolRenderingMode(.palette)
                            .foregroundStyle(Theme.ink, Theme.paper)
                            .padding(7)
                    } else if let n = item.unseen, n > 0, item.isShow {
                        Text("\(n)")
                            .font(.caption2.weight(.bold).monospacedDigit())
                            .foregroundStyle(Theme.ink)
                            .padding(.horizontal, 6).padding(.vertical, 2)
                            .background(Theme.paper, in: Capsule())
                            .padding(7)
                    }
                }
                .overlay(alignment: .bottom) {
                    if item.inProgress { ProgressLine(value: item.progress).padding(8) }
                }
                .overlay {
                    if item.meta?.poster == nil {
                        Text(item.displayTitle)
                            .font(.headline)
                            .multilineTextAlignment(.center)
                            .foregroundStyle(Theme.secondary)
                            .padding()
                    }
                }
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(hover ? Theme.paper.opacity(0.85) : Theme.hairline, lineWidth: hover ? 2 : 1))
                .shadow(color: .black.opacity(hover ? 0.55 : 0.3), radius: hover ? 18 : 6, y: hover ? 12 : 4)
                .scaleEffect(hover ? 1.04 : 1)
            VStack(alignment: .leading, spacing: 1) {
                Text(item.displayTitle).font(.callout.weight(.medium)).lineLimit(1)
                Text(caption).font(.caption).foregroundStyle(Theme.secondary).lineLimit(1)
            }
            .frame(width: width, alignment: .leading)
        }
        .onHover { h in withAnimation(.spring(response: 0.3, dampingFraction: 0.75)) { hover = h } }
        .accessibilityElement(children: .combine)
    }

    private var caption: String {
        if item.isShow {
            let n = item.seasons?.count ?? item.count ?? 0
            return [item.displayYear.map(String.init), n > 0 ? "\(n) season\(n == 1 ? "" : "s")" : nil]
                .compactMap { $0 }.joined(separator: " · ")
        }
        return item.displayYear.map(String.init) ?? ""
    }
}

/// A 16:9 card for Continue Watching and episodes.
struct WideCard: View {
    @EnvironmentObject private var app: AppModel
    let item: Item
    var width: CGFloat = 300
    @State private var hover = false

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            RemoteImage(url: app.api?.image(item.widePicture, size: "w780"))
                .frame(width: width, height: width * 9 / 16)
                .overlay(alignment: .bottom) {
                    if item.progress > 0 { ProgressLine(value: item.progress).padding(10) }
                }
                .overlay {
                    Image(systemName: "play.fill")
                        .font(.title2)
                        .foregroundStyle(.white)
                        .frame(width: 46, height: 46)
                        .glassCircle()
                        .opacity(hover ? 1 : 0)
                }
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(hover ? Theme.paper.opacity(0.85) : Theme.hairline, lineWidth: hover ? 2 : 1))
                .shadow(color: .black.opacity(hover ? 0.5 : 0.25), radius: hover ? 16 : 5, y: hover ? 10 : 3)
                .scaleEffect(hover ? 1.03 : 1)
            VStack(alignment: .leading, spacing: 1) {
                Text(item.isEpisode ? (item.show ?? item.displayTitle) : item.displayTitle)
                    .font(.callout.weight(.medium)).lineLimit(1)
                Text(caption).font(.caption.monospacedDigit()).foregroundStyle(Theme.tertiary).lineLimit(1)
            }
            .frame(width: width, alignment: .leading)
        }
        .onHover { h in withAnimation(.spring(response: 0.3, dampingFraction: 0.75)) { hover = h } }
        .accessibilityElement(children: .combine)
    }

    private var caption: String {
        let left = max(0, item.durationMs - item.positionMs)
        let remain = item.progress > 0 && left > 0 ? "\(Format.runtime(minutes: Int(left / 60_000))) left" : nil
        if item.isEpisode {
            return [item.episodeCode, item.title, remain].compactMap { $0 }.joined(separator: " · ")
        }
        return remain ?? (item.displayYear.map(String.init) ?? "")
    }
}

/// A titled horizontal row.
struct Shelf<Content: View>: View {
    let title: String
    @ViewBuilder var content: () -> Content

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(title)
                .font(.title3.weight(.semibold))
                .padding(.horizontal, 28)
            ScrollView(.horizontal, showsIndicators: false) {
                LazyHStack(alignment: .top, spacing: 18) { content() }
                    .padding(.horizontal, 28)
                    .padding(.vertical, 12)
            }
            .scrollClipDisabled()
        }
    }
}

/// A centred message with an optional action, for empty and failed states.
struct Notice: View {
    let symbol: String
    let title: String
    var detail: String?
    var action: (String, () -> Void)?

    var body: some View {
        ContentUnavailableView {
            Label(title, systemImage: symbol)
        } description: {
            if let detail { Text(detail) }
        } actions: {
            if let action { Button(action.0, action: action.1) }
        }
    }
}
