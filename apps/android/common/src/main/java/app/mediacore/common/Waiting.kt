package app.mediacore.common

import androidx.annotation.OptIn
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import app.mediacore.player.CorePlayer

/**
 * What the TV and the phone say while the film isn't moving: nothing at first, then a turning ring, then a calm line under it.
 * It names the network only when the player knows it is the network, and the internet only on the server's word.
 * What was really shown, and for how long, goes into the player's record for the Journal.
 */
@OptIn(UnstableApi::class)
internal class Waiting(private val player: CorePlayer, private val st: WatchState<*>) {
    private var stuckSince = 0L // when loading, or a silent freeze, began
    private var movedAt = 0L // the last seek or skip: loading after it is quiet, then a ring, then a line
    private var lastPos = -1L
    private var lastPosAt = 0L

    // for the record
    private var kind: String? = null
    private var reason = "viewing"
    private var ringSince = 0L
    private var lineSince = 0L
    private var lineKind: String? = null
    private var freezeSince = 0L

    /** Whether to show the ring now. The line goes to [WatchState.stallNote]. */
    fun look(now: Long, retrying: Boolean): Boolean {
        val pos = player.currentPosition
        val loading = player.playbackState == Player.STATE_BUFFERING
        // while a call or another app has the sound, the film stands still on purpose
        val held = player.playbackSuppressionReason != Player.PLAYBACK_SUPPRESSION_REASON_NONE
        val watching = st.firstFrame && player.playWhenReady && !held && st.mode != Mode.Scrub && st.error == null

        // the player says it plays, but the clock stands still (it recovers a stalled decoder by itself)
        if (!watching || player.playbackState != Player.STATE_READY || pos != lastPos) {
            lastPos = pos
            lastPosAt = now
        }
        val frozen = now - lastPosAt > 1_500L
        recordFreeze(frozen, now, pos)

        val stuck = loading || frozen || retrying
        val moving = movingFor(now) < NAV_NOTE_MS
        if (!stuck || !watching) {
            stuckSince = 0L
            say(null, null)
        } else {
            if (stuckSince == 0L) stuckSince = now
            val waited = now - stuckSince
            val long = waited >= 10_000L
            when {
                retrying -> say("connection_lost", "Connection lost · Reconnecting…")
                player.networkTrouble && long -> say("unreachable", "Can't reach ${Api.name} · Retrying…")
                player.networkTrouble -> say("reconnecting", "Reconnecting to ${Api.name}…")
                player.filmLate -> say("film_late", "Waiting for the internet · Still trying…")
                player.tooHeavy -> say("too_heavy", HEAVY_NOTE)
                moving -> say(null, null) // a big 4K file can take a moment to land: no reason to blame the connection
                frozen -> if (long) say("recovering", "Still recovering playback…") else say(null, null)
                long -> say("loading", "Still loading…")
                waited >= NAV_QUIET_MS -> say("buffering", "Buffering…")
                else -> say(null, null)
            }
        }
        reason = if (frozen) "freeze" else if (moving) "nav" else "viewing"
        val quiet = watching && moving && kind == null && movingFor(now) < NAV_QUIET_MS
        return stuck && !quiet
    }

    /** Look often: a ring or a line may be due any moment. */
    fun busy(now: Long) = st.stallNote != null || movingFor(now) < NAV_NOTE_MS

    /** A seek or skip to [to]: loading after it is no stall. */
    fun moved(to: Long, now: Long) {
        movedAt = now
        stuckSince = 0L
        st.stallNote = null
        lastPos = to
        lastPosAt = now
    }

    /** Another title. */
    fun reset() {
        movedAt = 0L
        stuckSince = 0L
        ringSince = 0L
        lineSince = 0L
        lineKind = null
        freezeSince = 0L
        say(null, null)
    }

    private fun movingFor(now: Long) = if (movedAt == 0L) Long.MAX_VALUE else now - movedAt

    private fun say(kind: String?, line: String?) {
        this.kind = kind
        st.stallNote = line
    }

    // ---------- the record ----------

    private fun recordFreeze(frozen: Boolean, now: Long, pos: Long) {
        if (frozen && freezeSince == 0L) {
            freezeSince = now
            player.recordUiEvent("ui_freeze", "started|pos_ms=$pos")
        } else if (!frozen && freezeSince > 0L) {
            player.recordUiEvent("ui_freeze", "ended|dur_ms=${now - freezeSince}|pos_ms=$pos")
            freezeSince = 0L
        }
    }

    /** The ring, and the line under it, came on screen or left it. */
    fun shown(ring: Boolean, line: Boolean, now: Long) {
        if (ring && ringSince == 0L) {
            ringSince = now
            player.recordUiEvent("ui_spinner", "shown|$reason")
        } else if (!ring && ringSince > 0L) {
            player.recordUiEvent("ui_spinner", "hidden|dur_ms=${now - ringSince}")
            ringSince = 0L
        }
        val shows = if (ring && line) kind else null
        if (shows == lineKind) return
        lineKind?.let { player.recordUiEvent("ui_warning", "hidden|kind=$it|dur_ms=${now - lineSince}") }
        shows?.let { player.recordUiEvent("ui_warning", "shown|kind=$it|net=${player.networkTrouble}") }
        lineKind = shows
        lineSince = now
    }

    private companion object {
        /** After a seek or skip: this long with no sign of loading, then a ring alone until [NAV_NOTE_MS]. */
        const val NAV_QUIET_MS = 1_500L
        const val NAV_NOTE_MS = 4_000L
    }
}
