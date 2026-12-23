package app.mediacore.common

import android.content.Context
import androidx.annotation.OptIn
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MimeTypes
import androidx.media3.common.Player
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.TrackSelectionParameters
import androidx.media3.common.Tracks
import androidx.media3.common.util.UnstableApi
import org.json.JSONObject
import java.util.Locale

/** The audio and subtitle menu, and the languages remembered on this device: per film, or per show for episodes. */
@OptIn(UnstableApi::class)
object Languages {
    private fun kept(ctx: Context) = ctx.getSharedPreferences("languages", Context.MODE_PRIVATE)
    private fun key(j: JSONObject) = j.optString("show_id").ifEmpty { j.optString("id") }

    /** The audio language kept for this film or show, otherwise English (the file's default if it has none). */
    fun audioFor(ctx: Context, j: JSONObject): String = kept(ctx).getString("a:${key(j)}", null) ?: "en"

    /** [base] with the audio and subtitle languages kept for this film or show. */
    fun apply(ctx: Context, j: JSONObject, base: TrackSelectionParameters): TrackSelectionParameters {
        val text = kept(ctx).getString("t:${key(j)}", null)
        return base.buildUpon().apply {
            setPreferredAudioLanguage(audioFor(ctx, j))
            when (text) {
                null -> {}
                // off stays off, as when it was picked: forced or default tracks don't switch it back on
                "off" -> setIgnoredTextSelectionFlags(C.SELECTION_FLAG_DEFAULT).setPreferredTextLanguage(null).setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
                else -> setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false).setPreferredTextLanguage(text)
            }
        }.build()
    }

    /** The audio tracks to pick from. A pick plays at once and is kept for [title]. */
    fun audio(ctx: Context, player: Player, title: () -> JSONObject?): List<TrackOption> =
        tracks(player.currentTracks, C.TRACK_TYPE_AUDIO).map { (g, i) ->
            val f = g.getTrackFormat(i)
            TrackOption(name(f.language, f.label), audioDetail(f), g.isTrackSelected(i)) {
                player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
                    .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, i))
                    .apply { f.language?.let { setPreferredAudioLanguage(it) } }
                    .build()
                keep(ctx, "a", title(), f.language)
            }
        }

    /** The subtitle tracks to pick from, "Off" first; empty when the film has none. */
    fun subtitles(ctx: Context, player: Player, title: () -> JSONObject?): List<TrackOption> {
        val options = tracks(player.currentTracks, C.TRACK_TYPE_TEXT).map { (g, i) ->
            val f = g.getTrackFormat(i)
            TrackOption(name(f.language, f.label), textDetail(f), g.isTrackSelected(i)) {
                player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
                    .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false).setIgnoredTextSelectionFlags(0)
                    .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, i))
                    .setPreferredTextLanguage(f.language)
                    .build()
                keep(ctx, "t", title(), f.language)
            }
        }
        if (options.isEmpty()) return options
        val off = TrackOption("Off", "", options.none { it.selected }) {
            player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
                .clearOverridesOfType(C.TRACK_TYPE_TEXT).setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
                .build()
            keep(ctx, "t", title(), "off")
        }
        return listOf(off) + numbered(options)
    }

    private fun keep(ctx: Context, kind: String, title: JSONObject?, language: String?) {
        if (title != null && language != null) kept(ctx).edit().putString("$kind:${key(title)}", language).apply()
    }

    private fun tracks(all: Tracks, type: Int): List<Pair<Tracks.Group, Int>> =
        all.groups.filter { it.type == type }.flatMap { g -> (0 until g.length).filter(g::isTrackSupported).map { g to it } }

    /** Two rows still alike ("English", "English"): number them, so each one can be told apart and picked. */
    private fun numbered(options: List<TrackOption>): List<TrackOption> {
        val alike = options.groupBy { it.title to it.detail }
        return options.map { o ->
            val same = alike.getValue(o.title to o.detail)
            if (same.size < 2) return@map o
            val detail = listOf(o.detail, "Track ${same.indexOf(o) + 1}").filter { it.isNotEmpty() }.joinToString(" · ")
            TrackOption(o.title, detail, o.selected, o.image, o.pick)
        }
    }

    /** "English": the language, in the device's own words. A file's raw track title is only the last resort. */
    private fun name(code: String?, label: String?): String {
        val name = code?.takeIf { it.isNotEmpty() && it != "und" }
            ?.let { Locale.forLanguageTag(it).getDisplayLanguage(Locale.getDefault()) }
            ?.takeIf { it.isNotEmpty() && it != code }
        return name ?: cleanLabel(label).ifEmpty { "Unknown" }
    }

    /** "Dolby Digital+ 5.1": what it is, never a file's raw track title. */
    private fun audioDetail(f: Format): String {
        val codec = when (f.sampleMimeType) {
            MimeTypes.AUDIO_E_AC3_JOC -> "Dolby Atmos"
            MimeTypes.AUDIO_E_AC3 -> "Dolby Digital+"
            MimeTypes.AUDIO_AC3 -> "Dolby Digital"
            MimeTypes.AUDIO_TRUEHD -> "TrueHD"
            MimeTypes.AUDIO_DTS_X -> "DTS:X"
            MimeTypes.AUDIO_DTS_HD -> "DTS-HD"
            MimeTypes.AUDIO_DTS, MimeTypes.AUDIO_DTS_EXPRESS -> "DTS"
            MimeTypes.AUDIO_AAC -> "AAC"
            MimeTypes.AUDIO_OPUS -> "Opus"
            MimeTypes.AUDIO_FLAC -> "FLAC"
            MimeTypes.AUDIO_VORBIS -> "Vorbis"
            MimeTypes.AUDIO_MPEG -> "MP3"
            MimeTypes.AUDIO_RAW -> "PCM"
            else -> ""
        }
        val channels = when (f.channelCount) {
            Format.NO_VALUE -> ""
            1 -> "Mono"
            2 -> "Stereo"
            6 -> "5.1"
            8 -> "7.1"
            else -> "${f.channelCount} ch"
        }
        val commentary = if (f.label?.contains("commentary", ignoreCase = true) == true) "Commentary" else ""
        return listOf(commentary, "$codec $channels".trim()).filter { it.isNotEmpty() }.joinToString(" · ")
    }

    /**
     * "SDH", "Forced": what tells two subtitle tracks apart. A track title saying something else ("Signs & Songs",
     * "Latin American") is kept too, minus the language it repeats, so two English tracks never read the same.
     */
    private fun textDetail(f: Format): String {
        val label = cleanLabel(f.label)
        val tags = listOfNotNull(
            "Forced".takeIf { f.selectionFlags and C.SELECTION_FLAG_FORCED != 0 || label.contains("forced", ignoreCase = true) },
            "SDH".takeIf { f.roleFlags and C.ROLE_FLAG_DESCRIBES_MUSIC_AND_SOUND != 0 || Regex("""(?i)\b(sdh|cc|hi)\b""").containsMatchIn(label) },
            "Commentary".takeIf { label.contains("commentary", ignoreCase = true) },
        )
        if (tags.isNotEmpty()) return tags.joinToString(" · ")
        // no language: the row's name is already the title, repeating it says nothing
        if (f.language.isNullOrEmpty() || f.language == "und") return ""
        val lang = name(f.language, null)
        val rest = label.replace(Regex("(?i)^" + Regex.escape(lang) + """\b[\s\-–—:·(\[]*"""), "")
            .trim(' ', '(', ')', '[', ']', '-', '–', '—', ':', '·')
        return rest.takeIf { !it.equals(lang, true) && !it.equals(f.language, true) }.orEmpty()
    }

    /** A track's label without site and release junk ("- SomeSite.com", web addresses, trailing separators). */
    private fun cleanLabel(raw: String?): String =
        raw?.substringBefore('|').orEmpty()
            .replace(Regex("""(?i)https?://\S+"""), "")
            .replace(Regex("""(?i)\b(?:www\.)?[a-z0-9-]+\.(?:com|org|net|cc|to|in|tv|me|xyz|info|io|co|club|pro|site|online)\b"""), "")
            .replace(Regex("""(?i)\b(?:srt|ass|ssa|vtt|subrip|pgs|sub)\b"""), "")
            .replace(Regex("""\s*[-–—|·•]+\s*$"""), "")
            .replace(Regex("""^\s*[-–—|·•]+\s*"""), "")
            .replace(Regex("""\s*[-–—|·•]\s*[-–—|·•]+\s*"""), " · ")
            .replace(Regex("""\s{2,}"""), " ")
            .trim()
            .replace(Regex("""\(\s*\)|\[\s*]"""), "") // brackets a removed address left empty
            .trim(' ', '-', '–', '—', '|', '·', '•')
}
