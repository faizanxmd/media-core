package app.mediacore.phone

import app.mediacore.common.Lineup
import app.mediacore.common.gb
import android.widget.Toast
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.foundation.layout.RowScope
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.onClick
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
import app.mediacore.common.Api
import app.mediacore.common.Opening
import app.mediacore.common.Item
import app.mediacore.common.Offline
import app.mediacore.common.Person
import app.mediacore.common.hm
import app.mediacore.common.objects
import app.mediacore.player.HeadStart
import coil3.compose.AsyncImage
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject

/** The title page's picture: clear at the top under the buttons, then down into the page. */
private val DetailMelt = Brush.verticalGradient(
    0f to Base.copy(alpha = .72f), .2f to Base.copy(alpha = .12f), .34f to Base.copy(alpha = .06f),
    .5f to Base.copy(alpha = .48f), .66f to Base.copy(alpha = .8f), .88f to Base.copy(alpha = .91f), 1f to Base,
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
    val target = if (show || main.type == "season") upNext ?: main.seasons.firstNotNullOfOrNull { it.episodes.firstOrNull() } else main
    LaunchedEffect(target?.id) {
        val warmed = target?.let { Opening.giveHeadStart(ctx, it) }
        if (warmed != null) {
            try { kotlinx.coroutines.awaitCancellation() } finally { HeadStart.cancel(warmed) }
        }
    }
    val play = { fromStart: Boolean ->
        if (target != null) scope.launch { PlayerActivity.play(ctx, Lineup.of(target, main), fromStart) }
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
    var deleting by remember(id) { mutableStateOf<List<String>?>(null) } // asks before deleting: what else would go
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
                onOffline = onOffline, onFix = { fixing = true },
                onDelete = {
                    scope.launch {
                        try {
                            val also = Api.get("/api/library/delete?id=${main.id}").optJSONArray("also")
                            deleting = List(also?.length() ?: 0) { also!!.getString(it) }
                        } catch (e: Exception) {
                            Toast.makeText(ctx, e.message ?: Api.unreachable, Toast.LENGTH_LONG).show()
                        }
                    }
                },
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
                    scope.launch { PlayerActivity.play(ctx, Lineup.of(ep, main)) }
                }
            }
        } else if (!show) {
            item("cast") { Cast(main.meta?.cast.orEmpty()) }
        }
    }

    if (details) DetailsPage(target ?: main, main.wide ?: main.poster) { details = false }
    if (fixing) FixMatchSheet(main, onDismiss = { fixing = false }) {
        fixing = false
        nav.refresh++
        scope.launch { load() }
    }
    deleting?.let { also -> ConfirmSheet(
        "Delete ${main.displayTitle}?",
        if (also.isEmpty()) "It goes for every device."
        else "It came as one download with ${also.joinToString(", ")}. Deleting it deletes that too.",
        "Delete",
        onConfirm = {
            scope.launch {
                try {
                    Api.post("/api/library/delete", JSONObject().put("id", main.id).put("also", also.isNotEmpty()))
                    nav.titles.remove(id)
                    nav.refresh++
                    Toast.makeText(ctx, "${main.displayTitle} deleted", Toast.LENGTH_SHORT).show()
                    nav.back()
                } catch (e: Exception) {
                    Toast.makeText(ctx, e.message ?: Api.unreachable, Toast.LENGTH_LONG).show()
                }
            }
        },
        onDismiss = { deleting = null },
    ) }
    dropping?.let { (it, done) -> DropCopySheet(it, done, scope, onDropped = { offlineBump++ }) { dropping = null } }
}

/** Keep the primary actions above the synopsis, even with long titles. */
@Composable
private fun Head(
    nav: Nav, main: Item, target: Item?, show: Boolean, allWatched: Boolean, bump: Int,
    onPlay: (Boolean) -> Unit, onWatched: () -> Unit, onDetails: () -> Unit,
    onOffline: (Item, Offline.State?) -> Unit, onFix: () -> Unit, onDelete: () -> Unit,
) {
    val config = LocalConfiguration.current
    val narrow = config.screenWidthDp < 360 || config.fontScale > 1.15f
    val image = main.wide ?: main.poster
    val reveal = if (image == null) 12.dp else minOf(config.screenWidthDp * .32f, config.screenHeightDp * .17f).dp
    var menu by remember { mutableStateOf(false) }
    val meta = main.meta
    val remaining = timeLeft(target)
    val len = main.durMs.takeIf { it > 0 } ?: ((meta?.runtime ?: 0) * 60000L)
    val facts = listOfNotNull(main.displayYear.takeIf { it > 0 }?.toString(),
        if (show) main.seasons.size.let { n -> if (n == 1) "1 season" else "$n seasons" } else len.takeIf { it > 0 }?.let(::hm),
        meta?.genres?.firstOrNull())
    Column {
        // One continuous image behind the header, title, facts and playback controls.
        Box(Modifier.fillMaxWidth()) {
            if (image != null) {
                AsyncImage(image, null, Modifier.matchParentSize(), alignment = Alignment.TopCenter,
                    contentScale = ContentScale.Crop)
                Box(Modifier.matchParentSize().background(DetailMelt))
            }
            Column(Modifier.fillMaxWidth().statusBarsPadding()) {
                Row(Modifier.fillMaxWidth().padding(horizontal = 6.dp), verticalAlignment = Alignment.CenterVertically) {
                    IconTap(AppIcons.BackLine, "Back", Modifier.size(48.dp), Ink, 22.dp, nav::back)
                    Spacer(Modifier.weight(1f))
                    Box {
                        IconTap(AppIcons.More, "More", Modifier.size(48.dp), Ink, 22.dp) { menu = true }
                        PopupList(menu, { menu = false }) {
                            MenuLine(if (allWatched) "Mark as unwatched" else "Mark as watched", AppIcons.Watched) {
                                menu = false
                                onWatched()
                            }
                            if (nav.admin) {
                                DropdownMenuItem(text = { Text("Fix match", style = Type.Label) }, onClick = { menu = false; onFix() })
                                DropdownMenuItem(text = { Text("Delete", style = Type.Label, color = Red) }, onClick = { menu = false; onDelete() })
                            }
                        }
                    }
                }
                Column(Modifier.fillMaxWidth().padding(horizontal = if (narrow) 14.dp else Side)) {
                    Spacer(Modifier.height(reveal))
                    TitleArtwork(main.logo, main.displayTitle, compact = false)
                    Row(Modifier.padding(top = 10.dp, bottom = 14.dp), verticalAlignment = Alignment.CenterVertically) {
                        Text(facts.joinToString(" · "), style = Type.Small.figures(), color = Ink.copy(alpha = .85f),
                            maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f, fill = false))
                        val source = target ?: main
                        val info = source.raw.optJSONObject("info")
                        QualityBadge(qualityClass(info?.optInt("w") ?: 0, info?.optInt("h") ?: 0) ?: source.info?.res)
                    }
                    if (target != null && (remaining != null || target.isEpisode)) {
                        Row(Modifier.fillMaxWidth().padding(bottom = 10.dp), verticalAlignment = Alignment.CenterVertically) {
                            if (target.isEpisode) Text(target.code, style = Type.Meta, modifier = Modifier.padding(end = 12.dp))
                            if (remaining != null) {
                                Box(Modifier.weight(1f).height(2.dp).background(Rim)) {
                                    Box(Modifier.fillMaxWidth(target.progress).height(2.dp).background(Ink))
                                }
                                Text(remaining, style = Type.Meta.figures(), modifier = Modifier.padding(start = 12.dp))
                            }
                        }
                    }
                    val stack = config.screenWidthDp / config.fontScale < 320
                    val play: @Composable () -> Unit = {
                        WhitePill(if (remaining == null) "Play" else "Resume",
                            if (stack) Modifier.fillMaxWidth() else Modifier.width(if (narrow) 106.dp else 120.dp),
                            icon = AppIcons.Play, height = 48.dp, enabled = target != null) { onPlay(false) }
                    }
                    if (stack) play()
                    Row(Modifier.fillMaxWidth().padding(vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
                        if (!stack) play()
                        if (target != null) {
                            if (remaining != null || target.pos > 0 || target.watched) {
                                TitleAction("Restart", "Play from start", { onPlay(true) }) {
                                    Icon(AppIcons.ReplayLine, null, Modifier.size(21.dp), tint = Ink)
                                }
                            }
                            val status = offlineState(target.id, bump)
                            val action = when {
                                status == null -> "Download"
                                status.done -> "Remove"
                                else -> "Stop"
                            }
                            TitleAction(action, if (status == null) action else "$action download", { onOffline(target, status) }) {
                                OfflineGlyph(status, 34.dp)
                            }
                        }
                        TitleAction("Info", "Media information", onDetails) {
                            Icon(AppIcons.InfoLine, null, Modifier.size(21.dp), tint = Ink)
                        }
                    }
                }
            }
        }
        Column(Modifier.padding(horizontal = Side)) {
            meta?.overview?.trim()?.takeIf { it.isNotBlank() }?.let { Synopsis(it) }
            if (!show) {
                val credits = listOf("Directed by" to meta?.director.orEmpty().joinToString(),
                    "Studio" to meta?.studio.orEmpty(), "Music" to meta?.music.orEmpty().joinToString(),
                    "Genres" to meta?.genres.orEmpty().joinToString()).filter { it.second.isNotBlank() }
                if (credits.isNotEmpty()) {
                    Box(Modifier.padding(top = 18.dp, bottom = 10.dp).fillMaxWidth().height(1.dp).background(Hair))
                    credits.forEach { (label, value) ->
                        Row(Modifier.fillMaxWidth().padding(vertical = 6.dp)) {
                            Text(label, style = Type.Small, color = Muted, modifier = Modifier.weight(.36f))
                            Text(value, style = Type.Small, modifier = Modifier.weight(.64f), textAlign = TextAlign.End)
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun RowScope.TitleAction(label: String, description: String, action: () -> Unit, glyph: @Composable () -> Unit) {
    Column(Modifier.weight(1f).heightIn(min = 52.dp).clearAndSetSemantics {
        contentDescription = description
        role = Role.Button
        onClick { action(); true }
    }.tap(onClick = action), horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.Center) {
        Box(Modifier.height(32.dp), contentAlignment = Alignment.Center) { glyph() }
        Text(label, style = Type.Meta, color = Ink, textAlign = TextAlign.Center)
    }
}

@Composable
private fun Synopsis(text: String) {
    var expanded by remember(text) { mutableStateOf(false) }
    var overflow by remember(text) { mutableStateOf(false) }
    Column(Modifier.fillMaxWidth().tap(enabled = overflow || expanded) { expanded = !expanded }.padding(top = 8.dp)) {
        Text(text, style = Type.Body.copy(fontSize = 15.sp, lineHeight = 21.sp), color = Ink.copy(alpha = .84f),
            maxLines = if (expanded) Int.MAX_VALUE else 3, overflow = TextOverflow.Ellipsis,
            onTextLayout = { if (!expanded) overflow = it.hasVisualOverflow })
        if (overflow || expanded) Text(if (expanded) "Show less" else "Read more", style = Type.Small,
            modifier = Modifier.padding(top = 5.dp, bottom = 4.dp))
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
                ep.left != null -> timeLeft(ep).orEmpty() to false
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
private fun DetailsPage(it: Item, backdrop: String?, onClose: () -> Unit) {
    BackHandler(onBack = onClose)
    Box(
        Modifier.fillMaxSize().background(Base)
            .clickable(remember { androidx.compose.foundation.interaction.MutableInteractionSource() }, null) {},
    ) {
        if (backdrop != null) {
            Box(Modifier.fillMaxWidth().height(310.dp)) {
                AsyncImage(backdrop, null, Modifier.matchParentSize(), contentScale = ContentScale.Crop)
                Box(Modifier.matchParentSize().background(Brush.verticalGradient(listOf(Base.copy(alpha = .78f), Base))))
            }
        }
        FadeIn {
            Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).statusBarsPadding().navigationBarsPadding().padding(bottom = 24.dp)) {
                Box(Modifier.padding(start = 8.dp, top = 8.dp).size(ButtonHeight).tap(onClick = onClose), contentAlignment = Alignment.Center) {
                    Icon(AppIcons.Close, "Close", tint = Ink, modifier = Modifier.size(24.dp))
                }
                Column(Modifier.padding(horizontal = Side)) {
                    Text("Media information", style = Type.Title, modifier = Modifier.padding(top = 8.dp))
                    if (it.isEpisode) Text("S${it.season}, E${it.episode} · ${it.title}", style = Type.Meta, color = Muted, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 4.dp))
                    val i = it.info
                    val raw = it.raw.optJSONObject("info")
                    val w = raw?.optInt("w") ?: 0
                    val h = raw?.optInt("h") ?: 0
                    // the picture inside its black bars, else the whole frame as shown, else as stored
                    val ar = listOf("ar", "dar").firstNotNullOfOrNull { k -> raw?.optDouble(k, 0.0)?.takeIf { r -> r > 0.0 } } ?: (if (w > 0 && h > 0) w.toDouble() / h else null)
                    val vbits = raw?.optInt("vbits", 0) ?: 0
                    Row(Modifier.fillMaxWidth().padding(top = 24.dp)) {
                        i?.res?.ifEmpty { null }?.let { r -> KeyFigure(r, qualityName(r)) }
                        i?.mbps?.takeIf { m -> m > 0 }?.let { m -> KeyFigure("%.1f".format(m), "Mb/s") }
                        i?.fps?.takeIf { f -> f > 0 }?.let { f -> KeyFigure("%.3f".format(f).replace(".000", ""), "fps") }
                    }
                    SpecGroup(
                        "Picture",
                        listOfNotNull(
                            ("Resolution" to "$w × $h").takeIf { w > 0 && h > 0 },
                            ar?.let { r -> "Aspect ratio" to "%.2f : 1".format(r) },
                            i?.vcodec?.ifEmpty { null }?.let { v -> "Video" to codecName(v, vbits) },
                            ("Dynamic range" to (i?.hdr?.ifEmpty { null } ?: "SDR")).takeIf { w > 0 || !i?.vcodec.isNullOrEmpty() || !i?.hdr.isNullOrEmpty() },
                        ),
                    )
                    // English first, the way you'd want to read it
                    val tracks = i?.tracks.orEmpty().ifEmpty { listOfNotNull(i?.audio?.ifEmpty { null }) }.map(::audioLine)
                        .sortedByDescending { t -> t.startsWith("English") }
                        .map { t -> if (", " in t) t.substringBefore(", ") to t.substringAfter(", ") else "Audio" to t }
                    // however many a file carries, only English matters here
                    val sidecars = it.raw.optJSONArray("subs").objects().map { s -> s.optString("label") }
                    val subs = (i?.subs.orEmpty() + sidecars).filter { s -> s.isNotEmpty() }
                    val hasEnglish = subs.any { s ->
                        val base = s.substringBefore(" (").substringBefore(" | ").trim()
                        base.equals("en", ignoreCase = true) || base.equals("eng", ignoreCase = true) || s.contains("english", ignoreCase = true)
                    }
                    val subtitles = if (subs.isEmpty()) emptyList() else listOf("Subtitles" to if (hasEnglish) "English" else "No English")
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

private val LANG_NAMES = mapOf(
    "en" to "English", "hi" to "Hindi", "fr" to "French", "es" to "Spanish",
    "ja" to "Japanese", "de" to "German", "it" to "Italian", "ko" to "Korean",
    "zh" to "Chinese", "ar" to "Arabic", "ru" to "Russian", "pt" to "Portuguese",
)

private val PAREN_LANG = Regex("""\s*\(([^()]+)\)$""")

/** "AAC 5.1 · English" as the server sends it, read the way a person says it: "English, AAC 5.1". */
private fun audioLine(track: String): String {
    val parts = track.split(" · ")
    val rawFmt: String
    val rawLang: String?
    if (parts.size > 1) {
        rawFmt = parts[0].trim()
        rawLang = parts[1].trim().ifEmpty { null }
    } else {
        val m = PAREN_LANG.find(track)
        rawFmt = if (m != null) track.removeRange(m.range).trim() else track.trim()
        rawLang = m?.groupValues?.get(1)?.trim()?.ifEmpty { null }
    }
    val format = rawFmt.replace("DD+", "Dolby Digital+").replace("DD ", "Dolby Digital ").replace("stereo", "Stereo").replace("mono", "Mono")
    val lang = rawLang?.let { LANG_NAMES[it.lowercase()] ?: it }
    return if (lang != null) "$lang, $format" else format
}

/** "Full HD", "4K Ultra HD": the words for a resolution. */
private fun qualityName(res: String) = when (res) {
    "4K" -> "4K Ultra HD"
    "1080p" -> "Full HD"
    "720p" -> "HD"
    else -> res
}

/** "HEVC, 10-bit": the codec without the jargon around it. */
private fun codecName(v: String, vbits: Int = 0): String {
    val base = when {
        v.contains(" Main") -> v.substringBefore(" Main")
        v.contains(" High") -> v.substringBefore(" High")
        else -> v
    }
    return when {
        vbits > 8 -> "$base, $vbits-bit"
        v.contains("Main 10") -> "$base, 10-bit"
        else -> base
    }
}

/** "59m 45s". */
private fun lengthName(sec: Double): String {
    val s = sec.toLong()
    return listOfNotNull((s / 3600).takeIf { it > 0 }?.let { "${it}h" }, "${s / 60 % 60}m", "${s % 60}s").joinToString(" ")
}
