import SwiftUI

/// Search, Back and Refresh, for the library window in front.
struct LibraryCommands: Commands {
    @ObservedObject var app: AppModel
    @FocusedValue(LibraryNavigation.self) private var library

    var body: some Commands {
        CommandGroup(after: .pasteboard) {
            Divider()
            Button("Search") { library?.searching = true }
                .keyboardShortcut("f")
                .disabled(library == nil)
        }
        CommandGroup(before: .sidebar) {
            Button("Back") { library?.back() }
                .keyboardShortcut("[")
                .disabled(library?.path.isEmpty != false)
            Button("Refresh") { app.reload() }
                .keyboardShortcut("r")
                .disabled(app.connection != .ready)
            Divider()
        }
    }
}
