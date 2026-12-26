import Foundation
import Observation

enum Route: Hashable {
    case item(String)
}

/// Where one library window is: its place, the pages opened over it, and what is searched for.
@MainActor
@Observable
final class LibraryNavigation {
    var place: Place = .home
    var path: [Route] = []
    var query = ""
    /// Whether the search field has the keyboard.
    var searching = false

    var hasQuery: Bool { !query.trimmingCharacters(in: .whitespaces).isEmpty }

    /// The sidebar's selection: none while search results show, so any place can be picked again.
    var selection: Place? {
        get { hasQuery ? nil : place }
        set {
            guard let newValue else { return }
            place = newValue
            path = []
            query = ""
        }
    }

    func back() { _ = path.popLast() }
}

/// The library as the server last sent it, shared by Home, Movies and Shows.
@MainActor
@Observable
final class LibraryFeed {
    private(set) var home: HomeFeed?
    private(set) var failed: String?
    /// Counts the loads, for what has to follow each one.
    private(set) var loads = 0

    func load(_ api: APIClient) async throws {
        do {
            home = try await api.home()
            failed = nil
            loads += 1
        } catch {
            if home == nil, !(error is CancellationError) { failed = error.localizedDescription }
            throw error
        }
    }
}

/// The order of a poster grid.
enum LibraryOrder: String, CaseIterable, Identifiable {
    case title, newest, rating
    var id: String { rawValue }

    var label: String {
        switch self {
        case .title: return "Title"
        case .newest: return "Release Year"
        case .rating: return "Rating"
        }
    }

    /// `items` in this order; the server sends them by title, which also settles ties.
    func arrange(_ items: [Item], unwatchedOnly: Bool) -> [Item] {
        let shown = unwatchedOnly ? items.filter { !$0.seen } : items
        switch self {
        case .title: return shown
        case .newest: return Self.descending(shown) { Double($0.displayYear ?? 0) }
        case .rating: return Self.descending(shown) { $0.meta?.rating ?? 0 }
        }
    }

    private static func descending(_ items: [Item], by value: (Item) -> Double) -> [Item] {
        items.enumerated().sorted { a, b in
            let (x, y) = (value(a.element), value(b.element))
            return x == y ? a.offset < b.offset : x > y
        }.map(\.element)
    }
}

private extension Item {
    /// A show counts as seen once no episode is left.
    var seen: Bool { isShow ? unseen.map { $0 == 0 } ?? watched : watched }
}
