package app.mediacore.phone

import android.widget.Toast
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import app.mediacore.core.Brand
import androidx.compose.ui.text.style.TextAlign
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.DropdownMenuItem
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
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import app.mediacore.core.Api
import app.mediacore.core.Item
import app.mediacore.core.Offline
import app.mediacore.core.Person
import app.mediacore.core.hm
import app.mediacore.core.objects
import app.mediacore.player.CorePrewarm
import coil3.compose.AsyncImage
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject

/** The title page's picture: clear at the top under the buttons, then down into the page. */
private val DetailMelt = Brush.verticalGradient(
    0f to Base.copy(alpha = 0.6f), 0.12f to Base.copy(alpha = 0.25f), 0.24f to Base.copy(alpha = 0f), 0.4f to Base.copy(alpha = 0f),
    0.58f to Base.copy(alpha = 0.35f), 0.76f to Base.copy(alpha = 0.78f), 0.91f to Base.copy(alpha = 0.96f), 1f to Base,
)

/** A film's or a show's page: the same block for both; films end with the cast, shows with episodes. */
@Composable
fun TitleScreen(nav: Nav, id: String) {
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    var data by remember(id) { mutableStateOf(nav.titles[id]) }
    var error by remember(id) { mutableStateOf<String?>(null) }
    suspend fun load() {
        try {
            Api.settled()
            val j = Api.get("/api/v1/item/$id")
            nav.titles[id] = j
            data = j
        } catch (e: Exception) {
            if (data == null) error = e.message
        }
    }
    LaunchedEffect(id, nav.refresh) { load() }
    val d = data
    if (d == null) {
        if (error != null) ErrorView(error!!, onRetry = { error = null; scope.launch { load() } }) else Loading()
        return
    }
    val main = remember(d) { Item.parse(d.getJSONObject("item")) }
    val upNext = remember(d) { d.optJSONObject("up_next")?.let(Item::parse) }
    val show = main.isShow
    val queue = remember(main) { episodeQueue(main) }
    val target = if (show || main.type == "season") upNext ?: queue.firstOrNull() else main
    LaunchedEffect(target?.id) {
        val warmed = target?.let { PlayerActivity.prewarm(ctx, it) }
        if (warmed != null) {
            try { kotlinx.coroutines.awaitCancellation() } finally { CorePrewarm.cancel(warmed) }
        }
    }
    val play = { fromStart: Boolean ->
        if (target != null) {
            if (target.isEpisode) scope.launch { playEpisode(ctx, target, fromStart) }
            else scope.launch { PlayerActivity.play(ctx, listOf(target), 0, fromStart) }
        }
        Unit
    }
    val allWatched = if (show) main.unseen == 0 else main.watched
    val setWatched = { w: Boolean ->
        scope.launch {
            runCatching { Api.post("/api/v1/watched", JSONObject().put("id", main.id).put("watched", w), Api.viewer()) }
            load()
        }
        Unit
    }
    var details by remember(id) { mutableStateOf(false) }
    var fixing by remember(id) { mutableStateOf(false) }
    var deleting by remember(id) { mutableStateOf(false) }
    var dropping by remember(id) { mutableStateOf<Pair<Item, Boolean>?>(null) } // an offline copy to take back, and whether it is complete
    var offlineBump by remember(id) { mutableIntStateOf(0) } // wakes the download watchers after a change
    var season by remember(main.id) {
        mutableIntStateOf(main.seasons.indexOfFirst { s -> upNext != null && s.episodes.any { it.id == upNext.id } }.coerceAtLeast(0))
    }
    val onOffline = { it: Item, s: Offline.State? ->
        if (s == null) scope.launch {
            try {
                Offline.download(it)
                offlineBump++
            } catch (e: java.io.IOException) {
                Toast.makeText(ctx, e.message ?: "Couldn’t download this title", Toast.LENGTH_LONG).show()
            }
        } else dropping = it to s.done
        Unit
    }
    val bottom = WindowInsets.navigationBars.asPaddingValues().calculateBottomPadding() + 40.dp

    LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(bottom = bottom)) {
        item("head") {
            Head(
                nav, main, target, show, allWatched, offlineBump,
                onPlay = play, onWatched = { setWatched(!allWatched) }, onDetails = { details = true },
                onOffline = onOffline, onFix = { fixing = true }, onDelete = { deleting = true },
            )
        }
        if (show && main.seasons.isNotEmpty()) {
            item("seasons") {
                Pills(
                    main.seasons.map { it.title }, season,
                    Modifier.horizontalScroll(rememberScrollState()).padding(start = 22.dp, end = 22.dp, top = 12.dp, bottom = 10.dp),
                ) { season = it }
            }
            items(main.seasons.getOrNull(season)?.episodes.orEmpty(), key = { it.id }) { ep ->
                EpisodeRow(ep, offlineBump, onOffline) {
                    scope.launch { PlayerActivity.play(ctx, queue, queue.indexOfFirst { it.id == ep.id }.coerceAtLeast(0)) }
                }
            }
        } else if (!show) {
            item("cast") { Cast(main.meta?.cast.orEmpty()) }
        }
    }

    if (details) DetailsPage(target ?: main) { details = false }
    if (fixing) FixMatchSheet(main, onDismiss = { fixing = false }) {
        fixing = false
        nav.refresh++
        scope.launch { load() }
    }
    if (deleting) ConfirmSheet(
        "Delete ${main.displayTitle}?",
        "This removes its files from ${Api.name}'s disk, for every device. It can't be undone.",
        "Delete from disk",
        onConfirm = {
            scope.launch {
                try {
                    Api.post("/api/library/delete", JSONObject().put("id", main.id))
                    nav.titles.remove(id)
                    nav.refresh++
                    Toast.makeText(ctx, "${main.displayTitle} deleted", Toast.LENGTH_SHORT).show()
                    nav.back()
                } catch (e: Exception) {
                    Toast.makeText(ctx, e.message ?: Api.unreachable, Toast.LENGTH_LONG).show()
                }
            }
        },
        onDismiss = { deleting = false },
    )
    dropping?.let { (it, done) ->
        ConfirmSheet(
            if (done) "Remove from this phone?" else "Stop this download?",
            if (done) "${it.showTitle} will stream from ${Api.name} again." else "What's downloaded so far is thrown away.",
            if (done) "Remove" else "Stop download",
            onConfirm = { Offline.remove(it.id); offlineBump++ },
            onDismiss = { dropping = null },
        )
    }
}

/** Keep the primary actions above the synopsis, even with long titles. */
@Composable
private fun Head(
    nav: Nav, main: Item, target: Item?, show: Boolean, allWatched: Boolean, bump: Int,
    onPlay: (Boolean) -> Unit, onWatched: () -> Unit, onDetails: () -> Unit,
    onOffline: (Item, Offline.State?) -> Unit, onFix: () -> Unit, onDelete: () -> Unit,
) {
    val ctx = LocalContext.current
    val config = LocalConfiguration.current
    val compact = config.screenWidthDp < 360 || config.fontScale > 1.15f
    val artHeight = minOf(config.screenWidthDp * .50f, config.screenHeightDp * if (compact) .18f else .25f).dp
    var menu by remember { mutableStateOf(false) }
    var favourite by remember(main.id, Api.viewer()) { mutableStateOf(main.id in favourites(ctx)) }
    Column(Modifier.fillMaxWidth().statusBarsPadding()) {
        PhoneHeader(if (show) "Series" else "Movie", nav::back) {
            IconTap(AppIcons.More, "More", Modifier.size(48.dp), Ink, 22.dp) { menu = true }
            PopupList(menu, { menu = false }) {
                if (target != null) MenuLine("Play from start", AppIcons.ReplayLine) { menu = false; onPlay(true) }
                MenuLine(if (allWatched) "Mark as unwatched" else "Mark as watched", AppIcons.Watched) { menu = false; onWatched() }
                MenuLine("Media information", AppIcons.InfoLine) { menu = false; onDetails() }
                if (nav.admin) {
                    DropdownMenuItem(text = { Text("Fix match", style = Type.Label) }, onClick = { menu = false; onFix() })
                    DropdownMenuItem(text = { Text("Delete from disk", style = Type.Label, color = Red) }, onClick = { menu = false; onDelete() })
                }
            }
        }
        Column(Modifier.padding(horizontal = Side)) {
            var expanded by remember(main.id) { mutableStateOf(false) }
            Text(main.displayTitle, style = if (compact) Type.CompactTitle else Type.FeaturedTitle,
                maxLines = if (expanded) Int.MAX_VALUE else 3, overflow = TextOverflow.Ellipsis, modifier = Modifier.tap { expanded = !expanded })
            val len = main.durMs.takeIf { it > 0 } ?: ((main.meta?.runtime ?: 0) * 60000L)
            val facts = listOfNotNull(main.displayYear.takeIf { it > 0 }?.toString(),
                if (show) "${main.seasons.size} seasons" else len.takeIf { it > 0 }?.let(::hm),
                main.meta?.genres?.firstOrNull())
            Row(Modifier.padding(top = 8.dp, bottom = 16.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(facts.joinToString(" · "), style = Type.Small.figures(), color = Muted,
                    maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f, fill = false))
                val source = target ?: main
                val info = source.raw.optJSONObject("info")
                QualityBadge(qualityClass(info?.optInt("w") ?: 0, info?.optInt("h") ?: 0) ?: source.info?.res)
            }
            if (!show && main.wide != null) Art(main.banner ?: main.wide, main.displayTitle,
                Modifier.fillMaxWidth().height(artHeight).tap(target != null) { onPlay(false) }) {
                CardProgress(main.progress)
            }
            Row(Modifier.fillMaxWidth().padding(top = if (show) 0.dp else 14.dp), verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(9.dp)) {
                val left = timeLeft(target)
                val label = if (left != null) "Resume" else "Play"
                val extra = if (target?.isEpisode == true) target.code else left
                WhitePill(if (extra != null && !compact) "$label · $extra" else label,
                    Modifier.weight(1f), icon = AppIcons.Play, height = 48.dp, enabled = target != null) { onPlay(false) }
                IconTap(if (favourite) AppIcons.HeartOn else AppIcons.Heart, if (favourite) "Remove from favourites" else "Add to favourites",
                    Modifier.size(48.dp).clip(CardShape).background(Lift), if (favourite) Brand.accent.ink else Ink, 21.dp) {
                    favourite = toggleFavourite(ctx, main.id)
                }
                if (target != null) {
                    val status = offlineState(target.id, bump)
                    Box(Modifier.size(48.dp).clip(CardShape).background(Lift).semantics {
                        contentDescription = when {
                            status == null -> "Download"
                            status.done -> "Remove download"
                            else -> "Stop download"
                        }
                    }.tap { onOffline(target, status) }, contentAlignment = Alignment.Center) {
                        OfflineGlyph(status, 48.dp)
                    }
                }
            }
            if (compact && target != null) {
                val context = listOfNotNull(target.code.takeIf { target.isEpisode }, timeLeft(target))
                if (context.isNotEmpty()) Text(context.joinToString(" · "), style = Type.Small, color = Muted, modifier = Modifier.padding(top = 6.dp))
            }
            if (!show) {
                val meta = main.meta
                if (!meta?.overview.isNullOrBlank()) {
                    Text("Synopsis", style = Type.Section, modifier = Modifier.padding(top = 22.dp, bottom = 8.dp))
                    Text(meta?.overview.orEmpty(), style = Type.Body.copy(fontSize = 16.sp, lineHeight = 24.sp), color = Ink.copy(alpha = .86f))
                }
                Text("Film details", style = Type.Section, modifier = Modifier.padding(top = 22.dp, bottom = 8.dp))
                listOf("Directed by" to meta?.director.orEmpty().joinToString(),
                    "Studio" to meta?.studio.orEmpty(), "Music" to meta?.music.orEmpty().joinToString(),
                    "Genres" to meta?.genres.orEmpty().joinToString()).forEach { (label, value) ->
                    if (value.isNotBlank()) Row(Modifier.fillMaxWidth().padding(vertical = 8.dp)) {
                        Text(label, style = Type.Body, color = Muted, modifier = Modifier.weight(.38f))
                        Text(value, style = Type.Row, modifier = Modifier.weight(.62f), textAlign = TextAlign.End)
                    }
                }
                Row(Modifier.fillMaxWidth().heightIn(min = 52.dp).tap(onClick = onDetails), verticalAlignment = Alignment.CenterVertically) {
                    Text("Picture, sound & subtitles", style = Type.Row, modifier = Modifier.weight(1f))
                    Icon(AppIcons.Chevron, null, tint = Muted, modifier = Modifier.size(18.dp))
                }
            }
        }
    }
}

/** Number and name, one quiet line, and the episode's own download control. */
@Composable
private fun EpisodeRow(ep: Item, bump: Int, onOffline: (Item, Offline.State?) -> Unit, onClick: () -> Unit) {
    val s = offlineState(ep.id, bump)
    Row(
        Modifier.fillMaxWidth().tap(onClick = onClick).padding(horizontal = 22.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Art(ep.wide, ep.title, Modifier.width(128.dp).aspectRatio(16f / 9f)) { if (!ep.watched) CardProgress(ep.progress) }
        Column(Modifier.weight(1f)) {
            Text("${ep.episode}. ${ep.title}", style = Type.Card.copy(fontSize = 14.5.sp), maxLines = 2, overflow = TextOverflow.Ellipsis)
            val (sub, lit) = when {
                s?.done == true -> "On phone" to true
                s != null -> "${(s.progress * 100).toInt()}%" to true
                ep.watched -> "Watched" to false
                ep.pos > 0 && ep.durMs > ep.pos -> "${hm(ep.durMs - ep.pos)} left" to false
                ep.durMs > 0 -> hm(ep.durMs) to false
                else -> "" to false
            }
            if (sub.isNotEmpty()) Text(sub, style = Type.Sub.figures().copy(color = if (lit) Muted else Faint), modifier = Modifier.padding(top = 3.dp))
        }
        Box(Modifier.size(36.dp).clip(CircleShape).tap { onOffline(ep, s) }, contentAlignment = Alignment.Center) { OfflineGlyph(s, 36.dp) }
    }
}

/** Downloaded: a white check. Under way: a ring filling, with a stop mark. Otherwise: the download arrow. */
@Composable
private fun OfflineGlyph(s: Offline.State?, box: Dp) {
    when {
        s?.done == true -> Icon(AppIcons.CheckLine, "Downloaded", tint = Ink, modifier = Modifier.size(19.dp))
        s != null -> Box(Modifier.size(box), contentAlignment = Alignment.Center) {
            val ring = if (box > 40.dp) 34.dp else 32.dp
            Canvas(Modifier.size(ring)) {
                val w = 2.dp.toPx()
                val r = Size(size.width - w, size.height - w)
                drawArc(Color.White.copy(alpha = 0.14f), 0f, 360f, false, Offset(w / 2, w / 2), r, style = Stroke(w))
                drawArc(Ink, -90f, 360f * s.progress.coerceIn(0.02f, 1f), false, Offset(w / 2, w / 2), r, style = Stroke(w, cap = StrokeCap.Round))
            }
            Icon(AppIcons.X, "Stop download", tint = Ink, modifier = Modifier.size(12.dp))
        }
        else -> Icon(AppIcons.DownloadLine, "Download", tint = if (box > 40.dp) Ink else Muted, modifier = Modifier.size(19.dp))
    }
}

/** An item's offline copy, watched every second while it's still coming down. */
@Composable
private fun offlineState(id: String, bump: Int): Offline.State? {
    var state by remember(id) { mutableStateOf<Offline.State?>(null) }
    LaunchedEffect(id, bump) {
        while (true) {
            val s = withContext(Dispatchers.IO) { Offline.state(id) }
            state = s
            if (s == null || s.done) break
            delay(1000)
        }
    }
    return state
}

/** Round faces with names under them. */
@Composable
private fun Cast(cast: List<Person>) {
    if (cast.isEmpty()) return
    Column {
        SectionTitle("Cast")
        LazyRow(contentPadding = PaddingValues(horizontal = Side), horizontalArrangement = Arrangement.spacedBy(14.dp)) {
            items(cast.take(12)) { p ->
                Column(Modifier.width(76.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                    Box(Modifier.size(72.dp).clip(CircleShape).background(Raised), contentAlignment = Alignment.Center) {
                        val photo = Api.img(p.photo.ifEmpty { null }, "w185")
                        if (photo != null) AsyncImage(photo, p.name, Modifier.fillMaxSize(), contentScale = ContentScale.Crop)
                        else Text(p.name.split(" ").mapNotNull { it.firstOrNull()?.toString() }.take(2).joinToString(""), style = Type.Label, color = Muted)
                    }
                    Text(p.name, style = Type.Meta, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 8.dp))
                    if (p.role.isNotEmpty()) Text(p.role, style = Type.Sub, maxLines = 1, overflow = TextOverflow.Ellipsis)
                }
            }
        }
    }
}

// ---------- admin: fix the TMDB match ----------

/** Searches TMDB for the right title and pins the item to the one picked. */
@Composable
private fun FixMatchSheet(item: Item, onDismiss: () -> Unit, onDone: () -> Unit) {
    val scope = rememberCoroutineScope()
    var q by remember { mutableStateOf(item.title.ifEmpty { item.displayTitle }) }
    var results by remember { mutableStateOf<List<JSONObject>?>(null) }
    var busy by remember { mutableStateOf(false) }
    var err by remember { mutableStateOf<String?>(null) }
    suspend fun search() {
        if (q.isBlank()) return
        busy = true
        err = null
        try {
            val kind = if (item.isShow) "show" else "movie"
            results = Api.get("/api/tmdb/search?kind=$kind&q=" + java.net.URLEncoder.encode(q.trim(), "UTF-8")).optJSONArray("results").objects()
        } catch (e: Exception) {
            err = e.message ?: Api.unreachable
        }
        busy = false
    }
    LaunchedEffect(Unit) { search() }
    Sheet(onDismiss, "Fix match") {
        Field(
            q, { q = it }, "Title", ime = ImeAction.Search, onIme = { scope.launch { search() } },
            trailing = { IconTap(AppIcons.SearchLine, "Search", tint = Ink) { scope.launch { search() } } },
        )
        err?.let { Text(it, style = Type.Sub.copy(color = Red), modifier = Modifier.padding(top = 12.dp)) }
        Column(Modifier.padding(top = 12.dp).heightIn(max = 420.dp).verticalScroll(rememberScrollState())) {
            val r = results
            when {
                busy && r == null -> Box(Modifier.fillMaxWidth().padding(24.dp), contentAlignment = Alignment.Center) { LoadingRing() }
                r != null && r.isEmpty() -> Text("TMDB has nothing by that name.", style = Type.Body.copy(color = Muted), modifier = Modifier.padding(vertical = 16.dp))
                else -> r.orEmpty().forEach { m ->
                    val name = m.optString("title")
                    val year = m.optInt("year").takeIf { it > 0 }
                    Row(
                        Modifier.fillMaxWidth().clip(RoundedCornerShape(12.dp)).tap {
                            scope.launch {
                                try {
                                    Api.post("/api/library/match", JSONObject().put("id", item.id).put("tmdb", m.optLong("tmdb")))
                                    onDone()
                                } catch (e: Exception) {
                                    err = e.message ?: Api.unreachable
                                }
                            }
                        }.padding(vertical = 8.dp),
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Art(Api.img(m.optString("poster").ifEmpty { null }, "w154"), name, Modifier.width(46.dp).aspectRatio(2f / 3f), RoundedCornerShape(6.dp))
                        Column(Modifier.weight(1f)) {
                            Text(listOfNotNull(name, year?.toString()).joinToString(" · "), style = Type.Row, maxLines = 1, overflow = TextOverflow.Ellipsis)
                            val ov = m.optString("overview")
                            if (ov.isNotEmpty()) Text(ov, style = Type.Sub, maxLines = 2, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 2.dp))
                        }
                    }
                }
            }
        }
    }
}

// ---------- details: the numbers, one tap away ----------

@Composable
private fun DetailsPage(it: Item, onClose: () -> Unit) {
    BackHandler(onBack = onClose)
    Box(
        Modifier.fillMaxSize().background(Base)
            .clickable(remember { androidx.compose.foundation.interaction.MutableInteractionSource() }, null) {},
    ) {
        FadeIn {
            Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).statusBarsPadding().navigationBarsPadding().padding(bottom = 24.dp)) {
                Box(Modifier.padding(start = 8.dp, top = 8.dp).size(ButtonHeight).tap(onClick = onClose), contentAlignment = Alignment.Center) {
                    Icon(AppIcons.Close, "Close", tint = Ink, modifier = Modifier.size(24.dp))
                }
                Column(Modifier.padding(horizontal = Side)) {
                    Text("Details", style = Type.Title, modifier = Modifier.padding(top = 8.dp))
                    if (it.isEpisode) Text("S${it.season}, E${it.episode} · ${it.title}", style = Type.Meta, color = Muted, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 4.dp))
                    val i = it.info
                    val raw = it.raw.optJSONObject("info")
                    val w = raw?.optInt("w") ?: 0
                    val h = raw?.optInt("h") ?: 0
                    Row(Modifier.fillMaxWidth().padding(top = 24.dp)) {
                        i?.res?.ifEmpty { null }?.let { r -> KeyFigure(r, qualityName(r)) }
                        i?.mbps?.takeIf { m -> m > 0 }?.let { m -> KeyFigure("%.1f".format(m), "Mb/s") }
                        i?.fps?.takeIf { f -> f > 0 }?.let { f -> KeyFigure("%.3f".format(f).replace(".000", ""), "fps") }
                    }
                    SpecGroup(
                        "Picture",
                        listOfNotNull(
                            ("Resolution" to "$w × $h").takeIf { w > 0 && h > 0 },
                            i?.vcodec?.ifEmpty { null }?.let { v -> "Video" to codecName(v) },
                            i?.hdr?.ifEmpty { null }?.let { d -> "HDR" to d },
                        ),
                    )
                    // English first, the way you'd want to read it
                    val tracks = i?.tracks.orEmpty().ifEmpty { listOfNotNull(i?.audio?.ifEmpty { null }) }.map(::audioLine)
                        .sortedByDescending { t -> t.startsWith("English") }
                        .map { t -> if (", " in t) t.substringBefore(", ") to t.substringAfter(", ") else "Audio" to t }
                    // however many a file carries, only English matters here
                    val sidecars = it.raw.optJSONArray("subs").objects().map { s -> s.optString("label") }
                    val subs = (i?.subs.orEmpty() + sidecars).filter { s -> s.isNotEmpty() }
                    val subtitles = if (subs.isEmpty()) emptyList() else listOf("Subtitles" to if (subs.any { s -> s.contains("english", ignoreCase = true) }) "English" else "No English")
                    SpecGroup("Languages", tracks + subtitles)
                    SpecGroup(
                        "File",
                        listOfNotNull(
                            it.size.takeIf { s -> s > 0 }?.let { s -> "Size" to gb(s) },
                            i?.dur?.takeIf { d -> d > 0 }?.let { d -> "Length" to lengthName(d) },
                        ),
                    )
                }
            }
        }
    }
}

@Composable
private fun androidx.compose.foundation.layout.RowScope.KeyFigure(value: String, name: String) {
    Column(Modifier.weight(1f)) {
        Text(value, style = Type.Title.figures())
        Text(name, style = Type.Meta, color = Muted)
    }
}

/** A heading under a hairline, then its rows: the name on the left, its value on the right. */
@Composable
private fun SpecGroup(heading: String, rows: List<Pair<String, String>>) {
    if (rows.isEmpty()) return
    Box(Modifier.padding(top = 24.dp).fillMaxWidth().height(1.dp).background(Overlay))
    Text(heading, style = Type.Caption, color = Muted, modifier = Modifier.padding(top = 12.dp, bottom = 4.dp))
    rows.forEach { (name, value) ->
        Row(Modifier.fillMaxWidth().height(32.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(name, style = Type.Body, color = Muted, maxLines = 1)
            Spacer(Modifier.weight(1f))
            Text(value, style = Type.Label.figures(), maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(start = 16.dp))
        }
    }
}

private fun gb(bytes: Long): String = if (bytes >= 1e9) "%.1f GB".format(bytes / 1e9) else "%d MB".format((bytes / 1e6).toInt())

/** "AAC 5.1 · English" as the server sends it, read the way a person says it: "English, AAC 5.1". */
private fun audioLine(track: String): String {
    val parts = track.split(" · ")
    val format = parts[0].replace("DD+", "Dolby Digital+").replace("DD ", "Dolby Digital ").replace("stereo", "Stereo").replace("mono", "Mono")
    return if (parts.size > 1) "${parts[1]}, $format" else format
}

/** "Full HD", "4K Ultra HD": the words for a resolution. */
private fun qualityName(res: String) = when (res) {
    "4K" -> "4K Ultra HD"
    "1080p" -> "Full HD"
    "720p" -> "HD"
    else -> res
}

/** "HEVC, 10-bit": the codec without the jargon around it. */
private fun codecName(v: String) = when {
    v.contains("Main 10") -> v.substringBefore(" Main") + ", 10-bit"
    v.contains(" Main") || v.contains(" High") -> v.substringBefore(" ")
    else -> v
}

/** "59m 45s". */
private fun lengthName(sec: Double): String {
    val s = sec.toLong()
    return listOfNotNull((s / 3600).takeIf { it > 0 }?.let { "${it}h" }, "${s / 60 % 60}m", "${s % 60}s").joinToString(" ")
}
