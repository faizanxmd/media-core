package app.mediacore.common

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue

/** Hidden: just the picture. Scrub: the film waits while a place in it is looked for. Full: title, bar and controls. */
enum class Mode { Hidden, Scrub, Full }

/**
 * What the player's screen shows, on the TV and the phone; [WatchActivity] writes it, Compose reads it.
 * Each app adds what only its own screen has. [S]: the panels it can open.
 */
open class WatchState<S : Any> {
    var mode by mutableStateOf(Mode.Hidden)
    var sheet by mutableStateOf<S?>(null)
    var playing by mutableStateOf(false) // what you asked for: a moment's loading doesn't flip Pause to Play
    var buffering by mutableStateOf(true)
    var firstFrame by mutableStateOf(false) // until then: artwork instead of a black screen
    var pos by mutableLongStateOf(0L)
    var buffered by mutableLongStateOf(0L)
    var dur by mutableLongStateOf(0L)
    var scrub by mutableStateOf<Long?>(null) // where you'll land while still skipping or scrubbing
    var skipped by mutableIntStateOf(0) // signed seconds the last few taps add up to
    var title by mutableStateOf("")
    var sub by mutableStateOf("") // year, or "S1, E2 · Its title"
    var cover by mutableStateOf<String?>(null)
    var outage by mutableStateOf<String?>(null) // TorBox doesn't answer: how much film is saved, shown with the title
    var stallNote by mutableStateOf<String?>(null) // why it waits, under the ring when that drags on
    var offer by mutableStateOf<Offer?>(null)
    var nextLeft by mutableLongStateOf(0L) // ms until the next episode starts by itself
    var hasNext by mutableStateOf(false)
    var error by mutableStateOf<PlayError?>(null)
    var audio by mutableStateOf<List<TrackOption>>(emptyList())
    var text by mutableStateOf<List<TrackOption>>(emptyList())
    var episodes by mutableStateOf<List<TrackOption>>(emptyList())
    var thumbs: ThumbStore? = null // scrub pictures
}

/** What to say while a film too heavy for the connection loads. */
const val HEAVY_NOTE = "This film is a bit heavy for your connection · Loading more so it plays smoothly"

/** The next episode starts by itself after this long on its card. */
const val NEXT_COUNTDOWN_MS = 10_000L

/** [next]: go on to the next episode; else skip the intro. */
data class Offer(val next: Boolean, val title: String, val detail: String = "", val still: String? = null)
data class PlayError(val title: String, val message: String, val detail: String)
class TrackOption(val title: String, val detail: String, val selected: Boolean, val image: String? = null, val pick: () -> Unit)

/** What the buttons on any player screen do. */
interface WatchActions<S : Any> {
    fun togglePlay()
    fun next()
    fun takeOffer()
    fun openSheet(s: S)
    fun closeSheet()
    fun retry()
    /** The ring, and the note under it, came on screen or left it. */
    fun loadingVisible(visible: Boolean, hasNote: Boolean)
    fun close()
}
