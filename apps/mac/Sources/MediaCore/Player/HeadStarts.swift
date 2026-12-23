import CCorePlayer
import Foundation

/// One film made ready before Play (a title page is open), handed to the player that opens
/// the same item and start, or let go. Only one is kept: a stale one, or one for anything but
/// what is opened, is cancelled rather than left holding a connection and buffers.
@MainActor
final class HeadStarts {
    static let shared = HeadStarts()
    /// How long a head start stays good: its resume point and signed URL age.
    static let maxAge: TimeInterval = 120
    private var warm: (key: String, handle: OpaquePointer, options: OpenOptions, at: Date)?
    /// The screens that want the current head start; when the last lets go, it is cancelled.
    private var owners: Set<UUID> = []

    private func fresh(_ at: Date) -> Bool { Date().timeIntervalSince(at) < Self.maxAge }

    /// Warms `key` for `owner` (a screen). The same key, still fresh, is shared rather than
    /// started again; anything else warm is cancelled first.
    func start(key: String, options: OpenOptions, owner: UUID? = nil) {
        if let w = warm, w.key == key, fresh(w.at) {
            if let owner { owners.insert(owner) }
            return
        }
        cancel()
        guard let h = options.withPointer({ core_head_start_begin($0) }) else { return }
        warm = (key, h, options, Date())
        if let owner { owners.insert(owner) }
    }

    /// The head start for `key`, if it is fresh; the caller hands it to `openPrepared`. Whatever
    /// else is warm (another item or start, or too old) is cancelled, since the player is now
    /// opening something it can't use.
    func take(key: String) -> OpaquePointer? {
        guard let w = warm else { return nil }
        guard w.key == key, fresh(w.at) else {
            cancel()
            return nil
        }
        warm = nil
        owners.removeAll()
        return w.handle
    }

    /// `owner` (a screen leaving) no longer wants the head start: it is cancelled once no screen
    /// does, so leaving one page never cancels what the next page just started or shares.
    func release(owner: UUID) {
        guard owners.remove(owner) != nil, owners.isEmpty else { return }
        cancel()
    }

    func cancel() {
        if let w = warm { core_head_start_cancel(w.handle) }
        warm = nil
        owners.removeAll()
    }
}

/// Full items the library screens already loaded, so a player window can open the film
/// at once instead of first asking the server for it again (it still asks, in parallel,
/// for what plays next).
@MainActor
final class ItemStash {
    static let shared = ItemStash()
    private var items: [String: (item: Item, at: Date)] = [:]

    func put(_ item: Item) {
        items[item.id] = (item, Date())
        if items.count > 32 {
            items = items.filter { Date().timeIntervalSince($0.value.at) < 120 }
        }
    }

    /// The item, if it was stashed in the last two minutes (its resume point is still good).
    func get(_ id: String) -> Item? {
        guard let e = items[id], Date().timeIntervalSince(e.at) < 120 else { return nil }
        return e.item
    }

    func clear() {
        items.removeAll()
    }
}
