package app.mediacore.phone

import androidx.compose.ui.graphics.Shadow
import androidx.compose.ui.unit.sp
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.layout.heightIn
import androidx.compose.ui.semantics.*
import androidx.compose.foundation.progressSemantics
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import app.mediacore.common.Mode
import app.mediacore.common.Offer
import app.mediacore.common.PlayError
import app.mediacore.common.TrackOption
import app.mediacore.common.clock
import coil3.compose.AsyncImage
import kotlinx.coroutines.Job
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlin.math.abs

/** Two taps this close together on the left/right zones trigger a 10 s skip. */
private const val DoubleTapMs = 240L
/** Further taps within this window keep adding 10 s without waiting for a second double-tap. */
private const val SkipRunMs = 750L

@Composable
fun PlayerOverlay(st: PlayerState, a: PlayerActions, onChrome: (Boolean) -> Unit) {
    val chrome = st.mode != Mode.Hidden
    val full = st.mode == Mode.Full && st.sheet == null && !st.inPip
    LaunchedEffect(full) { onChrome(full) }
    if (st.inPip) return

    Box(Modifier.fillMaxSize()) {
        // Video surface gesture layer (behind controls so buttons & seekbar always win immediately).
        Box(Modifier.fillMaxSize().videoSurfaceGestures(st, a))

        // Initial artwork while opening before the first video frame renders.
        AnimatedVisibility(!st.firstFrame && st.error == null, enter = fadeIn(tween(0)), exit = fadeOut(tween(Motion.FadeOutMs))) {
            Box(Modifier.fillMaxSize().background(Base)) {
                st.cover?.let { AsyncImage(it, null, Modifier.fillMaxSize(), contentScale = ContentScale.Crop) }
                Box(Modifier.fillMaxSize().background(Base.copy(alpha = 0.6f)))
                LoadingRing(Modifier.align(Alignment.Center))
            }
        }

        // With the controls up, Play turns instead, and the note stands under the title.
        QuietLoading(st.firstFrame && st.buffering && st.error == null && st.mode != Mode.Scrub, chrome, st.stallNote, Modifier.align(Alignment.Center), a)

        SeekFeedback(st)

        AnimatedVisibility(chrome, enter = fadeIn(tween(Motion.FadeInMs)), exit = fadeOut(tween(Motion.FadeOutMs))) {
            Controls(st, a)
        }

        // Skip Intro / Up Next floating card.
        val offer = st.offer
        if (offer != null && st.sheet == null && st.error == null && st.mode != Mode.Scrub) {
            Box(Modifier.align(Alignment.BottomEnd).safeDrawingPadding().padding(end = 20.dp, bottom = if (full) 142.dp else 20.dp)) {
                if (offer.next) NextCard(offer, ((st.nextLeft + 999) / 1000).toInt(), a::takeOffer)
                else Box(
                    Modifier.height(40.dp).clip(RoundedCornerShape(999.dp)).background(Ink).tap(onClick = a::takeOffer).padding(horizontal = 18.dp),
                    contentAlignment = Alignment.Center,
                ) { Text(offer.title, style = Type.Label, color = Base) }
            }
        }

        st.error?.let { ErrorCard(it, a) }
    }
}

/**
 * Clean YouTube-style tap gestures on the video surface only:
 * - Single tap toggles controls (instant in the center zone; brief double-tap window on left/right).
 * - Double tap on left (<38%) or right (>62%) skips -10s / +10s; follow-up taps keep adding 10s.
 * - Ignores drags so accidental swipes never hijack playback.
 */
private fun Modifier.videoSurfaceGestures(st: PlayerState, a: PlayerActions): Modifier = pointerInput(Unit) {
    var lastTap = 0L
    var lastSide = 0
    var lastSkip = 0L
    var single: Job? = null
    coroutineScope {
        val scope = this
        awaitEachGesture {
            val down = awaitFirstDown(requireUnconsumed = true)
            val slop = viewConfiguration.touchSlop
            var moved = false
            var upPos = down.position
            while (true) {
                val change = awaitPointerEvent().changes.firstOrNull { it.id == down.id } ?: break
                upPos = change.position
                if (abs(upPos.x - down.position.x) > slop || abs(upPos.y - down.position.y) > slop) {
                    moved = true
                }
                if (!change.pressed) {
                    if (!moved && st.error == null) {
                        change.consume()
                        val now = System.currentTimeMillis()
                        val frac = if (size.width > 0) upPos.x / size.width.toFloat() else 0.5f
                        val side = when {
                            frac < 0.38f -> -1
                            frac > 0.62f -> 1
                            else -> 0
                        }
                        when {
                            st.sheet != null -> a.closeSheet()
                            side != 0 && side == lastSide && now - lastSkip < SkipRunMs -> {
                                single?.cancel()
                                a.skip(side)
                                lastSkip = now
                            }
                            side != 0 && single?.isActive == true && side == lastSide && now - lastTap < DoubleTapMs -> {
                                single?.cancel()
                                a.skip(side)
                                lastSkip = now
                            }
                            side == 0 -> {
                                single?.cancel()
                                a.tapped()
                            }
                            else -> {
                                single?.cancel()
                                single = scope.launch {
                                    delay(DoubleTapMs)
                                    a.tapped()
                                }
                            }
                        }
                        lastTap = now
                        lastSide = side
                    }
                    return@awaitEachGesture
                }
            }
        }
    }
}

/** Keep the last number stable during the exit fade, including a burst of taps. */
@Composable
private fun BoxScope.SeekFeedback(st: PlayerState) {
    val last = remember { intArrayOf(0) }
    if (st.skipped != 0) last[0] = st.skipped
    val forward = last[0] > 0
    AnimatedVisibility(
        visible = st.skipped != 0 && st.sheet == null,
        modifier = Modifier.align(if (forward) Alignment.CenterEnd else Alignment.CenterStart)
            .fillMaxHeight().fillMaxWidth(.42f),
        enter = fadeIn(tween(100)), exit = fadeOut(tween(230)),
    ) {
        val dark = Color.Black.copy(alpha = .33f)
        val shade = if (forward) Brush.horizontalGradient(listOf(Color.Transparent, dark))
            else Brush.horizontalGradient(listOf(dark, Color.Transparent))
        Column(Modifier.fillMaxSize().background(shade), verticalArrangement = Arrangement.Center, horizontalAlignment = Alignment.CenterHorizontally) {
            val shadow = Shadow(Color.Black.copy(alpha = .7f), Offset(0f, 2f), 8f)
            Text((if (forward) "+" else "−") + abs(last[0]) + "s", style = Type.Display.figures().copy(shadow = shadow))
            if (st.mode == Mode.Hidden) Text(clock(st.scrub ?: st.pos), style = Type.Small.figures().copy(shadow = shadow))
        }
    }
}

/** Shows only if buffering lasts past a brief beat. [chrome]: the controls show it themselves. */
@Composable
private fun QuietLoading(on: Boolean, chrome: Boolean, note: String?, modifier: Modifier, a: PlayerActions) {
    var show by remember { mutableStateOf(false) }
    LaunchedEffect(on) {
        show = false
        if (on) { delay(500); show = true }
    }
    SideEffect { a.loadingVisible(on && show, note != null) }
    if (on && show && !chrome) Column(modifier, horizontalAlignment = Alignment.CenterHorizontally) {
        LoadingRing(size = 34.dp)
        if (note != null) Text(note, style = Type.Small, textAlign = TextAlign.Center, modifier = Modifier.padding(top = 14.dp, start = 32.dp, end = 32.dp))
    }
}

@Composable
private fun Controls(st: PlayerState, a: PlayerActions) {
    val dragging = st.mode == Mode.Scrub
    val sheet = st.sheet
    val left = rememberPhonePrefs().leftPlay
    fun choose(kind: Sheet) {
        if (sheet == kind) a.closeSheet() else a.openSheet(kind)
    }
    Box(Modifier.fillMaxSize()) {
        val shade = if (sheet == null) Brush.verticalGradient(
            0f to Color.Black.copy(alpha = .52f), .28f to Color.Transparent,
            .52f to Color.Transparent, 1f to Color.Black.copy(alpha = .85f),
        ) else Brush.horizontalGradient(
            .25f to Color.Transparent, .64f to Color.Black.copy(alpha = .8f), 1f to Color.Black.copy(alpha = .96f),
        )
        Box(Modifier.fillMaxSize().background(shade))
        if (dragging) ScrubPreview(st)
        if (!dragging) Row(
            Modifier.align(Alignment.TopCenter).fillMaxWidth().safeDrawingPadding().padding(horizontal = 18.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            IconButton(AppIcons.BackLine, "Back", onClick = { if (sheet != null) a.closeSheet() else a.close() })
            Spacer(Modifier.weight(1f))
            if (st.episodes.size > 1) IconButton(AppIcons.Episodes, "Episodes", active = sheet == Sheet.Episodes) { choose(Sheet.Episodes) }
            if (st.copies.size > 1) IconButton(AppIcons.Quality, "Quality", active = sheet == Sheet.Quality) { choose(Sheet.Quality) }
            IconButton(AppIcons.Audio, "Audio", active = sheet == Sheet.Audio) { choose(Sheet.Audio) }
            IconButton(AppIcons.Subtitles, "Subtitles", active = sheet == Sheet.Subtitles || (sheet == null && st.subsActive)) { choose(Sheet.Subtitles) }
            IconButton(if (st.zoomed) AppIcons.AspectFit else AppIcons.AspectFill, if (st.zoomed) "Fit picture" else "Fill screen") {
                if (sheet != null) a.closeSheet()
                a.toggleZoom()
            }
        }
        when (sheet) {
            Sheet.Quality -> Panel("Quality", st.copies, a)
            Sheet.Audio -> Panel("Audio", st.audio, a)
            Sheet.Subtitles -> Panel("Subtitles", st.text, a)
            Sheet.Episodes -> Panel("Episodes", st.episodes, a)
            null -> Column(
                Modifier.align(Alignment.BottomCenter).safeDrawingPadding().padding(horizontal = 24.dp, vertical = 14.dp),
            ) {
                if (!dragging) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text(st.title, style = Type.PlayerTitle.copy(fontSize = 27.sp, lineHeight = 31.sp),
                            modifier = Modifier.weight(1f, fill = false), maxLines = 1, overflow = TextOverflow.Ellipsis)
                        if (st.firstFrame) QualityBadge(st.resolution)
                    }
                    if (st.episodes.size > 1 && st.sub.isNotEmpty()) {
                        Text(st.sub, style = Type.Small, maxLines = 1, overflow = TextOverflow.Ellipsis)
                    }
                    (st.stallNote ?: st.outage)?.let { Text(it, style = Type.Small, maxLines = 2) }
                }
                Row(Modifier.fillMaxWidth().padding(top = 5.dp), horizontalArrangement = Arrangement.spacedBy(14.dp), verticalAlignment = Alignment.CenterVertically) {
                    if (left) ThumbPlay(st, a, dragging)
                    val time = st.scrub ?: st.pos
                    Text(clock(time), style = Type.Small.figures(), maxLines = 1)
                    Box(Modifier.weight(1f)) { Seekbar(st, a) }
                    Text("−" + clock((st.dur - time).coerceAtLeast(0L)), style = Type.Small.figures(), maxLines = 1)
                    if (!left) ThumbPlay(st, a, dragging)
                }
            }
        }
    }
}

@Composable
private fun ThumbPlay(st: PlayerState, a: PlayerActions, dragging: Boolean) {
    Box(Modifier.size(54.dp).graphicsLayer { alpha = if (dragging) 0f else 1f }
        .clip(CircleShape).background(Ink).tap(!dragging, a::togglePlay), contentAlignment = Alignment.Center) {
        if (st.buffering && st.firstFrame) {
            androidx.compose.material3.CircularProgressIndicator(Modifier.size(23.dp), color = Base, strokeWidth = 2.dp)
        } else {
            Icon(if (st.playing) AppIcons.PauseLine else AppIcons.PlayFill, if (st.playing) "Pause" else "Play", Modifier.size(27.dp), tint = Base)
        }
    }
}

@Composable
private fun IconButton(
    icon: ImageVector,
    label: String,
    sizeDp: Int = 48,
    iconDp: Int = 22,
    active: Boolean = false,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    Box(
        Modifier.size(sizeDp.dp).clip(CircleShape).tap(enabled, onClick),
        contentAlignment = Alignment.Center,
    ) {
        Icon(icon, label, tint = Ink, modifier = Modifier.size(iconDp.dp))
        if (active) {
            Box(
                Modifier
                    .align(Alignment.BottomCenter)
                    .padding(bottom = 5.dp)
                    .width(14.dp)
                    .height(2.5.dp)
                    .clip(CircleShape)
                    .background(Ink),
            )
        }
    }
}

/**
 * Full-width YouTube-style scrubbable seekbar: generous vertical touch target,
 * crisp played track + buffered track + draggable thumb that grows while scrubbing.
 */
@Composable
private fun Seekbar(st: PlayerState, a: PlayerActions) {
    val scrubbing = st.mode == Mode.Scrub
    val trackHeight by animateDpAsState(if (scrubbing) 6.dp else 3.5.dp, tween(120), label = "track")
    val thumbRadius by animateDpAsState(if (scrubbing) 10.dp else 7.dp, tween(120), label = "thumb")

    Canvas(
        Modifier
            .fillMaxWidth()
            .height(48.dp)
            .progressSemantics(((st.scrub ?: st.pos).toFloat() / st.dur.coerceAtLeast(1L)).coerceIn(0f, 1f))
            .semantics {
                contentDescription = "Playback position"
                setProgress { value ->
                    if (st.dur <= 0) false else {
                        a.scrubStart()
                        a.scrubMove((value.coerceIn(0f, 1f) * st.dur).toLong())
                        a.scrubEnd()
                        true
                    }
                }
            }
            .pointerInput(Unit) {
                awaitEachGesture {
                    val down = awaitFirstDown(requireUnconsumed = false)
                    down.consume()
                    if (st.dur <= 0) return@awaitEachGesture
                    a.scrubStart()
                    var landed = false
                    try {
                        a.scrubMove(((down.position.x / size.width).coerceIn(0f, 1f) * st.dur).toLong())
                        while (true) {
                            val change = awaitPointerEvent().changes.firstOrNull { it.id == down.id } ?: break
                            if (!change.pressed) break
                            change.consume()
                            a.scrubMove(((change.position.x / size.width).coerceIn(0f, 1f) * st.dur).toLong())
                        }
                        landed = true
                        a.scrubEnd()
                    } finally {
                        // The gesture was cancelled (the bar left the screen): nothing lands.
                        if (!landed) a.scrubCancel()
                    }
                }
            },
    ) {
        val dur = st.dur.coerceAtLeast(1).toFloat()
        val at = ((st.scrub ?: st.pos) / dur * size.width).coerceIn(0f, size.width)
        val buf = (st.buffered / dur * size.width).coerceIn(0f, size.width)
        val px = trackHeight.toPx()
        val r = CornerRadius(px / 2f, px / 2f)
        val y = (size.height - px) / 2f
        drawRoundRect(Color.White.copy(alpha = 0.26f), Offset(0f, y), Size(size.width, px), r)
        if (buf > 0f) drawRoundRect(Color.White.copy(alpha = 0.42f), Offset(0f, y), Size(buf, px), r)
        if (at > 0f) drawRoundRect(Ink, Offset(0f, y), Size(at, px), r)
        val tr = thumbRadius.toPx()
        drawCircle(Ink, radius = tr, center = Offset(at.coerceIn(tr, (size.width - tr).coerceAtLeast(tr)), size.height / 2f))
    }
}

/** Floating 16:9 thumbnail + timestamp above the scrub position while dragging the seekbar. */
@Composable
private fun BoxScope.ScrubPreview(st: PlayerState) {
    val store = st.thumbs
    val frac = if (st.dur > 0) ((st.scrub ?: st.pos).toFloat() / st.dur.toFloat()).coerceIn(0f, 1f) else 0f
    // the time a release lands on: the picture's own keyframe (MCT2), as scrubEnd picks it; else the dragged time
    val landsAt = st.scrub?.let { store?.landing(it)?.coerceIn(0, maxOf(0, st.dur - 1000)) } ?: st.scrub ?: st.pos

    BoxWithConstraints(
        Modifier
            .align(Alignment.BottomStart)
            .safeDrawingPadding()
            .padding(start = 20.dp, end = 20.dp, bottom = 92.dp)
            .fillMaxWidth(),
    ) {
        val boxW = 180.dp
        val x = (maxWidth * frac - boxW / 2).coerceIn(0.dp, (maxWidth - boxW).coerceAtLeast(0.dp))
        Column(
            Modifier.padding(start = x).width(boxW),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            val at = st.scrub ?: st.pos
            // Where pictures are still being made, one from nearby shows while the finger moves.
            // Once it rests, the film itself shows the place.
            var moving by remember { mutableStateOf(true) }
            LaunchedEffect(at) { moving = true; delay(600); moving = false }
            val picture = if (store?.covers(at) != false || !moving) store?.at(at) else store?.near(at)
            if (picture != null) {
                Box(
                    Modifier
                        .fillMaxWidth()
                        .aspectRatio(16f / 9f)
                        .clip(CardShape)
                        .background(Raised)
                        .border(1.5.dp, Ink, CardShape),
                ) {
                    Image(picture, null, Modifier.fillMaxSize(), contentScale = ContentScale.Crop)
                }
            }
            Text(
                clock(landsAt),
                style = Type.Label.figures(),
                color = Ink,
                modifier = Modifier
                    .padding(top = 6.dp)
                    .clip(RoundedCornerShape(6.dp))
                    .background(Color.Black.copy(alpha = 0.72f))
                    .padding(horizontal = 8.dp, vertical = 3.dp),
            )
        }
    }
}

// ---------- panels, offers, errors ----------

/** Clean side drawer for Quality, Audio, Subtitles, and Episodes. */
@Composable
private fun BoxScope.Panel(title: String, options: List<TrackOption>, a: PlayerActions) {
    val selected = options.indexOfFirst { it.selected }.coerceAtLeast(0)
    val list = rememberLazyListState()
    LaunchedEffect(title, selected, options.size) {
        if (options.isNotEmpty()) list.scrollToItem((selected - 1).coerceAtLeast(0))
    }
    Column(Modifier.align(Alignment.TopEnd).safeDrawingPadding().padding(top = 70.dp, end = 28.dp, bottom = 12.dp)
        .width(if (title == "Episodes") 316.dp else 252.dp)) {
        Text(title, style = Type.Section, modifier = Modifier.padding(bottom = 8.dp))
        if (options.isEmpty()) Text("None in this file", style = Type.Body)
        LazyColumn(state = list) {
            items(options) { o ->
                Box(Modifier.fillMaxWidth().height(1.dp).background(Rim))
                Row(Modifier.fillMaxWidth().heightIn(min = if (o.image != null) 58.dp else ButtonHeight)
                    .tap { a.closeSheet(); o.pick() }.padding(vertical = 6.dp),
                    horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                    if (o.image != null) AsyncImage(o.image, null, Modifier.width(66.dp).aspectRatio(16f/9f).clip(CardShape), contentScale = ContentScale.Crop)
                    Column(Modifier.weight(1f)) {
                        Text(o.title, style = if (o.selected) Type.Heading else Type.Row, maxLines = 2, overflow = TextOverflow.Ellipsis)
                        if (o.detail.isNotEmpty()) Text(o.detail, style = Type.Meta, color = Ink.copy(alpha = .8f))
                    }
                    if (o.selected) Icon(AppIcons.CheckLine, "Selected", tint = Ink, modifier = Modifier.size(19.dp))
                }
            }
        }
    }
}

@Composable
private fun NextCard(o: Offer, countdown: Int, onClick: () -> Unit) {
    Row(
        Modifier.width(300.dp).clip(CardShape).background(Raised).border(0.75.dp, Rim, CardShape).tap(onClick = onClick).padding(8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(Modifier.width(112.dp).aspectRatio(16f / 9f).clip(CardShape).background(Overlay)) {
            o.still?.let { AsyncImage(it, null, Modifier.fillMaxSize(), contentScale = ContentScale.Crop) }
        }
        Column(Modifier.padding(start = 12.dp)) {
            Text(o.title, style = Type.Label, maxLines = 2, overflow = TextOverflow.Ellipsis)
            Text(if (countdown > 0) "Next in $countdown s" else "Next", style = Type.Meta.figures(), color = Muted, modifier = Modifier.padding(top = 4.dp))
        }
    }
}

@Composable
fun ErrorCard(e: PlayError, a: PlayerActions) {
    Box(Modifier.fillMaxSize().background(Base.copy(alpha = 0.8f)), contentAlignment = Alignment.Center) {
        Column(Modifier.widthIn(max = 460.dp).clip(CardShape).background(Raised).padding(24.dp)) {
            Text(e.title, style = Type.Title)
            Text(e.message, style = Type.Body, color = Muted, modifier = Modifier.padding(top = 8.dp))
            if (e.detail.isNotEmpty()) Text(e.detail, style = Type.Caption, color = Muted, maxLines = 3, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 8.dp))
            Row(Modifier.padding(top = 24.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                WordButton("Try again", a::retry)
                WordButton("Close", a::close)
            }
        }
    }
}
