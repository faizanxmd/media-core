package app.mediacore.common

import androidx.annotation.OptIn
import androidx.media3.common.PlaybackException
import androidx.media3.common.util.UnstableApi
import app.mediacore.player.CorePlayer

/** Why a film stopped, in words. [network]: the line dropped, so trying again may well work. */
internal class Trouble(val says: String, val network: Boolean)

/** [device]: "TV" or "phone". */
@OptIn(UnstableApi::class)
internal fun troubleOf(error: PlaybackException, device: String): Trouble {
    // The server answered, just not with the film: trying again can't help. Core Player reports that as a
    // connection error; its message says which ("server: not allowed", "server: no such file", "server: 404: …").
    val said = error.message.orEmpty()
    val status = Regex("server: (\\d{3})\\b").find(said)?.groupValues?.get(1)?.toIntOrNull()
    return when {
        said.contains(CorePlayer.NO_PLAY_PORT) -> Trouble("The server didn't say where to play from. Try again.", network = false)
        status == 401 || status == 403 || said.contains("server: not allowed", ignoreCase = true) ->
            Trouble("${Api.name} refused this video. Try signing in again.", network = false)
        status == 404 || status == 410 || said.contains("server: no such file", ignoreCase = true) ->
            Trouble("${Api.name} couldn't find this video. It may have been moved or removed.", network = false)
        else -> when (error.errorCode) {
            PlaybackException.ERROR_CODE_DECODER_INIT_FAILED, PlaybackException.ERROR_CODE_DECODING_FORMAT_UNSUPPORTED ->
                Trouble("This $device can't decode this video.", network = false)
            PlaybackException.ERROR_CODE_PARSING_CONTAINER_MALFORMED ->
                Trouble("This file looks damaged or isn't in a format the player reads.", network = false)
            PlaybackException.ERROR_CODE_IO_NETWORK_CONNECTION_FAILED ->
                Trouble("Lost the connection to ${Api.name}. Check that you're on the home Wi-Fi.", network = true)
            else -> Trouble("Something went wrong while playing.", network = false)
        }
    }
}
