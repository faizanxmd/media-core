package app.mediacore.phone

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
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.layout
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.em
import androidx.compose.ui.unit.sp
import app.mediacore.core.Info
import app.mediacore.core.Item
import app.mediacore.core.hm
import coil3.compose.AsyncImage

/** The picture melts into the page: clear at the top, the ground colour at the bottom, in soft steps. */
val HeroMelt = Brush.verticalGradient(
    0f to Base.copy(alpha = 0.5f), 0.18f to Base.copy(alpha = 0f), 0.34f to Base.copy(alpha = 0f),
    0.48f to Base.copy(alpha = 0.22f), 0.62f to Base.copy(alpha = 0.6f), 0.76f to Base.copy(alpha = 0.86f),
    0.9f to Base.copy(alpha = 0.97f), 1f to Base,
)

/** A full-span grid item that ignores the grid's side padding, so it runs edge to edge. */
fun Modifier.bleed(side: Dp): Modifier = layout { m, c ->
    val extra = (side * 2).roundToPx()
    val w = c.maxWidth + extra
    val p = m.measure(c.copy(minWidth = w, maxWidth = w))
    layout(c.maxWidth, p.height) { p.place(-extra / 2, 0) }
}

/** Big tracked capitals, the way a title card sets them: "DUNE" over a smaller "PART TWO" after a colon. */
@Composable
fun BigTitle(name: String, modifier: Modifier = Modifier, center: Boolean = false, light: Boolean = true) {
    val main = name.substringBefore(": ").uppercase()
    val second = name.substringAfter(": ", "").uppercase()
    val size = when {
        main.length <= 8 -> if (light) 46 else 40
        main.length <= 14 -> if (light) 34 else 32
        else -> 26
    }
    val align = if (center) TextAlign.Center else TextAlign.Start
    Column(modifier) {
        Text(
            main,
            style = TextStyle(
                fontFamily = Inter, color = Color(0xFFFFF8F0), fontSize = size.sp, lineHeight = (size * 1.08).sp,
                fontWeight = if (light) FontWeight.Light else FontWeight.Bold, letterSpacing = if (light) 0.22.em else 0.12.em,
                textAlign = align,
            ),
            maxLines = 3, overflow = TextOverflow.Ellipsis, modifier = Modifier.fillMaxWidth(),
        )
        if (second.isNotEmpty()) Text(
            second,
            style = TextStyle(fontFamily = Inter, color = Ink.copy(alpha = 0.8f), fontSize = 13.sp, fontWeight = FontWeight.SemiBold, letterSpacing = 0.45.em, textAlign = align),
            maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.fillMaxWidth().padding(top = 12.dp),
        )
    }
}

/** A hairline of progress on a picture's bottom edge: faint track, white fill. */
@Composable
fun BoxScope.CardProgress(f: Float) {
    if (f <= 0f) return
    Box(Modifier.align(Alignment.BottomStart).fillMaxWidth().height(2.dp).background(Color.White.copy(alpha = 0.22f))) {
        Box(Modifier.fillMaxWidth(f).height(2.dp).background(Ink))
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

/** A poster carries its own name. */
@Composable
fun PosterCard(item: Item, modifier: Modifier = Modifier, onClick: () -> Unit) {
    Art(item.poster, item.displayTitle, modifier.aspectRatio(2f / 3f).tap(onClick = onClick)) {
        if (!item.watched) CardProgress(item.progress)
    }
}

/** Continue Watching: a 16:9 picture, its progress on the edge, the name and where you are under it. */
@Composable
fun WideCard(item: Item, modifier: Modifier = Modifier, onClick: () -> Unit) {
    Column(modifier.width(256.dp).tap(onClick = onClick)) {
        Art(item.wide, item.showTitle, Modifier.fillMaxWidth().aspectRatio(16f / 9f), ArtShape) { CardProgress(item.progress) }
        Text(item.showTitle, style = Type.Card, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 11.dp))
        Text(whereAt(item), style = Type.Sub.figures(), maxLines = 1, modifier = Modifier.padding(top = 3.dp))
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

/** "S2 · E4" for an episode, else the time left. */
fun whereAt(item: Item): String {
    val left = item.durMs - item.pos
    return when {
        item.isEpisode -> item.code
        item.pos > 0 && left > 0 -> "${hm(left)} left"
        else -> item.displayYear.takeIf { it > 0 }?.toString().orEmpty()
    }
}

/** The time left when there's something to resume, else null. */
fun timeLeft(item: Item?): String? =
    if (item != null && item.pos > 0 && !item.watched && item.durMs > item.pos) "${hm(item.durMs - item.pos)} left" else null

/** A row's title. */
@Composable
fun SectionTitle(text: String, modifier: Modifier = Modifier) {
    Text(text, style = Type.Section, modifier = modifier.padding(start = Side, end = Side, top = 34.dp, bottom = 14.dp))
}

/** "4K · Dolby Vision · DTS-HD MA": only the formats that are a reason to pick it. */
fun formats(i: Info?): List<String> {
    if (i == null) return emptyList()
    val out = mutableListOf<String>()
    if (i.res == "4K") out += "4K"
    when {
        i.hdr.startsWith("Dolby Vision") -> out += "Dolby Vision"
        i.hdr.isNotEmpty() -> out += i.hdr
    }
    val a = i.audio
    when {
        a.contains("Atmos") -> out += "Dolby Atmos"
        a.startsWith("DTS:X") -> out += "DTS:X"
        a.startsWith("DTS-HD MA") -> out += "DTS-HD MA"
        a.startsWith("TrueHD") -> out += "TrueHD"
    }
    return out
}
