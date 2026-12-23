package app.mediacore.common

import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.annotation.OptIn
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.MimeTypes
import androidx.media3.common.TrackSelectionParameters
import androidx.media3.common.util.UnstableApi
import app.mediacore.player.CorePlayer
import app.mediacore.player.HeadStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.io.File

/** Opening a film: what the player is given, where it starts, and making it ready before Play is pressed. */
@OptIn(UnstableApi::class)
object Opening {
    /** Starts [player] (the app's own [WatchActivity]) on [lineup]; false when it couldn't. */
    suspend fun play(
        ctx: Context, player: Class<out WatchActivity<*>>, lineup: Lineup,
        fromStart: Boolean = false,
    ): Boolean {
        val viewer = Api.viewer()
        return PlaybackQueue.launch(
            ctx,
            Intent(ctx, player)
                .putExtra("serverScope", viewer.server)
                .putExtra("viewer", viewer.profile)
                .putExtra("index", lineup.index)
                .putExtra("pos", startPos(lineup.items[lineup.index], fromStart))
                .putExtra("logo", lineup.logo),
            lineup.items,
        )
    }

    /**
     * Instant start: makes [item] ready to play from where Play would start it, in the background, so pressing
     * Play brings the picture up at once (the player takes this session over). Returns the address warmed, for
     * [HeadStart.cancel] when the page closes without Play; null when there's nothing to warm (a downloaded copy).
     */
    suspend fun giveHeadStart(ctx: Context, item: Item): String? {
        if (Api.base.isEmpty() || withContext(Dispatchers.IO) { Offline.localVideo(item.id) != null }) return null
        val params = Languages.apply(ctx, item.raw, TrackSelectionParameters.getDefaults(ctx))
        return warm(ctx, itemFor(item.raw, null), startPos(item, fromStart = false), params)
    }

    /** Makes [media] ready to play from [startMs]. Returns its address, or null when it needs no warming. */
    fun warm(ctx: Context, media: MediaItem, startMs: Long, params: TrackSelectionParameters): String? {
        val uri = media.localConfiguration?.uri ?: return null
        // No port yet: nothing to connect to, and nobody is waiting. Play asks the server for it.
        if (uri.scheme == "file" || lacksPort(media)) return null
        HeadStart.warm(ctx, uri.toString(), startMs, { authLines(uri) }, CorePlayer.prefLines(params), CorePlayer.sidecarLines(media))
        return uri.toString()
    }

    /** A stream address made before the server had said which port it sends films on. */
    fun lacksPort(media: MediaItem?): Boolean {
        val uri = media?.localConfiguration?.uri ?: return false
        return uri.scheme == "core" && uri.port == 0
    }

    /** [media] with its address made again, if it lacked the port and the server has said it since. */
    fun withPort(media: MediaItem): MediaItem =
        if (lacksPort(media)) media.buildUpon().setUri(Uri.parse(Api.playbackUrl(media.mediaId))).build() else media

    /** Resuming part-way backs up 2.5 s, so the scene or sentence picks up from its start. */
    private fun startPos(item: Item, fromStart: Boolean): Long = when {
        fromStart || item.watched -> 0L
        item.pos > 5_000L -> (item.pos - 2_500L).coerceAtLeast(0L)
        else -> item.pos
    }

    /** The device key for a stream from the server; nothing for a local file. Not on the main thread. */
    fun authLines(uri: Uri): List<String> =
        if (uri.scheme == "file") emptyList() else listOfNotNull(Api.authHeader()?.let { "Authorization: $it" })

    /** What the player opens for a title: a downloaded copy, else the server's stream. */
    fun itemFor(j: JSONObject, local: File?): MediaItem {
        val id = j.optString("id")
        val subs = j.optJSONArray("subs").objects().mapIndexed { n, s ->
            val subUri = if (local != null) Offline.localSub(id, n)?.let { Uri.fromFile(it) } else null
            MediaItem.SubtitleConfiguration.Builder(subUri ?: Uri.parse(Api.sub(id, n)))
                .setMimeType(
                    when (s.optString("mime")) {
                        "text/x-ssa" -> MimeTypes.TEXT_SSA
                        "text/vtt" -> MimeTypes.TEXT_VTT
                        else -> MimeTypes.APPLICATION_SUBRIP
                    },
                )
                .setLanguage(s.optString("lang").ifEmpty { null })
                .setLabel(s.optString("label"))
                .setSelectionFlags(if (s.optBoolean("forced")) C.SELECTION_FLAG_FORCED else 0)
                .build()
        }
        val (title, sub) = titles(j)
        return MediaItem.Builder()
            .setUri(local?.let { Uri.fromFile(it) } ?: Uri.parse(Api.playbackUrl(id)))
            .setMediaId(id)
            .setSubtitleConfigurations(subs)
            .setMediaMetadata(MediaMetadata.Builder().setTitle(title).setSubtitle(sub).build())
            .build()
    }

    /** A film's name and year, or a show's name and "S1, E2 · Its title". */
    fun titles(j: JSONObject): Pair<String, String> =
        if (j.optString("type") == "episode") {
            j.optString("show") to "S${j.optInt("season")}, E${j.optInt("episode")} · ${j.optString("title")}"
        } else {
            (j.optJSONObject("meta")?.optString("title")?.ifEmpty { null } ?: j.optString("title")) to
                (j.optInt("year").takeIf { it > 0 }?.toString() ?: "")
        }
}
