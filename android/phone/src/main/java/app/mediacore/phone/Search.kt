package app.mediacore.phone

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp
import app.mediacore.core.Api
import app.mediacore.core.Item
import kotlinx.coroutines.delay

/** Search over Home: a field at the top, matching posters under it. Back or Cancel returns to where you were. */
@Composable
fun SearchOverlay(nav: Nav, onClose: () -> Unit) {
    BackHandler(onBack = onClose)
    DisposableEffect(Unit) {
        Sheets.open++
        onDispose { Sheets.open-- }
    }
    var q by remember { mutableStateOf(nav.query) }
    var results by remember { mutableStateOf<List<Item>?>(null) }
    val keyboard = LocalSoftwareKeyboardController.current
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { runCatching { focus.requestFocus() } }
    LaunchedEffect(q) {
        nav.query = q
        if (q.isBlank()) { results = null; return@LaunchedEffect }
        delay(250)
        results = runCatching { Api.items("/api/v1/search?q=" + java.net.URLEncoder.encode(q, "UTF-8")) }.getOrDefault(results)
    }
    Box(
        Modifier.fillMaxSize().background(Base).clickable(remember { MutableInteractionSource() }, null) {}.imePadding(),
    ) {
        Column(Modifier.fillMaxSize().statusBarsPadding()) {
            Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 8.dp, top = 10.dp, bottom = 14.dp), verticalAlignment = Alignment.CenterVertically) {
                Field(
                    q, { q = it }, "Films, shows, people",
                    modifier = Modifier.weight(1f).focusRequester(focus),
                    ime = ImeAction.Search, onIme = { keyboard?.hide() },
                    leading = AppIcons.SearchLine,
                    trailing = { if (q.isNotEmpty()) IconTap(AppIcons.X, "Clear", iconSize = 17.dp) { q = "" } },
                )
                Text(
                    "Cancel", style = Type.Label.copy(color = Muted, fontWeight = FontWeight.Medium),
                    modifier = Modifier.tap(onClick = onClose).padding(horizontal = 12.dp, vertical = 12.dp),
                )
            }
            val r = results
            when {
                q.isBlank() -> EmptyNote("Search your library", "Titles, and the people in them")
                r == null -> Box(Modifier.fillMaxWidth().padding(top = 48.dp), contentAlignment = Alignment.TopCenter) { LoadingRing() }
                r.isEmpty() -> EmptyNote("Nothing matches “$q”")
                else -> LazyVerticalGrid(
                    GridCells.Fixed(3), Modifier.fillMaxSize(),
                    contentPadding = PaddingValues(start = 12.dp, end = 12.dp, bottom = 32.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    items(r, key = { it.id }) {
                        PosterCard(it) {
                            keyboard?.hide()
                            onClose()
                            nav.open(Screen.Detail(if (it.isEpisode) it.showId.ifEmpty { it.id } else it.id))
                        }
                    }
                }
            }
        }
    }
}
