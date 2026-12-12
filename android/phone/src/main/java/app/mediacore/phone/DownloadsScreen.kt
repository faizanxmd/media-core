package app.mediacore.phone

import android.widget.Toast
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.shape.CircleShape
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
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import app.mediacore.core.Api
import app.mediacore.core.Item
import app.mediacore.core.Offline
import app.mediacore.core.hm
import app.mediacore.core.objects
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

    LazyColumn(Modifier.fillMaxSize(), state = nav.downloadsList, contentPadding = PaddingValues(bottom = 140.dp)) {
        item("title") {
            Row(
                Modifier.fillMaxWidth().padding(end = 20.dp),
                verticalAlignment = Alignment.Bottom,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                PageTitle("Downloads")
                if (admin) {
                    Box(
                        Modifier.size(38.dp).clip(CircleShape).background(Ink)
                            .tap { nav.downloadsTab = 0; nav.adding = "" }
                            .semantics { contentDescription = "Add a download" },
                        contentAlignment = Alignment.Center,
                    ) { Icon(AppIcons.Plus, null, tint = Base, modifier = Modifier.size(20.dp)) }
                }
            }
        }
        item("seg") {
            if (admin) Segmented(listOf("Server", "On Phone"), nav.downloadsTab, Modifier.padding(start = 16.dp, end = 16.dp, top = 22.dp, bottom = 20.dp)) { nav.downloadsTab = it }
            else Spacer(Modifier.height(22.dp))
        }
        if (tab == 0) {
            val jobs = nav.jobs
            when {
                jobs == null && jobsError == null -> item("wait") { Box(Modifier.fillMaxWidth().padding(top = 48.dp), contentAlignment = Alignment.Center) { LoadingRing() } }
                jobs == null -> item("err") { EmptyNote(Api.unreachable, jobsError) }
                jobs.isNullOrEmpty() -> item("none") { EmptyNote("Nothing downloading", "Tap + to add a link or a magnet") }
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
                            LocalRow(item, s, onPlay = { scope.launch { PlayerActivity.play(ctx, listOf(item), 0) } },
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
                        Text("${bytesText(used)} on this phone", style = Type.Sub.figures(), modifier = Modifier.fillMaxWidth().padding(start = 22.dp, top = 12.dp))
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
    removing?.let { (it, s) ->
        val done = s?.done == true
        ConfirmSheet(
            if (done) "Remove from this phone?" else "Stop this download?",
            if (done) "${it.showTitle} will stream from ${Api.name} again." else "What's downloaded so far is thrown away.",
            if (done) "Remove" else "Stop download",
            onConfirm = { Offline.remove(it.id); localBump++ }, onDismiss = { removing = null },
        )
    }
    if (admin && nav.adding != null) androidx.compose.runtime.key(nav.adding) { AddSheet(nav) { nav.downloadsTab = 0; poke++ } }
}

private fun jobActive(j: JSONObject) = j.optString("state") in setOf("queued", "downloading", "paused", "unpacking", "placing")

/** One server download: its art, its name, pause/resume and cancel, a white bar and a quiet line. */
@Composable
private fun JobRow(j: JSONObject, poster: String?, onPause: () -> Unit, onResume: () -> Unit, onCancel: () -> Unit) {
    val state = j.optString("state")
    val total = j.optLong("total_bytes")
    val done = j.optLong("done_bytes")
    val speed = j.optLong("speed_bps")
    val f = if (total > 0) done.toFloat() / total else 0f
    val active = jobActive(j)
    val url = j.optString("url")
    Column(Modifier.fillMaxWidth().padding(16.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(13.dp)) {
            Box(Modifier.width(36.dp).aspectRatio(2f / 3f).clip(ShortArt).background(Overlay), contentAlignment = Alignment.Center) {
                if (poster != null) Art(poster, "", Modifier.fillMaxSize(), ShortArt)
                else Icon(if (url.startsWith("magnet:")) AppIcons.Magnet else AppIcons.Link, null, tint = Faint, modifier = Modifier.size(16.dp))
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
            "unpacking" -> "Unpacking…" to Faint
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
                    done -> listOfNotNull(if (it.isEpisode) it.code else null, it.size.takeIf { n -> n > 0 }?.let(::bytesText)).joinToString(" · ")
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

/** Paste or share a link or a magnet; the server works out what it is unless told. */
@Composable
private fun AddSheet(nav: Nav, onAdded: () -> Unit) {
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    val clipboard = LocalClipboardManager.current
    var url by remember { mutableStateOf(nav.adding.orEmpty()) }
    var kind by remember { mutableIntStateOf(guessKind(url)) }
    var title by remember { mutableStateOf("") }
    var busy by remember { mutableStateOf(false) }
    var err by remember { mutableStateOf<String?>(null) }
    val ok = url.trim().let { it.startsWith("magnet:?", true) || it.startsWith("http://", true) || it.startsWith("https://", true) }
    fun add() {
        if (!ok || busy) return
        busy = true
        err = null
        scope.launch {
            try {
                Api.post(
                    "/api/jobs",
                    JSONObject().put("url", url.trim()).put("kind", listOf("auto", "movie", "show")[kind]).put("title", title.trim()),
                )
                Toast.makeText(ctx, "Added to ${Api.name}", Toast.LENGTH_SHORT).show()
                onAdded()
                nav.adding = null
            } catch (e: Exception) {
                err = e.message ?: Api.unreachable
                busy = false
            }
        }
    }
    Sheet({ nav.adding = null }, "Add download") {
        Field(
            url, { url = it; if (title.isEmpty()) kind = guessKind(it) }, "Paste a link or a magnet",
            singleLine = false, keyboard = KeyboardType.Uri, ime = ImeAction.Done,
            leading = if (url.startsWith("magnet:", true)) AppIcons.Magnet else AppIcons.Link,
            trailing = {
                if (url.isEmpty()) RowAction("Paste") { clipboard.getText()?.text?.let { t -> url = sharedLink(t) ?: t.trim(); kind = guessKind(url) } }
                else IconTap(AppIcons.X, "Clear", iconSize = 17.dp) { url = "" }
            },
        )
        Segmented(listOf("Auto", "Film", "Show"), kind, Modifier.padding(top = 12.dp)) { kind = it }
        Field(
            title, { title = it }, guessTitle(url).ifEmpty { "Title (read from the files)" },
            modifier = Modifier.padding(top = 12.dp), ime = ImeAction.Go, onIme = { add() },
        )
        err?.let { Text(it, style = Type.Sub.copy(color = Red), modifier = Modifier.padding(top = 12.dp)) }
        WhitePill(if (busy) "Adding…" else "Add", Modifier.fillMaxWidth().padding(top = 20.dp), enabled = ok && !busy) { add() }
    }
}

/** A show if the name says so (S01E02, Season, Complete); otherwise let the server decide. */
private fun guessKind(url: String): Int {
    val n = linkName(url)
    return if (Regex("""\bS\d{1,2}(E\d{1,3})?\b|\bseason\b|\bcomplete\b""", RegexOption.IGNORE_CASE).containsMatchIn(n)) 2 else 0
}

/** "Dune Part Two (2024)" from "Dune.Part.Two.2024.2160p.WEB-DL.mkv": what the server will most likely call it. */
private fun guessTitle(url: String): String {
    val n = linkName(url).substringBeforeLast('.', linkName(url)).replace(Regex("[._]+"), " ").trim()
    if (n.isEmpty()) return ""
    val year = Regex("""\b(19|20)\d{2}\b""").find(n)
    val cut = Regex("""\b(S\d{1,2}(E\d{1,3})?|(19|20)\d{2}|2160p|1080p|720p|480p|WEB|WEB-DL|BluRay|REMUX|HDR|x264|x265|HEVC)\b""", RegexOption.IGNORE_CASE).find(n)
    val name = (if (cut != null) n.substring(0, cut.range.first) else n).trim(' ', '-', '[', '(')
    if (name.isEmpty()) return ""
    return if (year != null && (cut == null || year.range.first <= cut.range.first)) "$name (${year.value})" else name
}

/** The name a link carries: a magnet's dn, or the last part of a web address. */
private fun linkName(url: String): String {
    val u = url.trim()
    val raw = if (u.startsWith("magnet:", true)) {
        u.substringAfter("?").split('&').firstOrNull { it.startsWith("dn=") }?.substringAfter("dn=").orEmpty()
    } else {
        u.substringBefore('?').substringBefore('#').trimEnd('/').substringAfterLast('/')
    }
    return runCatching { java.net.URLDecoder.decode(raw, "UTF-8") }.getOrDefault(raw)
}

/** "2.1 GB", "640 MB". */
fun bytesText(bytes: Long): String = if (bytes >= 1e9) "%.1f GB".format(bytes / 1e9) else "%d MB".format((bytes / 1e6).toInt())

/** Seconds to go, as a person says it. */
private fun eta(sec: Long): String = if (sec < 60) "under a minute" else hm(sec * 1000)
