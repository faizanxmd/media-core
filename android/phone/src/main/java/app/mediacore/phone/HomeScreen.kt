package app.mediacore.phone

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.gestures.snapping.rememberSnapFlingBehavior
import androidx.compose.foundation.gestures.snapping.SnapPosition
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.grid.*
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import app.mediacore.core.Api
import app.mediacore.core.Item
import app.mediacore.core.Offline
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

enum class HomeCollection { Home, Queue, Favourites }

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HomeScreen(nav: Nav) {
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    var error by remember { mutableStateOf<String?>(null) }
    var searching by nav.searching
    var refreshing by remember { mutableStateOf(false) }
    val cache = remember { java.io.File(ctx.cacheDir, "home.json") }
    var offline by remember(Api.viewer()) { mutableStateOf<List<Item>>(emptyList()) }
    LaunchedEffect(Unit) {
        if (nav.home == null) nav.restoreHome(cache)
    }
    LaunchedEffect(nav.refresh) {
        offline = withContext(Dispatchers.IO) { Offline.items().filter { Offline.state(it.id)?.done == true } }
        try {
            nav.loadHome(cache)
            // A stale offline upload may have returned newer progress from another device.
            if (offline.isNotEmpty()) offline = withContext(Dispatchers.IO) {
                Offline.items().filter { Offline.state(it.id)?.done == true }
            }
            error = null
        } catch (e: Exception) {
            if (nav.home == null) error = e.message ?: Api.unreachable
        }
    }
    val home = nav.home


    val cont = home?.cont.orEmpty()
    val prefs = rememberPhonePrefs()
    val favourites = if (nav.collection == HomeCollection.Favourites || prefs.showFavourites) favourites(ctx) else emptySet()
    val library = remember(home, nav.filter, prefs.byYear, favourites, nav.collection) {
        val all = when (nav.filter) {
            1 -> home?.movies.orEmpty()
            2 -> home?.shows.orEmpty()
            else -> home?.movies.orEmpty() + home?.shows.orEmpty()
        }
        val shown = if (nav.collection == HomeCollection.Favourites) all.filter { it.id in favourites } else all
        if (prefs.byYear) shown.sortedByDescending { it.displayYear } else shown.sortedByDescending { it.added }
    }
    fun openTitle(it: Item) = nav.open(Screen.Detail(if (it.isEpisode) it.showId.ifEmpty { it.id } else it.id))
    fun resume(it: Item) = openItem(ctx, scope, nav, it, resume = true)
    var menu by remember { mutableStateOf(false) }
    var filters by remember { mutableStateOf(false) }
    val grid = nav.homeGrid
    val collection = nav.collection
    fun select(value: Int) {
        nav.filter = value
        filters = false
        scope.launch { (if (collection == HomeCollection.Home) grid else nav.favouriteGrid).scrollToItem(0) }
    }
    BackHandler(collection != HomeCollection.Home) { nav.collection = HomeCollection.Home }
    Column(Modifier.fillMaxSize().safeDrawingPadding()) {
        if (collection == HomeCollection.Home) {
            Row(Modifier.fillMaxWidth().height(62.dp).padding(start = Side, end = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                Wordmark()
                Spacer(Modifier.weight(1f))
                IconTap(AppIcons.SearchLine, "Search", Modifier.size(48.dp), Ink, 22.dp) { searching = true }
                Box {
                    IconTap(AppIcons.Menu, "Menu", Modifier.size(48.dp), Ink, 22.dp) { menu = true }
                    PopupList(menu, { menu = false }) {
                        MenuLine("Downloads", AppIcons.DownloadLine, nav.activeJobs) { menu = false; nav.open(Screen.Downloads) }
                        MenuLine("Favourites", AppIcons.Heart) { menu = false; nav.collection = HomeCollection.Favourites }
                        MenuLine("Settings", AppIcons.NavManage, nav.waitingPairs) { menu = false; nav.open(Screen.Manage) }
                    }
                }
            }
        } else {
            PhoneHeader(if (collection == HomeCollection.Queue) "Continue watching" else "Favourites", { nav.collection = HomeCollection.Home })
        }
        if (home == null && offline.isEmpty()) {
            if (error != null) ErrorView(error!!, onRetry = { error = null; nav.refresh++ }) else Loading()
        } else if (collection == HomeCollection.Queue) {
            LazyColumn {
                items(cont, key = { it.id }) { item -> ResumeLine(item, { openTitle(item) }, { resume(item) }) }
            }
        } else {
            if (collection == HomeCollection.Home && cont.isNotEmpty()) {
                val height = with(LocalDensity.current) { 68.sp.toDp().coerceAtLeast(72.dp) + 12.dp }
                val rows = if (LocalConfiguration.current.screenHeightDp < 590 || height > 110.dp) 1 else 2
                Row(Modifier.fillMaxWidth().padding(horizontal = Side).heightIn(min = 44.dp), verticalAlignment = Alignment.CenterVertically) {
                    Text("Continue watching", style = Type.Section, modifier = Modifier.weight(1f))
                    if (cont.size > rows) Text("See all (${cont.size})", style = Type.Small, color = Muted, modifier = Modifier.tap { nav.collection = HomeCollection.Queue }.padding(vertical = 12.dp))
                }
                // Siblings, never nested. One gesture stays with the list on which it began.
                val indicator by animateFloatAsState(if (nav.shelf.isScrollInProgress) .55f else 0f, label = "Shelf scroll")
                LazyColumn(
                    state = nav.shelf,
                    flingBehavior = rememberSnapFlingBehavior(nav.shelf, SnapPosition.Start),
                    modifier = Modifier.height(height * minOf(rows, cont.size)).drawWithContent {
                        drawContent()
                        if (indicator > 0f && cont.size > rows) {
                            val unit = size.height / cont.size
                            val top = unit * (nav.shelf.firstVisibleItemIndex + nav.shelf.firstVisibleItemScrollOffset / height.toPx())
                            val x = size.width - 5.dp.toPx()
                            drawLine(Ink.copy(alpha = indicator), Offset(x, top), Offset(x, top + unit * rows), 2.dp.toPx(), StrokeCap.Round)
                        }
                    },
                ) {
                    items(cont, key = { it.id }) { item -> ResumeLine(item, { openTitle(item) }, { resume(item) }, height) }
                }
            }
            Row(Modifier.fillMaxWidth().padding(start = Side, end = 12.dp).heightIn(min = 56.dp), verticalAlignment = Alignment.CenterVertically) {
                val tabs = listOf("All", "Movies", "Series")
                if (prefs.tabs) {
                    Row(Modifier.weight(1f).horizontalScroll(rememberScrollState())) {
                        tabs.forEachIndexed { i, name -> TextTab(name, i == nav.filter) { select(i) } }
                    }
                } else {
                    val name = when {
                        nav.filter != 0 -> tabs[nav.filter]
                        prefs.byYear -> "By year"
                        collection == HomeCollection.Favourites -> "All favourites"
                        else -> "Recently added"
                    }
                    Text(name, style = Type.Section, modifier = Modifier.weight(1f).tap { filters = true })
                }
                Box {
                    Row(Modifier.height(48.dp).tap { filters = true }.padding(horizontal = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                        Text("Filter", style = Type.Small, color = Muted)
                        Icon(AppIcons.Sort, null, tint = Ink, modifier = Modifier.padding(start = 6.dp).size(19.dp))
                    }
                    PopupList(filters, { filters = false }) {
                        tabs.forEachIndexed { i, t -> ChoiceLine(t, nav.filter == i) { select(i) } }
                        ChoiceLine("Show tabs on Home", prefs.tabs) { prefs.tabs = !prefs.tabs; filters = false }
                        HorizontalDivider(color = Rim)
                        ChoiceLine("Recently added", !prefs.byYear) { prefs.byYear = false; select(nav.filter) }
                        ChoiceLine("By year", prefs.byYear) { prefs.byYear = true; select(nav.filter) }
                    }
                }
            }
            PullToRefreshBox(
                isRefreshing = refreshing, modifier = Modifier.weight(1f),
                onRefresh = {
                    scope.launch {
                        refreshing = true
                        runCatching { nav.loadHome(cache) }
                        refreshing = false
                    }
                },
            ) {
                val columns = prefs.columns
                val side = when (columns) { 4 -> 12.dp; 2 -> 24.dp; else -> Side }
                val gap = when (columns) { 4 -> 8.dp; 2 -> 16.dp; else -> 12.dp }
                LazyVerticalGrid(
                    GridCells.Fixed(columns), Modifier.fillMaxSize(),
                    state = if (collection == HomeCollection.Home) grid else nav.favouriteGrid,
                    contentPadding = PaddingValues(start = side, end = side, bottom = 32.dp),
                    horizontalArrangement = Arrangement.spacedBy(gap), verticalArrangement = Arrangement.spacedBy(gap),
                ) {
                    if (collection == HomeCollection.Home && home == null && offline.isNotEmpty()) item(span = { GridItemSpan(maxLineSpan) }) {
                        Text("On this phone", style = Type.Title)
                    }
                    if (home == null) items(offline, key = { it.id }) { item ->
                        PhoneCard(item) { scope.launch { PlayerActivity.play(ctx, listOf(item), 0) } }
                    }
                    if (home != null && library.isEmpty()) item(span = { GridItemSpan(maxLineSpan) }) {
                        EmptyNote(if (collection == HomeCollection.Favourites) "No favourites here yet" else "No titles here yet")
                    }
                    val groups = if (prefs.byYear) library.groupBy { it.displayYear } else mapOf(0 to library)
                    groups.forEach { (year, titles) ->
                        if (prefs.byYear) item(span = { GridItemSpan(maxLineSpan) }) {
                            Text(if (year == 0) "Unknown year" else year.toString(), style = Type.Shelf)
                        }
                        items(titles, key = { it.id }) { item ->
                            Column(Modifier.tap { openTitle(item) }) {
                                Art(item.poster, item.displayTitle, Modifier.fillMaxWidth().aspectRatio(2f / 3f)) {
                                    if (!item.watched) CardProgress(item.progress)
                                }
                                if (prefs.labels) Text(item.displayTitle, style = Type.Small, maxLines = 2, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 6.dp))
                            }
                        }
                    }
                    if (collection == HomeCollection.Home && prefs.showFavourites) {
                        val saved = library.filter { it.id in favourites }
                        if (saved.isNotEmpty()) item(span = { GridItemSpan(maxLineSpan) }) {
                            Text("Favourites", style = Type.Section)
                        }
                        items(saved, key = { "saved:" + it.id }) { item -> PosterCard(item) { openTitle(item) } }
                    }
                }
            }
        }
    }
    if (searching) SearchOverlay(nav) { searching = false }
}

@Composable
private fun ResumeLine(item: Item, open: () -> Unit, play: () -> Unit, height: Dp = 88.dp) {
    Row(Modifier.fillMaxWidth().height(height).padding(horizontal = Side), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(11.dp)) {
        Art(item.wideSmall, item.showTitle, Modifier.fillMaxWidth(.34f).height(70.dp).tap(onClick = open)) { CardProgress(item.progress) }
        Column(Modifier.weight(1f).tap(onClick = open)) {
            Text(item.showTitle, style = Type.Shelf, maxLines = 2, overflow = TextOverflow.Ellipsis)
            Text(listOfNotNull(item.code.takeIf { item.isEpisode }, timeLeft(item)).joinToString(" · "), style = Type.Meta, color = Muted, maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
        IconTap(AppIcons.Play, "Resume ${item.showTitle}", Modifier.size(48.dp).clip(CardShape).background(Lift), Ink, 20.dp, play)
    }
}
