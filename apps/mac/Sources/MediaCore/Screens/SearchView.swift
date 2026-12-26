import SwiftUI

/// Search results as the toolbar's search field is typed in.
struct SearchView: View {
    @EnvironmentObject private var app: AppModel
    let query: String
    @State private var results: [Item]?

    var body: some View {
        Group {
            if let results, results.isEmpty {
                ContentUnavailableView.search(text: query)
            } else if let results {
                PosterGrid(items: results)
            } else {
                ProgressView()
            }
        }
        .navigationTitle("Search")
        .task(id: "\(query)|\(app.reloadToken)") {
            // Wait for typing to pause.
            try? await Task.sleep(nanoseconds: 250_000_000)
            guard !Task.isCancelled, let api = app.api else { return }
            do { results = try await api.search(query) } catch { app.handle(error) }
        }
    }
}
