package app.mediacore.phone

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.interaction.MutableInteractionSource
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
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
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
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import app.mediacore.core.ThumbStore
import app.mediacore.core.clock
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

/**
 * Toned-down YouTube mobile player experience:
 * - Single tap on the video toggles the controls overlay (center play/pause + 10s skip,
 *   clean top bar with title & track actions, bottom time + full-width scrubbable seekbar).
 * - Double tap left or right side of the video seeks -10 s / +10 s with a translucent side
 *   feedback overlay, and consecutive taps accumulate.
 * - Controls sit above the video gesture layer so buttons and the seekbar always respond
 *   immediately without gesture conflicts.
 */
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

        // Quiet spinner when buffering with controls hidden.
        QuietLoading(st.firstFrame && st.buffering && st.error == null && !chrome, Modifier.align(Alignment.Center))

        // YouTube-style left/right double-tap skip feedback.
        SkipRipple(st.skipped, st.skipDir)

        // Main controls overlay (top bar, center transport, bottom time + seekbar).
        AnimatedVisibility(chrome, enter = fadeIn(tween(Motion.FadeInMs)), exit = fadeOut(tween(Motion.FadeOutMs))) {
            Controls(st, a)
        }

        // Skip Intro / Up Next floating card.
        val offer = st.offer
        if (offer != null && st.sheet == null && st.error == null && st.mode != Mode.Scrub) {
            Box(Modifier.align(Alignment.BottomEnd).safeDrawingPadding().padding(end = 20.dp, bottom = if (full) 96.dp else 20.dp)) {
                if (offer.kind == "next") NextCard(offer, st.countdown, a::takeOffer)
                else Box(
                    Modifier.height(40.dp).clip(RoundedCornerShape(999.dp)).background(Ink).tap(onClick = a::takeOffer).padding(horizontal = 18.dp),
                    contentAlignment = Alignment.Center,
                ) { Text(offer.title, style = Type.Label, color = Base) }
            }
        }

        // Track / Episode sheet scrim + side panel.
        if (st.sheet != null) {
            Box(
                Modifier.fillMaxSize()
                    .background(Color.Black.copy(alpha = 0.45f))
                    .clickable(remember { MutableInteractionSource() }, null) { a.closeSheet() },
            )
        }
        when (st.sheet) {
            Sheet.Audio -> Panel("Audio", st.audio, a)
            Sheet.Subtitles -> Panel("Subtitles", st.text, a)
            Sheet.Episodes -> Panel("Episodes", st.episodes, a)
            null -> {}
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

/** YouTube-style translucent side feedback when skipping -10s / +10s. */
@Composable
private fun BoxScope.SkipRipple(seconds: Int, dir: Int) {
    val lastSec = remember { intArrayOf(0) }
    val lastDir = remember { intArrayOf(1) }
    if (seconds != 0) lastSec[0] = abs(seconds)
    if (dir != 0) lastDir[0] = dir
    val forward = lastDir[0] > 0

    AnimatedVisibility(
        visible = seconds != 0,
        modifier = Modifier
            .align(if (forward) Alignment.CenterEnd else Alignment.CenterStart)
            .fillMaxHeight()
            .fillMaxWidth(0.36f),
        enter = fadeIn(tween(120)),
        exit = fadeOut(tween(220)),
    ) {
        Box(
            Modifier
                .fillMaxSize()
                .clip(
                    RoundedCornerShape(
                        topStart = if (forward) 999.dp else 0.dp,
                        bottomStart = if (forward) 999.dp else 0.dp,
                        topEnd = if (forward) 0.dp else 999.dp,
                        bottomEnd = if (forward) 0.dp else 999.dp,
                    ),
                )
                .background(Color.White.copy(alpha = 0.14f)),
            contentAlignment = Alignment.Center,
        ) {
            Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Icon(
                    if (forward) AppIcons.SkipAhead else AppIcons.SkipBack,
                    contentDescription = null,
                    tint = Ink,
                    modifier = Modifier.size(30.dp),
                )
                Text("${lastSec[0]} seconds", style = Type.Label.figures(), color = Ink)
            }
        }
    }
}

/** Shows only if buffering lasts past a brief beat. */
@Composable
private fun QuietLoading(on: Boolean, modifier: Modifier) {
    var show by remember { mutableStateOf(false) }
    LaunchedEffect(on) {
        show = false
        if (on) { delay(500); show = true }
    }
    if (on && show) LoadingRing(modifier, size = 34.dp)
}

// ---------- YouTube-style controls overlay ----------

@Composable
private fun Controls(st: PlayerState, a: PlayerActions) {
    val scrubbing = st.mode == Mode.Scrub
    val chromeAlpha by animateFloatAsState(if (scrubbing) 0f else 1f, tween(Motion.FadeInMs), label = "chrome")

    Box(Modifier.fillMaxSize()) {
        // Soft scrim behind controls (fades lightly while scrubbing so the video / preview stays clear).
        Box(
            Modifier.fillMaxSize()
                .graphicsLayer { alpha = if (scrubbing) 0.35f else 1f }
                .background(
                    Brush.verticalGradient(
                        0f to Color.Black.copy(alpha = 0.62f),
                        0.28f to Color.Black.copy(alpha = 0.36f),
                        0.70f to Color.Black.copy(alpha = 0.36f),
                        1f to Color.Black.copy(alpha = 0.78f),
                    ),
                ),
        )

        // Thumbnail preview above the seekbar while scrubbing.
        if (scrubbing) ScrubPreview(st)

        // Top bar: Back, Title/Subtitle, and compact track actions (Episodes, CC, Audio).
        Row(
            Modifier
                .align(Alignment.TopStart)
                .safeDrawingPadding()
                .fillMaxWidth()
                .padding(horizontal = 12.dp, vertical = 10.dp)
                .graphicsLayer { alpha = chromeAlpha },
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            IconButton(AppIcons.Back, "Back", enabled = !scrubbing, onClick = a::close)
            Column(Modifier.weight(1f).padding(horizontal = 4.dp)) {
                Text(st.title, style = Type.Heading, color = Ink, maxLines = 1, overflow = TextOverflow.Ellipsis)
                if (st.sub.isNotEmpty()) {
                    Text(st.sub, style = Type.Meta, color = Ink.copy(alpha = 0.72f), maxLines = 1, overflow = TextOverflow.Ellipsis)
                }
            }
            if (st.episodes.size > 1) {
                IconButton(AppIcons.Episodes, "Episodes", enabled = !scrubbing) { a.openSheet(Sheet.Episodes) }
            }
            IconButton(
                AppIcons.Subtitles,
                "Subtitles",
                active = st.subsActive,
                enabled = !scrubbing,
            ) { a.openSheet(Sheet.Subtitles) }
            IconButton(AppIcons.Audio, "Audio", enabled = !scrubbing) { a.openSheet(Sheet.Audio) }
        }

        // Center YouTube-style transport: -10s, Play/Pause, +10s.
        Row(
            Modifier
                .align(Alignment.Center)
                .graphicsLayer { alpha = chromeAlpha },
            horizontalArrangement = Arrangement.spacedBy(44.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            TransportCircle(AppIcons.Skip10Back, "Back 10 seconds", sizeDp = 52, iconDp = 26, enabled = !scrubbing) { a.skip(-1) }
            if (st.buffering && st.firstFrame) {
                Box(
                    Modifier.size(68.dp).clip(CircleShape).background(Color.Black.copy(alpha = 0.52f)),
                    contentAlignment = Alignment.Center,
                ) {
                    LoadingRing(size = 30.dp)
                }
            } else {
                TransportCircle(
                    if (st.playing) AppIcons.Pause else AppIcons.Play,
                    if (st.playing) "Pause" else "Play",
                    sizeDp = 68,
                    iconDp = 34,
                    bgAlpha = 0.56f,
                    enabled = !scrubbing,
                    onClick = a::togglePlay,
                )
            }
            TransportCircle(AppIcons.Skip10Forward, "Forward 10 seconds", sizeDp = 52, iconDp = 26, enabled = !scrubbing) { a.skip(1) }
        }

        // Bottom bar: Time + Next/Aspect row above a full-width scrubbable Seekbar.
        Column(
            Modifier
                .align(Alignment.BottomCenter)
                .safeDrawingPadding()
                .fillMaxWidth()
                .padding(horizontal = 20.dp)
                .padding(bottom = 10.dp),
        ) {
            Row(
                Modifier.fillMaxWidth().height(40.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                TimeReadout(st)
                Spacer(Modifier.weight(1f))
                if (st.hasNext && !scrubbing) {
                    Row(
                        Modifier
                            .height(32.dp)
                            .clip(RoundedCornerShape(999.dp))
                            .background(Color.White.copy(alpha = 0.18f))
                            .tap(onClick = a::next)
                            .padding(horizontal = 12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Text("Next", style = Type.Small, color = Ink)
                        Icon(AppIcons.SkipNext, null, tint = Ink, modifier = Modifier.size(15.dp))
                    }
                }
                if (!scrubbing) {
                    IconButton(
                        if (st.zoomed) AppIcons.AspectFit else AppIcons.AspectFill,
                        if (st.zoomed) "Fit screen" else "Fill screen",
                        sizeDp = 40,
                        iconDp = 21,
                        onClick = a::toggleZoom,
                    )
                }
            }
            Seekbar(st, a)
        }
    }
}

@Composable
private fun TransportCircle(
    icon: ImageVector,
    label: String,
    sizeDp: Int,
    iconDp: Int,
    bgAlpha: Float = 0.42f,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    Box(
        Modifier
            .size(sizeDp.dp)
            .clip(CircleShape)
            .background(Color.Black.copy(alpha = bgAlpha))
            .tap(enabled, onClick),
        contentAlignment = Alignment.Center,
    ) {
        Icon(icon, label, tint = Ink, modifier = Modifier.size(iconDp.dp))
    }
}

@Composable
private fun IconButton(
    icon: ImageVector,
    label: String,
    sizeDp: Int = 44,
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

/** "12:34 / 1:42:10": current time bright, total duration softer. */
@Composable
private fun TimeReadout(st: PlayerState) {
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(clock(st.scrub ?: st.pos), style = Type.Small.figures(), color = Ink)
        Text("/ ${clock(st.dur)}", style = Type.Small.figures(), color = Ink.copy(alpha = 0.65f))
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
            .height(34.dp)
            .pointerInput(Unit) {
                awaitEachGesture {
                    val down = awaitFirstDown(requireUnconsumed = false)
                    down.consume()
                    if (st.dur <= 0) return@awaitEachGesture
                    a.scrubStart()
                    a.scrubMove(((down.position.x / size.width).coerceIn(0f, 1f) * st.dur).toLong())
                    while (true) {
                        val change = awaitPointerEvent().changes.firstOrNull { it.id == down.id } ?: break
                        if (!change.pressed) break
                        change.consume()
                        a.scrubMove(((change.position.x / size.width).coerceIn(0f, 1f) * st.dur).toLong())
                    }
                    a.scrubEnd()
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
    val stepMs = store?.stepMs?.coerceAtLeast(1000L) ?: 10_000L
    val step by remember(stepMs) { derivedStateOf { (st.scrub ?: st.pos) / stepMs } }
    val frac = if (st.dur > 0) ((st.scrub ?: st.pos).toFloat() / st.dur.toFloat()).coerceIn(0f, 1f) else 0f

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
            if (store != null && store.ready) {
                Box(
                    Modifier
                        .fillMaxWidth()
                        .aspectRatio(16f / 9f)
                        .clip(CardShape)
                        .background(Raised)
                        .border(1.5.dp, Ink, CardShape),
                ) {
                    ThumbPicture(store, step * stepMs)
                }
            }
            Text(
                clock(st.scrub ?: st.pos),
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

/** A scrub picture; the previous one stays up until this one is read, so nothing flashes empty. */
@Composable
private fun ThumbPicture(store: ThumbStore, ms: Long) {
    val last = remember { arrayOfNulls<ImageBitmap>(1) }
    store.at(ms)?.let { last[0] = it }
    last[0]?.let { Image(it, null, Modifier.fillMaxSize(), contentScale = ContentScale.Crop) }
}

// ---------- panels, offers, errors ----------

/** Clean side drawer for Audio, Subtitles, and Episodes. */
@Composable
private fun BoxScope.Panel(title: String, options: List<TrackOption>, a: PlayerActions) {
    Column(
        Modifier
            .align(Alignment.CenterEnd)
            .width(340.dp)
            .fillMaxHeight()
            .background(Raised)
            .clickable(remember { MutableInteractionSource() }, null) {}
            .safeDrawingPadding()
            .padding(horizontal = 10.dp, vertical = 12.dp),
    ) {
        Row(
            Modifier.fillMaxWidth().padding(start = 8.dp, bottom = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(title, style = Type.Heading, color = Ink, modifier = Modifier.weight(1f))
            IconButton(AppIcons.Close, "Close", sizeDp = 36, iconDp = 18, onClick = a::closeSheet)
        }
        Column(Modifier.weight(1f).verticalScroll(rememberScrollState())) {
            if (options.isEmpty()) {
                Text("None in this file", style = Type.Body, color = Muted, modifier = Modifier.padding(8.dp))
            }
            options.forEach { o ->
                Row(
                    Modifier
                        .fillMaxWidth()
                        .heightForOption(o)
                        .clip(CardShape)
                        .tap { o.pick(); a.closeSheet() }
                        .padding(horizontal = 8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Box(Modifier.width(28.dp)) {
                        if (o.selected) Icon(AppIcons.Check, null, tint = Ink, modifier = Modifier.size(20.dp))
                    }
                    if (o.image != null) {
                        Box(Modifier.padding(end = 12.dp).width(96.dp).aspectRatio(16f / 9f).clip(CardShape).background(Overlay)) {
                            AsyncImage(o.image, null, Modifier.fillMaxSize(), contentScale = ContentScale.Crop)
                        }
                    }
                    Text(o.title, style = Type.Label, maxLines = 2, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f, fill = false))
                    if (o.detail.isNotEmpty()) {
                        Spacer(Modifier.weight(1f))
                        Text(o.detail, style = Type.Meta, color = Muted, maxLines = 1, modifier = Modifier.padding(start = 8.dp))
                    }
                }
            }
        }
    }
}

private fun Modifier.heightForOption(o: TrackOption): Modifier = height(if (o.image != null) 70.dp else ButtonHeight)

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
