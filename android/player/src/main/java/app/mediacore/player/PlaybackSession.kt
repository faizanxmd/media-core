package app.mediacore.player

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.widget.Toast
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.common.TrackSelectionParameters
import androidx.media3.common.Tracks
import androidx.media3.common.util.UnstableApi
import app.mediacore.core.Api
import app.mediacore.core.Item
import app.mediacore.core.MissingDownload
import app.mediacore.core.Offline
import app.mediacore.core.PlaybackQueue
import app.mediacore.core.PlaybackReports
import app.mediacore.core.PreparedQueue
import app.mediacore.core.Viewer
import app.mediacore.core.authHeaderLines
import app.mediacore.core.itemTitles
import app.mediacore.core.langKey
import app.mediacore.core.langName
import app.mediacore.core.mins
import app.mediacore.core.objects
import app.mediacore.core.startPosMs
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject

class TrackOption(val title: String, val detail: String, val selected: Boolean, val image: String? = null, val pick: () -> Unit)

class TrackMenu(val audio: List<TrackOption>, val text: List<TrackOption>, val subsActive: Boolean)

/** One queue and progress owner for the lifetime of a TV or phone playback activity. */
@UnstableApi
class PlaybackSession(private val activity: Activity, saved: Bundle?) {
    private val intent = activity.intent
    private val reports = Api.viewer().let { viewer ->
        PlaybackReports(Viewer(
            intent.getStringExtra("serverScope") ?: viewer.server,
            intent.getStringExtra("viewer") ?: viewer.profile,
        ))
    }
    private var localIds = emptySet<String>()
    private var warmedNext: String? = null
    private var finished = false
    private var index = saved?.getInt("index") ?: intent.getIntExtra("index", 0)
    private var position = saved?.getLong("pos") ?: intent.getLongExtra("pos", 0L)
    var playing = saved?.getBoolean("playing", true) ?: true
        private set
    var queue = emptyList<JSONObject>()
        private set
    var currentId = ""
        private set
    val current get() = queue.firstOrNull { it.optString("id") == currentId }

    suspend fun prepare() = PlaybackQueue.prepare(activity, intent, Companion::itemFor)

    // Called only when the activity is started, after any pending recreation.
    fun start(result: Result<PreparedQueue<MediaItem>>, initialize: (Int, Long, List<MediaItem>) -> Unit) {
        if (activity.isFinishing) return
        val prepared = result.getOrNull()
        if (prepared == null || index !in prepared.entries.indices) {
            val message = if (result.exceptionOrNull() is MissingDownload)
                "Offline copy unavailable. Download it again." else "Reopen this title to play it."
            Toast.makeText(activity, message, Toast.LENGTH_LONG).show()
            activity.finish()
            return
        }
        queue = prepared.entries
        localIds = prepared.localIds
        currentId = queue[index].optString("id")
        initialize(index, position, prepared.items)
    }

    fun remember(player: Player, committedPosition: Long, play: Boolean) {
        index = player.currentMediaItemIndex
        position = committedPosition.coerceAtLeast(0)
        playing = play
    }

    fun save(out: Bundle) {
        out.putInt("index", index)
        out.putLong("pos", position)
        out.putBoolean("playing", playing)
    }

    fun transition(item: MediaItem?, reason: Int): Boolean {
        if (reason == Player.MEDIA_ITEM_TRANSITION_REASON_AUTO) complete()
        val changed = item?.mediaId != currentId
        currentId = item?.mediaId.orEmpty()
        finished = false
        return changed
    }

    fun complete() = report(0, 0, true)

    fun report(pos: Long, duration: Long, ended: Boolean) {
        if (currentId.isEmpty() || finished) return
        val payload = reports.next(currentId, pos, duration.coerceAtLeast(0), ended)
        Offline.report(reports.owner, payload, currentId in localIds)
        finished = ended
    }

    fun episodes(select: (Int, Boolean) -> Unit): List<TrackOption> =
        if (queue.size < 2) emptyList() else queue.mapIndexed { i, j ->
            val dur = j.optJSONObject("info")?.optDouble("dur", 0.0) ?: 0.0
            TrackOption(
                "${j.optInt("episode")}. ${j.optString("title")}",
                dur.takeIf { it > 0 }?.let { mins((it * 1000).toLong()) } ?: "",
                j.optString("id") == currentId,
                Api.img(j.optJSONObject("meta")?.optString("still")?.ifEmpty { null }, "w500"),
            ) {
                select(i, j.optString("id") != currentId)
            }
        }

    fun tracks(
        tracks: Tracks, textDetail: (Format) -> String,
        pickAudio: (Tracks.Group, Int) -> Unit, pickText: (Tracks.Group?, Int) -> Unit,
    ): TrackMenu {
        val audio = mutableListOf<TrackOption>()
        val text = mutableListOf<TrackOption>()
        var anyText = false
        for (g in tracks.groups) {
            for (i in 0 until g.length) {
                if (!g.isTrackSupported(i)) continue
                val f = g.getTrackFormat(i)
                val sel = g.isTrackSelected(i)
                when (g.type) {
                    C.TRACK_TYPE_AUDIO -> audio += TrackOption(langName(f.language, f.label), PlayerHelpers.audioDetail(f), sel) { pickAudio(g, i) }
                    C.TRACK_TYPE_TEXT -> {
                        if (sel) anyText = true
                        text += TrackOption(langName(f.language, f.label), textDetail(f), sel) { pickText(g, i) }
                    }
                }
            }
        }
        // two rows still alike ("English", "English"): number them, so each one can be told apart and picked
        val dupes = text.groupingBy { it.title to it.detail }.eachCount().filterValues { it > 1 }.keys
        if (dupes.isNotEmpty()) {
            val seen = mutableMapOf<Pair<String, String>, Int>()
            for (k in text.indices) {
                val o = text[k]
                val key = o.title to o.detail
                if (key !in dupes) continue
                val n = (seen[key] ?: 0) + 1
                seen[key] = n
                text[k] = TrackOption(o.title, listOf(o.detail, "Track $n").filter { it.isNotEmpty() }.joinToString(" · "), o.selected, o.image, o.pick)
            }
        }
        if (text.isNotEmpty()) text.add(0, TrackOption("Off", "", !anyText) { pickText(null, 0) })
        return TrackMenu(audio, text, anyText)
    }

    /** Cancel the warm session if the viewer seeks back out of the final minute. */
    fun warmNext(player: Player, pos: Long, dur: Long) {
        if (dur <= 0) return
        val left = dur - pos
        warmedNext?.let {
            if (left > NEXT_WARM_MS + 30_000L) { CorePrewarm.cancel(it); warmedNext = null }
            return
        }
        if (left > NEXT_WARM_MS || !player.hasNextMediaItem()) return
        // the very item the player will open next, so it finds this session by its address
        val media = player.getMediaItemAt(player.nextMediaItemIndex)
        val uri = media.localConfiguration?.uri ?: return
        if (uri.scheme == "file" || !CorePlayer.canOpen(uri)) return // a downloaded copy needs no warming
        warmedNext = uri.toString()
        // the next episode opens with these same choices (CorePlayer clears only the per-track overrides)
        CorePrewarm.warm(activity, uri.toString(), 0, { authHeaderLines(uri) }, CorePlayer.prefLines(player.trackSelectionParameters), CorePlayer.sidecarLines(media))
    }

    /** Lets the next episode's session go, unless [keep] is the address now playing (the player took it over). */
    fun dropWarmNext(keep: String? = null) {
        val address = warmedNext ?: return
        warmedNext = null
        if (address != keep) CorePrewarm.cancel(address)
    }

    companion object {
        private const val NEXT_WARM_MS = 60_000L

        private fun itemFor(j: JSONObject, local: java.io.File?): MediaItem {
            val id = j.optString("id")
            val subs = j.optJSONArray("subs").objects().mapIndexed { n, s ->
                val subUri = if (local != null) Offline.localSub(id, n)?.let { Uri.fromFile(it) } else null
                MediaItem.SubtitleConfiguration.Builder(subUri ?: Uri.parse(Api.sub(id, n)))
                    .setMimeType(PlayerHelpers.subMimeType(s.optString("mime")))
                    .setLanguage(s.optString("lang").ifEmpty { null })
                    .setLabel(s.optString("label"))
                    .setSelectionFlags(if (s.optBoolean("forced")) C.SELECTION_FLAG_FORCED else 0)
                    .build()
            }
            val (title, sub) = itemTitles(j)
            val uri = local?.let { Uri.fromFile(it) } ?: Uri.parse(Api.playbackUrl(id))
            return PlayerHelpers.mediaItem(id, uri, title, sub, subs)
        }

        /**
         * Instant start: makes [item] ready to play from where Play would start it, in the background, so pressing
         * Play brings the picture up at once (the player takes this session over). Returns the address warmed, for
         * [CorePrewarm.cancel] when the page closes without Play; null when there's nothing to warm (a downloaded copy).
         */
        suspend fun prewarm(ctx: Context, item: Item, fromStart: Boolean = false): String? {
            if (Api.base.isEmpty()) return null
            val downloaded = withContext(Dispatchers.IO) { Offline.localVideo(item.id) != null }
            if (downloaded) return null
            val media = itemFor(item.raw, null)
            val uri = media.localConfiguration?.uri ?: return null
            if (!CorePlayer.canOpen(uri)) return null
            val params = PlayerHelpers.languageParams(ctx, langKey(item.raw), TrackSelectionParameters.getDefaults(ctx))
            CorePrewarm.warm(ctx, uri.toString(), startPosMs(item, fromStart), { authHeaderLines(uri) }, CorePlayer.prefLines(params), CorePlayer.sidecarLines(media))
            return uri.toString()
        }

        suspend fun launch(ctx: Context, intent: Intent, queue: List<Item>, index: Int, fromStart: Boolean): Boolean {
            val start = queue.getOrNull(index) ?: return false
            val viewer = Api.viewer()
            intent.putExtra("serverScope", viewer.server)
                .putExtra("viewer", viewer.profile)
                .putExtra("index", index)
                .putExtra("pos", startPosMs(start, fromStart))
            return PlaybackQueue.launch(ctx, intent, queue)
        }
    }
}
