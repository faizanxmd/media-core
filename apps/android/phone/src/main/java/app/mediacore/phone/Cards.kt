package app.mediacore.phone

import app.mediacore.common.Brand
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.foundation.layout.heightIn
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import app.mediacore.common.Item
import app.mediacore.common.hm
import coil3.compose.AsyncImage

/** Reserve the same space during decoding. An absent or failed logo leaves a readable title. */
@Composable
fun TitleArtwork(logo: String?, name: String, compact: Boolean) {
    var ready by remember(logo) { mutableStateOf(false) }
    var expanded by remember(name) { mutableStateOf(false) }
    val height = if (compact) 40.dp else 84.dp
    val alignment = if (compact) Alignment.CenterStart else Alignment.BottomStart
    Box(Modifier.fillMaxWidth().heightIn(min = height), contentAlignment = alignment) {
        if (logo != null) {
            AsyncImage(
                model = logo, contentDescription = if (ready) name else null,
                modifier = Modifier.fillMaxWidth(if (compact) 1f else .8f).height(height),
                contentScale = ContentScale.Fit, alignment = alignment,
                onSuccess = { ready = true }, onError = { ready = false },
            )
        }
        if (!ready) {
            Text(name, style = if (compact) Type.ResumeTitle else Type.CompactTitle,
                maxLines = when { compact -> 2; expanded -> Int.MAX_VALUE; else -> 3 },
                overflow = TextOverflow.Ellipsis,
                modifier = if (compact) Modifier else Modifier.tap { expanded = !expanded })
        }
    }
}

/** A hairline of progress on a picture's bottom edge: faint track, accent fill. */
@Composable
fun BoxScope.CardProgress(f: Float) {
    if (f <= 0f) return
    Box(Modifier.align(Alignment.BottomStart).fillMaxWidth().height(2.dp).background(Color.White.copy(alpha = 0.22f))) {
        Box(Modifier.fillMaxWidth(f).height(2.dp).background(Brand.accent.ink))
    }
}

/** A picture with no border: the art is the card. Its name only when there's no picture. */
@Composable
fun Art(url: String?, name: String, modifier: Modifier = Modifier, shape: Shape = CardShape, content: @Composable BoxScope.() -> Unit = {}) {
    Box(modifier.clip(shape).background(Raised)) {
        if (url != null) AsyncImage(url, name, Modifier.fillMaxSize(), contentScale = ContentScale.Crop)
        else Text(name, style = Type.Meta.copy(color = Muted), maxLines = 3, overflow = TextOverflow.Ellipsis, modifier = Modifier.align(Alignment.BottomStart).padding(8.dp))
        content()
    }
}

/** On This Phone: a small poster with its name. */
@Composable
fun PhoneCard(item: Item, modifier: Modifier = Modifier, onClick: () -> Unit) {
    Column(modifier.width(104.dp).tap(onClick = onClick)) {
        Art(item.poster, item.showTitle, Modifier.fillMaxWidth().aspectRatio(2f / 3f))
        Text(
            if (item.isEpisode) "${item.showTitle} · ${item.code}" else item.displayTitle,
            style = Type.Small, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 8.dp),
        )
    }
}

/** "1h 5m left" when there's something to resume, else null. */
fun timeLeft(item: Item?): String? = item?.left?.let { "${hm(it)} left" }

/** A row's title. */
@Composable
fun SectionTitle(text: String, modifier: Modifier = Modifier) {
    Text(text, style = Type.Section, modifier = modifier.padding(start = Side, end = Side, top = 34.dp, bottom = 14.dp))
}
