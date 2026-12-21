package app.mediacore.core

import android.content.Context
import android.net.Uri
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import java.io.File
import java.util.Locale
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import okhttp3.Request
import org.json.JSONObject

/** Pairing code and status note while waiting for an admin to approve this device. */
data class PairState(val code: Api.PairCode?, val note: String?)

/** Requests a pairing code for [kind] ("tv" or "phone"), polls until approved, and renews on expiry or denial. */
@Composable
fun rememberPairing(kind: String, onPaired: () -> Unit): PairState {
    val ctx = LocalContext.current
    var code by remember { mutableStateOf<Api.PairCode?>(null) }
    var note by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(Unit) {
        while (true) {
            val c = try {
                Api.pairStart(kind, Api.deviceName(ctx))
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                code = null
                note = e.message ?: Api.unreachable
                delay(5000)
                continue
            }
            code = c
            note = null
            val end = System.currentTimeMillis() + c.expiresIn * 1000L
            var state = "pending"
            while (state == "pending" && System.currentTimeMillis() < end) {
                delay(c.interval * 1000L)
                state = Api.pairPoll(c.poll)
            }
            if (state == "approved") {
                onPaired()
                return@LaunchedEffect
            }
            if (state == "denied") note = "That code was turned down. Here's a new one."
        }
    }
    return PairState(code, note)
}

/** Downloads an app update APK atomically into the cache folder; returns null on failure. */
suspend fun downloadServerApk(ctx: Context, endpointPath: String, fileName: String): File? =
    withContext(Dispatchers.IO) {
        val dir = File(ctx.cacheDir, "update").apply { mkdirs() }
        val out = File(dir, fileName)
        val part = File(dir, "$fileName.part")
        runCatching {
            Api.http.newCall(Request.Builder().url("${Api.base}$endpointPath").build()).execute().use { r ->
                if (!r.isSuccessful) error("HTTP ${r.code}")
                part.outputStream().use { r.body!!.byteStream().copyTo(it) }
            }
            if (!part.renameTo(out)) error("rename failed")
            out
        }.onFailure { part.delete() }.getOrNull()
    }

/** Where Play starts [item]: resuming part-way backs up 2.5 s so the scene or sentence picks up from its start. */
fun startPosMs(item: Item, fromStart: Boolean): Long = when {
    fromStart || item.watched -> 0L
    item.pos > 5_000L -> (item.pos - 2_500L).coerceAtLeast(0L)
    else -> item.pos
}

/** The device key header for a stream from the server (core:// or http://); nothing for a local file. */
fun authHeaderLines(uri: Uri): List<String> =
    if (uri.scheme == "http" || uri.scheme == "core") {
        listOfNotNull(Api.authHeader()?.let { "Authorization: $it" })
    } else {
        emptyList()
    }

/** Movies remember per film, episodes per show. */
fun langKey(j: JSONObject): String = j.optString("show_id").ifEmpty { j.optString("id") }

/** Display title and subtitle for a movie or episode JSON item. */
fun itemTitles(j: JSONObject): Pair<String, String> {
    val meta = j.optJSONObject("meta")
    return if (j.optString("type") == "episode") {
        j.optString("show") to "S${j.optInt("season")}, E${j.optInt("episode")} · ${j.optString("title")}"
    } else {
        (meta?.optString("title")?.ifEmpty { null } ?: j.optString("title")) to
            (j.optInt("year").takeIf { it > 0 }?.toString() ?: "")
    }
}

/** "English": the language in the device's own words. A file's raw track title is only the last resort. */
fun langName(code: String?, label: String?): String {
    val name = code?.takeIf { it.isNotEmpty() && it != "und" }
        ?.let { Locale.forLanguageTag(it).getDisplayLanguage(Locale.getDefault()) }
        ?.takeIf { it.isNotEmpty() && it != code }
    val clean = Api.cleanTrackLabel(label?.substringBefore('|'))
    return name ?: clean.takeIf { it.isNotEmpty() } ?: "Unknown"
}
