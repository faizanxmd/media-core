package app.mediacore.common

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay

/** This device asking to join the server: the code to show, and a [note] when something went wrong. */
class Pairing internal constructor() {
    var code by mutableStateOf<Api.PairCode?>(null)
        internal set
    var note by mutableStateOf<String?>(null)
        internal set

    /** The code for screen readers: one character at a time, not as a word. */
    val spoken: String get() = "Code: " + code?.code.orEmpty().filter { it != '-' }.toList().joinToString(" ")

    /** Shows one code after another until someone approves one. [kind] is "tv" or "phone". */
    internal suspend fun untilApproved(kind: String, device: String) {
        var turnedDown = false
        while (true) {
            val c = try {
                Api.pairStart(kind, device)
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                code = null
                note = e.message ?: Api.unreachable
                delay(5000)
                continue
            }
            code = c
            note = if (turnedDown) "That code was turned down. Here's a new one." else null
            val end = System.currentTimeMillis() + c.expiresIn * 1000L
            var answer = "pending"
            while (answer == "pending" && System.currentTimeMillis() < end) {
                delay(c.interval * 1000L)
                answer = Api.pairPoll(c.poll)
            }
            if (answer == "approved") return
            turnedDown = answer == "denied"
        }
    }
}

/** Pairs this device while the calling screen shows, then calls [onPaired]. */
@Composable
fun rememberPairing(kind: String, onPaired: () -> Unit): Pairing {
    val ctx = LocalContext.current
    val pairing = remember { Pairing() }
    LaunchedEffect(Unit) {
        pairing.untilApproved(kind, Api.deviceName(ctx))
        onPaired()
    }
    return pairing
}
