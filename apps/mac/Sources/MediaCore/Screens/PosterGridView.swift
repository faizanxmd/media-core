import SwiftUI

/// Movies or Shows: every poster, in the order picked in the toolbar.
struct PosterGridView: View {
    let place: Place
    let items: [Item]
    @AppStorage private var order: LibraryOrder
    @AppStorage private var unwatchedOnly: Bool

    init(place: Place, items: [Item]) {
        self.place = place
        self.items = items
        _order = AppStorage(wrappedValue: .title, "\(place.rawValue)Order")
        _unwatchedOnly = AppStorage(wrappedValue: false, "\(place.rawValue)Unwatched")
    }

    var body: some View {
        let shown = order.arrange(items, unwatchedOnly: unwatchedOnly)
        Group {
            if items.isEmpty {
                Notice(symbol: place.symbol, title: "No \(place.title) Yet",
                       detail: "They show up here once they are in your library.")
            } else if shown.isEmpty {
                Notice(symbol: "checkmark.circle", title: "All Watched",
                       action: ("Show All", { unwatchedOnly = false }))
            } else {
                PosterGrid(items: shown)
            }
        }
        // A place of its own, so each keeps its own scrolling.
        .id(place)
        .navigationTitle(place.title)
        .toolbar {
            ToolbarItem {
                Menu {
                    Picker("Sort By", selection: $order) {
                        ForEach(LibraryOrder.allCases) { Text($0.label).tag($0) }
                    }
                    .pickerStyle(.inline)
                    Toggle("Unwatched Only", isOn: $unwatchedOnly)
                } label: {
                    Label("Sort and Filter", systemImage: "line.3.horizontal.decrease")
                }
                .help("Sort and filter")
            }
        }
    }
}

/// Posters that fill the width, as many across as fit.
struct PosterGrid: View {
    let items: [Item]

    var body: some View {
        ScrollView {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 150, maximum: 210), spacing: 24, alignment: .top)],
                      alignment: .leading, spacing: 30) {
                ForEach(items) { item in
                    NavigationLink(value: Route.item(item.pageID)) { PosterCard(item: item, width: nil) }
                        .buttonStyle(.plain)
                }
            }
            .padding(28)
        }
    }
}
