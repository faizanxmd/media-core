import SwiftUI

/// Shown on launch when the server has more than one profile.
struct ProfilePickerView: View {
    @EnvironmentObject private var app: AppModel

    private let columns = [GridItem(.adaptive(minimum: 132, maximum: 156), spacing: 28)]

    var body: some View {
        VStack(spacing: 36) {
            Spacer()
            Wordmark(size: 16)
            Text("Who's watching?")
                .font(.system(size: 32, weight: .bold))
                .foregroundStyle(Theme.paper)

            // One centred row when they fit, else as many rows as it takes.
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 28) { tiles }
                LazyVGrid(columns: columns, spacing: 28) { tiles }
            }
            .frame(maxWidth: 720)
            .padding(.horizontal, 40)

            Spacer()
            Spacer()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var tiles: some View {
        ForEach(app.profiles) { profile in
            ProfileTile(profile: profile, isLastUsed: profile.id == app.profileID) {
                withAnimation(.easeInOut(duration: 0.2)) { app.pickProfile(profile.id) }
            }
        }
    }
}

private struct ProfileTile: View {
    let profile: ProfileInfo
    let isLastUsed: Bool
    let select: () -> Void
    @State private var hover = false

    private var initials: String {
        let parts = profile.name.split(separator: " ")
        let letters = parts.prefix(2).compactMap(\.first).map(String.init).joined()
        return letters.isEmpty ? "?" : letters.uppercased()
    }

    var body: some View {
        Button(action: select) {
            VStack(spacing: 12) {
                ZStack {
                    Circle()
                        .fill(hover ? Theme.paper : Theme.raised)
                        .frame(width: 96, height: 96)
                        .overlay(
                            Circle()
                                .strokeBorder(
                                    hover ? Theme.paper : (isLastUsed ? Theme.paper.opacity(0.45) : Theme.hairline),
                                    lineWidth: hover ? 2.5 : (isLastUsed ? 1.5 : 1)
                                )
                        )
                        .shadow(color: .black.opacity(hover ? 0.55 : 0.25), radius: hover ? 16 : 6, y: hover ? 8 : 3)
                    Text(initials)
                        .font(.system(size: 30, weight: .semibold))
                        .foregroundStyle(hover ? Theme.ink : Theme.paper)
                }
                .scaleEffect(hover ? 1.06 : 1)

                Text(profile.name)
                    .font(.callout.weight(hover || isLastUsed ? .semibold : .medium))
                    .foregroundStyle(hover ? Theme.paper : Theme.secondary)
                    .lineLimit(1)
            }
            .frame(width: 128)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .focusEffectDisabled()
        .onHover { h in
            withAnimation(.spring(response: 0.28, dampingFraction: 0.78)) { hover = h }
        }
    }
}
