import SwiftUI

enum LibraryKind { case movies, shows }

enum SortOrder: String, CaseIterable, Identifiable {
    case added = "Recently Added", title = "Title", year = "Year", rating = "Rating"
    var id: String { rawValue }
}

/// Movies or Shows: a responsive poster grid.
struct LibraryView: View {
    @EnvironmentObject private var app: AppModel
    let kind: LibraryKind
    @State private var items: [Item]?
    @AppStorage("librarySort") private var sort: SortOrder = .added
    @AppStorage("libraryUnwatched") private var unwatchedOnly = false

    private var shown: [Item] {
        var xs = items ?? []
        if unwatchedOnly { xs = xs.filter { !$0.watched } }
        switch sort {
        case .added: xs.sort { ($0.added ?? 0) > ($1.added ?? 0) }
        case .title: xs.sort { $0.displayTitle.localizedStandardCompare($1.displayTitle) == .orderedAscending }
        case .year: xs.sort { ($0.displayYear ?? 0) > ($1.displayYear ?? 0) }
        case .rating: xs.sort { ($0.meta?.rating ?? 0) > ($1.meta?.rating ?? 0) }
        }
        return xs
    }

    var body: some View {
        Group {
            if let items, items.isEmpty {
                Notice(symbol: kind == .movies ? "film" : "tv", title: "Nothing Here Yet",
                       detail: "Films and shows appear as soon as they're in the library folder.")
            } else if items != nil {
                ScrollView {
                    LazyVGrid(columns: [GridItem(.adaptive(minimum: 150, maximum: 190), spacing: 22, alignment: .top)],
                              alignment: .leading, spacing: 28) {
                        ForEach(shown) { i in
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
        .navigationTitle(kind == .movies ? "Movies" : "Shows")
        .navigationSubtitle(items.map { "\($0.count) title\($0.count == 1 ? "" : "s")" } ?? "")
        .toolbar {
            ToolbarItem {
                Menu {
                    Picker("Sort By", selection: $sort) {
                        ForEach(SortOrder.allCases) { Text($0.rawValue).tag($0) }
                    }
                    .pickerStyle(.inline)
                    Toggle("Unwatched Only", isOn: $unwatchedOnly)
                } label: {
                    Label("Sort", systemImage: "line.3.horizontal.decrease.circle")
                }
            }
        }
        .reloading(app) {
            guard let api = app.api else { return }
            items = try await kind == .movies ? api.movies() : api.shows()
        }
    }
}

/// Search results as the toolbar's field is typed in.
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
        .navigationTitle("Search")
        .task(id: query) {
            // Wait for typing to pause.
            try? await Task.sleep(nanoseconds: 250_000_000)
            guard !Task.isCancelled, let api = app.api else { return }
            do { results = try await api.search(query) } catch { app.handle(error) }
        }
    }
}
