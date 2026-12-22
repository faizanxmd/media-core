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
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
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
import app.mediacore.common.Api
import app.mediacore.common.Item
import kotlinx.coroutines.delay

/** Search over Home: a field at the top, matching posters under it. Back or Cancel returns to where you were. */
@Composable
fun SearchOverlay(nav: Nav, onClose: () -> Unit) {
    BackHandler(onBack = onClose)
    var q by remember { mutableStateOf(nav.query) }
    var results by remember { mutableStateOf<List<Item>?>(null) }
    var failed by remember { mutableStateOf(false) }
    val keyboard = LocalSoftwareKeyboardController.current
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { if (q.isBlank()) runCatching { focus.requestFocus() } }
    LaunchedEffect(q) {
        if (q != nav.query) nav.searchList.requestScrollToItem(0)
        nav.query = q
        failed = false
        if (q.isBlank()) { results = null; return@LaunchedEffect }
        results = null
        delay(250)
        results = runCatching { Api.items("/api/v1/search?q=" + java.net.URLEncoder.encode(q, "UTF-8")) }.getOrElse { error ->
            if (error is kotlinx.coroutines.CancellationException) throw error
            failed = true
            emptyList()
        }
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
                failed -> EmptyNote(Api.unreachable)
                r == null -> Box(Modifier.fillMaxWidth().padding(top = 48.dp), contentAlignment = Alignment.TopCenter) { LoadingRing() }
                r.isEmpty() -> EmptyNote("Nothing matches “$q”")
                else -> LazyColumn(Modifier.fillMaxSize(), state = nav.searchList, contentPadding = PaddingValues(bottom = 32.dp)) {
                    items(r, key = { it.id }) { item ->
                        Row(Modifier.fillMaxWidth().tap {
                            keyboard?.hide()
                            nav.open(Screen.Detail(if (item.isEpisode) item.showId.ifEmpty { item.id } else item.id))
                        }.padding(horizontal = 20.dp, vertical = 7.dp),
                            horizontalArrangement = Arrangement.spacedBy(14.dp), verticalAlignment = Alignment.CenterVertically) {
                            Art(item.poster, item.displayTitle, Modifier.size(48.dp, 72.dp))
                            Column {
                                Text(item.displayTitle, style = Type.Row)
                                val kind = when { item.isShow -> "Series"; item.isEpisode -> "Episode"; else -> "Movie" }
                                Text(listOfNotNull(kind, item.year.takeIf { it > 0 }).joinToString(" · "), style = Type.Sub)
                            }
                        }
                    }
                }
            }
        }
    }
}
