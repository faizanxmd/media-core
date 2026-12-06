import SwiftUI

/// Search results as the floating search pill is typed in.
struct SearchView: View {
    @EnvironmentObject private var app: AppModel
    let query: String
    @State private var results: [Item]?

    var body: some View {
        Group {
            if let results, results.isEmpty {
                ContentUnavailableView.search(text: query)
            } else if let results {
                ScrollView {
                    LazyVGrid(columns: [GridItem(.adaptive(minimum: 150, maximum: 190), spacing: 22, alignment: .top)],
                              alignment: .leading, spacing: 28) {
                        ForEach(results) { i in
                            NavigationLink(value: Route.item(i.id)) { PosterCard(item: i, width: 150) }
                                .buttonStyle(.plain)
                        }
                    }
                    .padding(28)
                }
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .task(id: "\(query)|\(app.reloadToken)") {
            // Wait for typing to pause.
            try? await Task.sleep(nanoseconds: 250_000_000)
            guard !Task.isCancelled, let api = app.api else { return }
            do { results = try await api.search(query) } catch { app.handle(error) }
        }
    }
}
