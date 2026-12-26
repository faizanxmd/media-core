import Foundation
import Observation

/// Where the film is, on its own: it changes ten times a second, so only the views that read it
/// (the timeline and its two times) are drawn again.
@MainActor
@Observable
final class PlaybackClock {
    var positionMs: Int64 = 0
    var durationMs: Int64 = 0
    var bufferedMs: Int64 = 0
    /// Where the timeline is being dragged to.
    var scrubMs: Int64?

    var shownMs: Int64 { scrubMs ?? positionMs }
}
