package app.mediacore.player

import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MimeTypes
import androidx.media3.common.TrackGroup
import androidx.media3.common.Tracks
import androidx.media3.common.util.UnstableApi
import org.json.JSONObject

/**
 * The Rust player's track list as Media3 [Tracks], so the app's audio and subtitle menus work the
 * same with either player. Each track is its own group with id "t:<Rust player id>"; the groups are
 * built once per file, so overrides that point at them stay valid.
 */
@UnstableApi
internal class CoreTracks(opened: JSONObject) {
    class Entry(val id: Int, val type: Int, val group: TrackGroup, val playable: Boolean, val forced: Boolean, val language: String?)

    val entries: List<Entry>

    init {
        val arr = opened.optJSONArray("tracks")
        val out = ArrayList<Entry>()
        for (i in 0 until (arr?.length() ?: 0)) {
            val t = arr!!.getJSONObject(i)
            val type = when (t.optString("kind")) {
                "video" -> C.TRACK_TYPE_VIDEO
                "audio" -> C.TRACK_TYPE_AUDIO
                "text" -> C.TRACK_TYPE_TEXT
                else -> continue
            }
            val id = t.getInt("id")
            val codec = t.optString("codec")
            val lang = t.optString("lang").ifEmpty { null }
            val forced = t.optBoolean("forced")
            val f = Format.Builder()
                .setId("t:$id")
                .setSampleMimeType(mime(t.optString("mime"), codec))
                .setLanguage(lang)
                .setLabel(t.optString("name").ifEmpty { null })
                .setSelectionFlags(
                    (if (t.optBoolean("default")) C.SELECTION_FLAG_DEFAULT else 0) or
                        (if (forced) C.SELECTION_FLAG_FORCED else 0),
                )
                .setRoleFlags(
                    (if (t.optBoolean("sdh")) C.ROLE_FLAG_DESCRIBES_MUSIC_AND_SOUND else 0) or
                        (if (t.optBoolean("commentary")) C.ROLE_FLAG_COMMENTARY else 0),
                )
                .apply {
                    t.optInt("channels").takeIf { it > 0 }?.let { setChannelCount(it) }
                    t.optInt("width").takeIf { it > 0 }?.let { setWidth(it) }
                    t.optInt("height").takeIf { it > 0 }?.let { setHeight(it) }
                }
                .build()
            out += Entry(id, type, TrackGroup("t:$id", f), t.optBoolean("playable", true), forced, lang)
        }
        entries = out
    }

    private var cached: Tracks? = null
    private var cachedFor = Triple(-2, -2, -2)

    /** The list with the playing video, audio and subtitle marked (-1: none). */
    fun tracks(video: Int, audio: Int, text: Int): Tracks {
        val key = Triple(video, audio, text)
        cached?.takeIf { cachedFor == key }?.let { return it }
        val t = Tracks(
            entries.map { e ->
                val selected = when (e.type) {
                    C.TRACK_TYPE_VIDEO -> e.id == video
                    C.TRACK_TYPE_AUDIO -> e.id == audio
                    else -> e.id == text
                }
                val support = if (e.playable) C.FORMAT_HANDLED else C.FORMAT_UNSUPPORTED_SUBTYPE
                Tracks.Group(e.group, false, intArrayOf(support), booleanArrayOf(selected))
            },
        )
        cached = t
        cachedFor = key
        return t
    }

    /** The Rust player id behind a group the app picked from [tracks]. */
    fun idOf(group: TrackGroup): Int? = entries.firstOrNull { it.group == group }?.id

    fun byLanguage(type: Int, language: String): Entry? = entries.firstOrNull {
        it.type == type && it.playable && !it.forced && it.language.equals(language, ignoreCase = true)
    }

    private fun mime(engine: String, codec: String): String = when {
        // The Rust player names DTS once; the label tells the HD kinds apart, as the app's menu does.
        engine == MimeTypes.AUDIO_DTS && codec.startsWith("DTS-HD") -> MimeTypes.AUDIO_DTS_HD
        engine == MimeTypes.AUDIO_DTS && codec.startsWith("DTS:X") -> MimeTypes.AUDIO_DTS_X
        else -> engine
    }
}
