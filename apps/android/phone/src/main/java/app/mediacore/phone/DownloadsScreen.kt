package app.mediacore.phone

import app.mediacore.common.Lineup
import app.mediacore.common.gb
import kotlinx.coroutines.CoroutineScope
import android.widget.Toast
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import app.mediacore.common.Api
import app.mediacore.common.Item
import app.mediacore.common.Offline
import app.mediacore.common.hm
import app.mediacore.common.objects
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject

private val ShortArt = RoundedCornerShape(6.dp)

/** Downloads: what the server is fetching (admin), and what's saved on this phone. */
@Composable
fun DownloadsScreen(nav: Nav) {
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    val admin = nav.admin
    val tab = if (admin) nav.downloadsTab else 1

    // ---- the server's jobs, every 2.5 s while this is on screen ----
    var jobsError by remember { mutableStateOf<String?>(null) }
    var poke by remember { mutableIntStateOf(0) }
    LaunchedEffect(admin, tab, nav.visible, poke) {
        while (admin && tab == 0 && nav.visible) {
            try {
                nav.jobs = Api.get("/api/jobs").optJSONArray("jobs").objects()
                jobsError = null
            } catch (e: Exception) {
                jobsError = e.message ?: Api.unreachable
            }
            delay(2500)
        }
    }
    fun act(id: String, action: String) = scope.launch {
        try {
            Api.post("/api/jobs/$id/$action", JSONObject())
        } catch (e: Exception) {
            Toast.makeText(ctx, e.message ?: Api.unreachable, Toast.LENGTH_SHORT).show()
        }
        poke++
    }

    // ---- this phone's copies, watched every second while one is still coming down ----
    var local by remember { mutableStateOf<List<Pair<Item, Offline.State?>>?>(null) }
    var retrying by remember { mutableStateOf(emptySet<String>()) }
    var localBump by remember { mutableIntStateOf(0) }
    LaunchedEffect(tab, localBump, nav.visible) {
        if (tab != 1) return@LaunchedEffect
        while (true) {
            val got = withContext(Dispatchers.IO) { Offline.items().map { it to Offline.state(it.id) } }
            local = got
            if (!nav.visible || got.none { (_, s) -> s != null && !s.done }) break
            delay(1000)
        }
    }

    var cancelling by remember { mutableStateOf<JSONObject?>(null) }
    var removing by remember { mutableStateOf<Pair<Item, Offline.State?>?>(null) }
    val posters = remember(nav.home) {
        (nav.home?.movies.orEmpty() + nav.home?.shows.orEmpty()).associateBy({ it.displayTitle.lowercase() }, { it.poster })
    }

    val bar = rememberPhonePrefs().bottomNavigation
    PhonePage(nav, bar) {
        LazyColumn(Modifier.fillMaxSize(), state = nav.downloadsList, contentPadding = PaddingValues(bottom = 28.dp)) {
            item("title") {
                PhoneHeader("Downloads", if (bar) null else nav::back)
            }
            if (admin) item("seg") {
                Row(Modifier.padding(start = 20.dp, bottom = 16.dp)) {
                    TextTab("This phone", tab == 1) { nav.downloadsTab = 1 }
                    TextTab("Server", tab == 0) { nav.downloadsTab = 0 }
                }
            }
            if (tab == 0) {
                val jobs = nav.jobs
                when {
                    jobs == null && jobsError == null -> item("wait") { Box(Modifier.fillMaxWidth().padding(top = 48.dp), contentAlignment = Alignment.Center) { LoadingRing() } }
                    jobs == null -> item("err") { EmptyNote(Api.unreachable, jobsError) }
                    jobs.isNullOrEmpty() -> item("none") { EmptyNote("Nothing downloading", "Films being saved on ${Api.name} show up here.") }
                    else -> {
                        val sorted = jobs.orEmpty().sortedWith(compareBy<JSONObject> { if (jobActive(it)) 0 else 1 }.thenByDescending { it.optLong("created") })
                        item("jobs") {
                            Group(sorted, inset = 16.dp) { j ->
                                JobRow(j, posters[j.optString("title").lowercase()], onPause = { act(j.optString("id"), "pause") }, onResume = { act(j.optString("id"), "resume") }) { cancelling = j }
                            }
                        }
                        if (sorted.any { !jobActive(it) }) item("clear") {
                            Box(Modifier.fillMaxWidth().padding(top = 12.dp), contentAlignment = Alignment.Center) {
                                RowAction("Clear finished") {
                                    scope.launch {
                                        runCatching { Api.post("/api/clear", JSONObject()) }
                                        poke++
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                val l = local
                when {
                    l == null -> item("wait") { Box(Modifier.fillMaxWidth().padding(top = 48.dp), contentAlignment = Alignment.Center) { LoadingRing() } }
                    l.isNullOrEmpty() -> item("none") { EmptyNote("Nothing on this phone yet", "Download a film or an episode from its page to watch it without a connection.") }
                    else -> {
                        item("local") {
                            Group(l.orEmpty(), inset = 16.dp) { (item, s) ->
                                LocalRow(item, s, onPlay = { scope.launch { PlayerActivity.play(ctx, Lineup.only(item)) } },
                                    onRetry = {
                                        if (item.id !in retrying) scope.launch {
                                            retrying += item.id
                                            try {
                                                Offline.download(item)
                                            } catch (e: java.io.IOException) {
                                                Toast.makeText(ctx, "Couldn’t restart download.", Toast.LENGTH_SHORT).show()
                                            } finally {
                                                retrying -= item.id
                                                localBump++
                                            }
                                        }
                                    },
                                    onRemove = { removing = item to s },
                                )
                            }
                        }
                        val used = l.orEmpty().filter { it.second?.done == true }.sumOf { it.first.size }
                        if (used > 0) item("used") {
                            Text("${gb(used)} on this phone", style = Type.Sub.figures(), modifier = Modifier.fillMaxWidth().padding(start = 22.dp, top = 12.dp))
                        }
                    }
                }
            }
        }
    }

    cancelling?.let { j ->
        ConfirmSheet(
            "Cancel ${j.optString("title")}?", "The server stops downloading it and drops what it has so far.", "Cancel download",
            onConfirm = { act(j.optString("id"), "cancel") }, onDismiss = { cancelling = null },
        )
    }
    removing?.let { (it, s) -> DropCopySheet(it, s?.done == true, scope, onDropped = { localBump++ }) { removing = null } }
}

/** Asks before a copy on this phone goes, or its download stops. [scope] is the screen's: the sheet closes at once. */
@Composable
fun DropCopySheet(it: Item, done: Boolean, scope: CoroutineScope, onDropped: () -> Unit, onDismiss: () -> Unit) {
    ConfirmSheet(
        if (done) "Remove from this phone?" else "Stop this download?",
        if (done) "${it.showTitle} will stream from ${Api.name} again." else "What's downloaded so far is thrown away.",
        if (done) "Remove" else "Stop download",
        onConfirm = { scope.launch { withContext(Dispatchers.IO) { Offline.remove(it.id) }; onDropped() } },
        onDismiss = onDismiss,
    )
}

private fun jobActive(j: JSONObject) = j.optString("state") in setOf("queued", "downloading", "paused", "placing")

/** One server download: its art, its name, pause/resume and cancel, a white bar and a quiet line. */
@Composable
private fun JobRow(j: JSONObject, poster: String?, onPause: () -> Unit, onResume: () -> Unit, onCancel: () -> Unit) {
    val state = j.optString("state")
    val total = j.optLong("total_bytes")
    val done = j.optLong("done_bytes")
    val speed = j.optLong("speed_bps")
    val f = if (total > 0) done.toFloat() / total else 0f
    val active = jobActive(j)
    Column(Modifier.fillMaxWidth().padding(16.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(13.dp)) {
            Box(Modifier.width(36.dp).aspectRatio(2f / 3f).clip(ShortArt).background(Overlay), contentAlignment = Alignment.Center) {
                if (poster != null) Art(poster, "", Modifier.fillMaxSize(), ShortArt)
                else Icon(AppIcons.DownloadLine, null, tint = Faint, modifier = Modifier.size(16.dp))
            }
            val season = j.optInt("season").takeIf { it > 0 }?.let { " · Season $it" }.orEmpty()
            Text(j.optString("title") + season, style = Type.Card, maxLines = 2, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f))
            if (active) Row(Modifier.offset(x = 6.dp)) {
                if (state == "paused") IconTap(AppIcons.PlayFill, "Resume", tint = Ink, onClick = onResume)
                else if (state == "downloading" || state == "queued") IconTap(AppIcons.PauseLine, "Pause", onClick = onPause)
                IconTap(AppIcons.X, "Cancel", onClick = onCancel)
            }
        }
        if (active) ProgressBar(f, Modifier.padding(top = 14.dp), dim = state == "paused")
        val (line, color) = when (state) {
            "downloading" -> when {
                total <= 0 -> "Starting…" to Faint
                speed > 0 -> "${(f * 100).toInt()}% · ${eta((total - done) / speed)} left" to Faint
                else -> "${(f * 100).toInt()}%" to Faint
            }
            "queued" -> "Queued" to Faint
            "paused" -> "Paused" to Amber
            "placing" -> "Moving into the library…" to Faint
            "done" -> "In the library" to Muted
            "failed" -> ("Failed" + j.optString("error").takeIf { it.isNotEmpty() }?.let { " · $it" }.orEmpty()) to Red
            "cancelled" -> "Cancelled" to Faint
            else -> state to Faint
        }
        Text(line, style = Type.Sub.figures().copy(color = color, fontSize = Type.Meta.fontSize), maxLines = 2, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = if (active) 8.dp else 6.dp))
    }
}

/** One copy on this phone: tap to play once it's all here. */
@Composable
private fun LocalRow(it: Item, s: Offline.State?, onPlay: () -> Unit, onRetry: () -> Unit, onRemove: () -> Unit) {
    val done = s?.done == true
    Column(Modifier.fillMaxWidth().tap(enabled = done, onClick = onPlay).padding(16.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(13.dp)) {
            Art(it.poster ?: it.wide, it.showTitle, Modifier.width(36.dp).aspectRatio(2f / 3f), ShortArt)
            Column(Modifier.weight(1f)) {
                Text(it.showTitle, style = Type.Card, maxLines = 1, overflow = TextOverflow.Ellipsis)
                val line = when {
                    done -> listOfNotNull(if (it.isEpisode) it.code else null, it.size.takeIf { n -> n > 0 }?.let(::gb)).joinToString(" · ")
                    s != null -> "${(s.progress * 100).toInt()}%"
                    else -> "Offline copy unavailable"
                }
                if (line.isNotEmpty()) Text(line, style = Type.Sub.figures().copy(color = if (s == null) Red else Faint), modifier = Modifier.padding(top = 3.dp))
            }
            Box(Modifier.offset(x = 6.dp)) { IconTap(AppIcons.X, if (done) "Remove" else "Stop", onClick = onRemove) }
        }
        if (s == null) RowAction("Download again", onClick = onRetry)
        if (s != null && !done) ProgressBar(s.progress, Modifier.padding(top = 14.dp))
    }
}

/** Seconds to go, as a person says it. */
private fun eta(sec: Long): String = if (sec < 60) "under a minute" else hm(sec * 1000)
