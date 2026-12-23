package app.mediacore.phone

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import app.mediacore.common.TrackOption
import app.mediacore.common.WatchActions
import app.mediacore.common.WatchState

enum class Sheet { Quality, Audio, Subtitles, Episodes }

/** What only the phone's player shows. */
class PlayerState : WatchState<Sheet>() {
    var resolution by mutableStateOf<String?>(null)
    var zoomed by mutableStateOf(false)
    var inPip by mutableStateOf(false)
    var copies by mutableStateOf<List<TrackOption>>(emptyList()) // the same title in other qualities
    /** Highlights the subtitles button; the list's first row is Off. */
    val subsActive get() = text.isNotEmpty() && !text.first().selected
}

interface PlayerActions : WatchActions<Sheet> {
    fun skip(dir: Int)
    fun scrubStart()
    fun scrubMove(ms: Long)
    fun scrubEnd()
    /** The drag ended without landing (the gesture was cancelled): as if it never happened. */
    fun scrubCancel()
    fun toggleZoom()
    fun tapped()
}
