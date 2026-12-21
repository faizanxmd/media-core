package app.mediacore.player

import android.content.Context
import android.content.SharedPreferences
import android.net.Uri
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.MimeTypes
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.TrackSelectionParameters
import androidx.media3.common.Tracks
import androidx.media3.common.util.UnstableApi

/** Shared Media3 track-selection, metadata, and error classification helpers for TV and Phone. */
@UnstableApi
object PlayerHelpers {

    /** "Dolby Digital+ 5.1": what it is, never a file's raw track title. */
    fun audioDetail(f: Format): String {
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
        val ch = when (f.channelCount) {
            Format.NO_VALUE -> ""
            1 -> "Mono"
            2 -> "Stereo"
            6 -> "5.1"
            8 -> "7.1"
            else -> "${f.channelCount} ch"
        }
        val commentary = "Commentary".takeIf { f.label?.contains("commentary", ignoreCase = true) == true }
        return listOfNotNull(
            commentary,
            listOf(codec, ch).filter { it.isNotEmpty() }.joinToString(" ").ifEmpty { null },
        ).joinToString(" · ")
    }

    /** [base] with the audio and subtitle languages kept for [key]. */
    fun languageParams(ctx: Context, key: String, base: TrackSelectionParameters): TrackSelectionParameters {
        val langPrefs = ctx.getSharedPreferences("languages", Context.MODE_PRIVATE)
        val audio = langPrefs.getString("a:$key", null)
        val text = langPrefs.getString("t:$key", null)
        return base.buildUpon().apply {
            setPreferredAudioLanguage(audio ?: "en")
            when (text) {
                null -> {}
                "off" -> setIgnoredTextSelectionFlags(C.SELECTION_FLAG_DEFAULT)
                    .setPreferredTextLanguage(null)
                    .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
                else -> setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false).setPreferredTextLanguage(text)
            }
        }.build()
    }

    fun pickAudio(player: Player, langPrefs: SharedPreferences, key: String?, g: Tracks.Group, i: Int) {
        val lang = g.getTrackFormat(i).language
        player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
            .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, i))
            .apply { if (lang != null) setPreferredAudioLanguage(lang) }
            .build()
        if (key != null && lang != null) langPrefs.edit().putString("a:$key", lang).apply()
    }

    fun pickText(player: Player, langPrefs: SharedPreferences, key: String?, g: Tracks.Group?, i: Int) {
        val b = player.trackSelectionParameters.buildUpon()
        if (g == null) {
            b.clearOverridesOfType(C.TRACK_TYPE_TEXT).setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
            key?.let { langPrefs.edit().putString("t:$it", "off").apply() }
        } else {
            val lang = g.getTrackFormat(i).language
            b.setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false)
                .setIgnoredTextSelectionFlags(0)
                .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, i))
                .setPreferredTextLanguage(lang)
            if (key != null && lang != null) langPrefs.edit().putString("t:$key", lang).apply()
        }
        player.trackSelectionParameters = b.build()
    }

    fun subMimeType(mime: String): String = when (mime) {
        "text/x-ssa" -> MimeTypes.TEXT_SSA
        "text/vtt" -> MimeTypes.TEXT_VTT
        else -> MimeTypes.APPLICATION_SUBRIP
    }

    fun mediaItem(
        id: String,
        uri: Uri,
        title: String,
        subtitle: String,
        subs: List<MediaItem.SubtitleConfiguration>,
    ): MediaItem = MediaItem.Builder()
        .setUri(uri)
        .setMediaId(id)
        .setSubtitleConfigurations(subs)
        .setMediaMetadata(MediaMetadata.Builder().setTitle(title).setSubtitle(subtitle).build())
        .build()

    fun isDecoderError(errorCode: Int): Boolean = errorCode in listOf(
        PlaybackException.ERROR_CODE_DECODING_FAILED,
        PlaybackException.ERROR_CODE_DECODER_INIT_FAILED,
        PlaybackException.ERROR_CODE_DECODER_QUERY_FAILED,
        PlaybackException.ERROR_CODE_DECODING_FORMAT_UNSUPPORTED,
        PlaybackException.ERROR_CODE_DECODING_FORMAT_EXCEEDS_CAPABILITIES,
    )

    fun isNetworkError(errorCode: Int): Boolean =
        errorCode in PlaybackException.ERROR_CODE_IO_UNSPECIFIED..PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE
}
