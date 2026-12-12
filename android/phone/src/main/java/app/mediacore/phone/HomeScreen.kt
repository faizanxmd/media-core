package app.mediacore.phone

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.GridItemSpan
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Text
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.pulltorefresh.PullToRefreshDefaults
import androidx.compose.material3.pulltorefresh.rememberPullToRefreshState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import app.mediacore.core.Api
import app.mediacore.core.Item
import app.mediacore.core.Offline
import coil3.compose.AsyncImage
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private val LibraryFilters = listOf("All", "Films", "Shows")
private val GridSide = 12.dp

/** The cinema: the hero, Continue Watching, what's on this phone, then the whole library as posters. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HomeScreen(nav: Nav) {
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    var error by remember { mutableStateOf<String?>(null) }
    var searching by remember { mutableStateOf(false) }
    var refreshing by remember { mutableStateOf(false) }
    val cache = remember { java.io.File(ctx.cacheDir, "home.json") }
    var offline by remember { mutableStateOf<List<Item>>(emptyList()) }
    LaunchedEffect(Unit) {
        if (nav.home == null) withContext(Dispatchers.IO) { nav.restoreHome(cache) }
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
    if (home == null && offline.isEmpty()) {
        if (error != null) ErrorView(error!!, onRetry = { error = null; nav.refresh++ }) else Loading()
        return
    }

    val featured = home?.cont?.firstOrNull() ?: home?.recent?.firstOrNull()
    val cont = home?.cont.orEmpty().filter { it.id != featured?.id }
    val library = remember(home, nav.filter) {
        when (nav.filter) {
            1 -> home?.movies.orEmpty()
            2 -> home?.shows.orEmpty()
            else -> (home?.movies.orEmpty() + home?.shows.orEmpty()).sortedByDescending { it.added }
        }
    }
    // the filter pins to the top once the library's own header scrolls away
    val headerAt = 1 + (if (cont.isNotEmpty()) 1 else 0) + (if (offline.isNotEmpty()) 1 else 0)
    val grid = nav.homeGrid
    val pinned by remember(headerAt) { derivedStateOf { grid.firstVisibleItemIndex > headerAt } }
    val open = { it: Item -> nav.open(Screen.Detail(if (it.isEpisode) it.showId.ifEmpty { it.id } else it.id)) }

    val pull = rememberPullToRefreshState()
    PullToRefreshBox(
        isRefreshing = refreshing,
        onRefresh = {
            scope.launch {
                refreshing = true
                runCatching { nav.loadHome(cache) }
                refreshing = false
            }
        },
        modifier = Modifier.fillMaxSize(),
        state = pull,
        indicator = {
            PullToRefreshDefaults.Indicator(
                state = pull, isRefreshing = refreshing,
                modifier = Modifier.align(Alignment.TopCenter).statusBarsPadding(),
                containerColor = Overlay, color = Ink,
            )
        },
    ) {
        LazyVerticalGrid(
            GridCells.Fixed(3), Modifier.fillMaxSize(), state = grid,
            contentPadding = PaddingValues(start = GridSide, end = GridSide, bottom = 128.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            item("hero", span = { GridItemSpan(maxLineSpan) }) {
                Box(Modifier.bleed(GridSide)) {
                    if (featured != null) {
                        HomeHero(
                            featured,
                            onSearch = { searching = true },
                            onPlay = { openItem(ctx, scope, nav, featured, resume = true) },
                            onInfo = { open(featured) },
                        )
                    } else {
                        TopBar(Modifier.statusBarsPadding().padding(top = 12.dp)) { searching = true }
                    }
                }
            }
            if (cont.isNotEmpty()) item("cont", span = { GridItemSpan(maxLineSpan) }) {
                Column(Modifier.bleed(GridSide)) {
                    SectionTitle("Continue Watching", Modifier.padding(top = 0.dp))
                    LazyRow(contentPadding = PaddingValues(horizontal = Side), horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                        items(cont, key = { it.id }) { WideCard(it) { openItem(ctx, scope, nav, it, resume = true) } }
                    }
                }
            }
            if (offline.isNotEmpty()) item("offline", span = { GridItemSpan(maxLineSpan) }) {
                Column(Modifier.bleed(GridSide)) {
                    SectionTitle("On This Phone")
                    LazyRow(contentPadding = PaddingValues(horizontal = Side), horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                        items(offline, key = { it.id }) { PhoneCard(it) { PlayerActivity.play(ctx, listOf(it), 0) } }
                    }
                }
            }
            if (home != null) item("library", span = { GridItemSpan(maxLineSpan) }) {
                Column(Modifier.bleed(GridSide)) {
                    SectionTitle("Library")
                    Pills(LibraryFilters, nav.filter, Modifier.padding(start = Side, bottom = 8.dp)) { nav.filter = it }
                }
            }
            items(library, key = { it.id }) { PosterCard(it) { open(it) } }
        }
    }

    // scrolled into the library: its filter and search stay at hand
    AnimatedVisibility(pinned && !searching, enter = fadeIn() + slideInVertically { -it / 3 }, exit = fadeOut() + slideOutVertically { -it / 3 }) {
        Row(
            Modifier.fillMaxWidth().background(Base.copy(alpha = 0.92f)).statusBarsPadding()
                .padding(start = Side, end = 12.dp, top = 8.dp, bottom = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Pills(LibraryFilters, nav.filter) { nav.filter = it }
            Spacer(Modifier.weight(1f))
            IconTap(AppIcons.SearchLine, "Search", tint = Muted, iconSize = 21.dp) { searching = true }
        }
    }
    if (searching) SearchOverlay(nav) { searching = false }
}

/** The disc and the name on the left, search on the right. */
@Composable
private fun TopBar(modifier: Modifier = Modifier, onSearch: () -> Unit) {
    Row(modifier.fillMaxWidth().padding(start = Side, end = 10.dp), verticalAlignment = Alignment.CenterVertically) {
        Disc(24.dp)
        Wordmark(Modifier.padding(start = 10.dp))
        Spacer(Modifier.weight(1f))
        IconTap(AppIcons.SearchLine, "Search", tint = Ink, iconSize = 22.dp, onClick = onSearch)
    }
}

/** The title at the top, tall and full-bleed: its picture melts into the page under the name and Resume. */
@Composable
private fun HomeHero(item: Item, onSearch: () -> Unit, onPlay: () -> Unit, onInfo: () -> Unit) {
    val h = (LocalConfiguration.current.screenWidthDp * 1.36f).dp.coerceAtMost(600.dp)
    Box(Modifier.fillMaxWidth().height(h)) {
        AsyncImage(item.banner ?: item.wide, null, Modifier.fillMaxSize().tap(onClick = onInfo), contentScale = ContentScale.Crop)
        Box(Modifier.fillMaxSize().background(HeroMelt))
        TopBar(Modifier.statusBarsPadding().padding(top = 12.dp), onSearch)
        Column(Modifier.align(Alignment.BottomCenter).padding(horizontal = 24.dp), horizontalAlignment = Alignment.CenterHorizontally) {
            BigTitle(item.showTitle, center = true)
            val left = timeLeft(item)
            val meta = when {
                item.isEpisode -> listOfNotNull(item.code, left).joinToString(" · ")
                left != null -> left
                else -> (listOfNotNull(item.displayYear.takeIf { it > 0 }?.toString()) + item.meta?.genres.orEmpty().take(1)).joinToString(" · ")
            }
            if (meta.isNotEmpty()) Text(meta, style = Type.Small.figures().copy(color = Ink.copy(alpha = 0.66f), fontWeight = androidx.compose.ui.text.font.FontWeight.Normal), textAlign = TextAlign.Center, modifier = Modifier.padding(top = 18.dp))
            Row(Modifier.padding(top = 20.dp), horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically) {
                WhitePill(if (left != null) "Resume" else "Play", Modifier.widthIn(min = 170.dp), icon = AppIcons.PlayFill, onClick = onPlay)
                RoundButton(AppIcons.InfoLine, "Details", size = 50.dp, bg = Color.White.copy(alpha = 0.13f), onClick = onInfo)
            }
        }
    }
}
