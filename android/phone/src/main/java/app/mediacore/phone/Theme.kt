@file:OptIn(ExperimentalTextApi::class)

package app.mediacore.phone

import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.MutableTransitionState
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.slideInVertically
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.Orientation
import androidx.compose.foundation.gestures.draggable
import androidx.compose.foundation.gestures.rememberDraggableState
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.composed
import androidx.compose.ui.draw.clip
import androidx.compose.ui.input.nestedscroll.NestedScrollConnection
import androidx.compose.ui.input.nestedscroll.NestedScrollSource
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.unit.Velocity
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.text.ExperimentalTextApi
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontVariation
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.em
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.launch

// The phone's look: monochrome graphite and white (notes/phone-mockups.html, v4). A value that isn't here doesn't get used.
val Base = Color(0xFF0B0C0F) // every page
val Raised = Color(0xFF13151B) // grouped panels, sheets, empty art
val Overlay = Color(0xFF1C1F27) // round buttons, fields, controls at rest
val Lift = Color(0xFF252933) // the selected segment, quiet buttons on a panel
val Ink = Color(0xFFF2F4F8) // titles, progress, the one white button
val Muted = Color(0xFF9BA1AE) // everything secondary
val Faint = Color(0xFF68707E) // meta lines, labels
val Off = Color(0xFF7E8492) // idle tab icons
val Red = Color(0xFFD96B6B) // destructive, and errors
val Amber = Color(0xFFD9A441) // paused
val Hair = Color.White.copy(alpha = 0.055f) // dividers inside a panel
val Rim = Color.White.copy(alpha = 0.12f) // the floating pill's one border

val CardShape = RoundedCornerShape(10.dp) // posters, stills, small panels
val ArtShape = RoundedCornerShape(12.dp) // wide cards
val GroupShape = RoundedCornerShape(18.dp) // grouped lists
val Side = 20.dp // the page's side margin
val ButtonHeight = 48.dp // the smallest thing a thumb should have to hit

private fun weight(w: Int) = FontVariation.Settings(FontVariation.weight(w))

val Inter = FontFamily(
    Font(R.font.inter, FontWeight.Light, variationSettings = weight(300)),
    Font(R.font.inter, FontWeight.Normal, variationSettings = weight(420)),
    Font(R.font.inter, FontWeight.Medium, variationSettings = weight(530)),
    Font(R.font.inter, FontWeight.SemiBold, variationSettings = weight(600)),
    Font(R.font.inter, FontWeight(650), variationSettings = weight(650)),
    Font(R.font.inter, FontWeight.Bold, variationSettings = weight(700)),
)

val W650 = FontWeight(650)

object Type {
    val Page = TextStyle(fontFamily = Inter, color = Ink, fontSize = 30.sp, lineHeight = 33.sp, fontWeight = FontWeight.Bold, letterSpacing = (-0.025).em)
    val Display = TextStyle(fontFamily = Inter, color = Ink, fontSize = 28.sp, lineHeight = 32.sp, fontWeight = FontWeight.Bold)
    val Title = TextStyle(fontFamily = Inter, color = Ink, fontSize = 20.sp, lineHeight = 24.sp, fontWeight = FontWeight.SemiBold)
    val Section = TextStyle(fontFamily = Inter, color = Ink, fontSize = 19.sp, lineHeight = 24.sp, fontWeight = W650, letterSpacing = (-0.015).em)
    val Heading = TextStyle(fontFamily = Inter, color = Ink, fontSize = 16.sp, lineHeight = 20.sp, fontWeight = FontWeight.SemiBold)
    val Card = TextStyle(fontFamily = Inter, color = Ink, fontSize = 15.sp, lineHeight = 20.sp, fontWeight = FontWeight.SemiBold, letterSpacing = (-0.01).em)
    val Row = TextStyle(fontFamily = Inter, color = Ink, fontSize = 15.sp, lineHeight = 20.sp, fontWeight = FontWeight.Medium, letterSpacing = (-0.01).em)
    val Button = TextStyle(fontFamily = Inter, color = Base, fontSize = 15.sp, lineHeight = 20.sp, fontWeight = W650, letterSpacing = (-0.005).em)
    val Body = TextStyle(fontFamily = Inter, color = Ink, fontSize = 14.sp, lineHeight = 21.sp, fontWeight = FontWeight.Normal)
    val Label = TextStyle(fontFamily = Inter, color = Ink, fontSize = 14.sp, lineHeight = 20.sp, fontWeight = FontWeight.SemiBold)
    val Small = TextStyle(fontFamily = Inter, color = Ink, fontSize = 13.sp, lineHeight = 18.sp, fontWeight = FontWeight.Medium)
    val Sub = TextStyle(fontFamily = Inter, color = Faint, fontSize = 12.5.sp, lineHeight = 17.sp, fontWeight = FontWeight.Normal)
    val Meta = TextStyle(fontFamily = Inter, color = Ink, fontSize = 12.sp, lineHeight = 16.sp, fontWeight = FontWeight.Medium)
    val Caption = TextStyle(fontFamily = Inter, color = Ink, fontSize = 11.sp, lineHeight = 14.sp, fontWeight = FontWeight.SemiBold)
}

/** Digits of one width, for values that change or stack. */
fun TextStyle.figures() = copy(fontFeatureSettings = "tnum")

@Composable
fun AppTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = darkColorScheme(
            background = Base, surface = Base, primary = Ink, onPrimary = Base,
            onBackground = Ink, onSurface = Ink, surfaceVariant = Raised, onSurfaceVariant = Muted,
        ),
    ) {
        CompositionLocalProvider(LocalTextStyle provides TextStyle(fontFamily = Inter, color = Ink), content = content)
    }
}

/** Every animation's timing, so the whole app moves alike. */
object Motion {
    const val FadeInMs = 160 // pages, controls and panels appearing
    const val FadeOutMs = 200 // and leaving
    const val Damping = 0.78f // the pill's springs: a little give, no wobble
    const val Stiffness = 420f
}

/** A page arriving: it fades up from the base colour, in one piece. */
@Composable
fun FadeIn(content: @Composable BoxScope.() -> Unit) {
    val a = remember { Animatable(0f) }
    LaunchedEffect(Unit) { a.animateTo(1f, tween(Motion.FadeInMs)) }
    Box(Modifier.fillMaxSize().graphicsLayer { alpha = a.value }, content = content)
}

/** A tap target that dims while it's held: no ripple on a flat surface. */
fun Modifier.tap(enabled: Boolean = true, onClick: () -> Unit): Modifier = composed {
    val source = remember { MutableInteractionSource() }
    val pressed by source.collectIsPressedAsState()
    graphicsLayer { alpha = if (pressed) 0.6f else 1f }.clickable(source, null, enabled, onClick = onClick)
}

// ---------- buttons ----------

/** The one white button on a page: Play, Resume, Approve, Add. [quiet] is the soft words after the label. */
@Composable
fun WhitePill(
    label: String,
    modifier: Modifier = Modifier,
    icon: ImageVector? = null,
    quiet: String? = null,
    height: Dp = 50.dp,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    Row(
        modifier.height(height).clip(CircleShape).background(if (enabled) Ink else Ink.copy(alpha = 0.4f))
            .tap(enabled, onClick).padding(horizontal = 24.dp),
        horizontalArrangement = Arrangement.Center,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (icon != null) Icon(icon, null, tint = Base, modifier = Modifier.padding(end = 9.dp).size(19.dp))
        Text(label, style = Type.Button.figures(), maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f, fill = false))
        if (quiet != null) Text(quiet, style = Type.Small.figures().copy(color = Base.copy(alpha = 0.5f)), maxLines = 1, modifier = Modifier.padding(start = 8.dp))
    }
}

/** A grey worded pill: the second answer next to a white one. */
@Composable
fun GreyPill(label: String, modifier: Modifier = Modifier, height: Dp = 46.dp, color: Color = Muted, bg: Color = Lift, onClick: () -> Unit) {
    Box(
        modifier.height(height).clip(CircleShape).background(bg).tap(onClick = onClick).padding(horizontal = 16.dp),
        contentAlignment = Alignment.Center,
    ) { Text(label, style = Type.Label.copy(color = color), maxLines = 1) }
}

/** A filled round button. */
@Composable
fun RoundButton(icon: ImageVector, label: String, modifier: Modifier = Modifier, size: Dp = 44.dp, bg: Color = Overlay, tint: Color = Ink, onClick: () -> Unit) {
    Box(modifier.size(size).clip(CircleShape).background(bg).tap(onClick = onClick), contentAlignment = Alignment.Center) {
        Icon(icon, label, tint = tint, modifier = Modifier.size(size * 0.43f))
    }
}

/** A bare icon in a 36 dp circle: row controls. */
@Composable
fun IconTap(icon: ImageVector, label: String, modifier: Modifier = Modifier, tint: Color = Muted, iconSize: Dp = 19.dp, onClick: () -> Unit) {
    Box(modifier.size(36.dp).clip(CircleShape).tap(onClick = onClick), contentAlignment = Alignment.Center) {
        Icon(icon, label, tint = tint, modifier = Modifier.size(iconSize))
    }
}

/** A worded button, for a card's answer (the player's dialogs use it). */
@Composable
fun WordButton(text: String, onClick: () -> Unit) {
    Box(
        Modifier.height(ButtonHeight).clip(CardShape).background(Overlay).tap(onClick = onClick).padding(horizontal = 16.dp),
        contentAlignment = Alignment.Center,
    ) { Text(text, style = Type.Label, maxLines = 1) }
}

/** Soft choice pills: All / Films / Shows, Season 1 / Season 2. */
@Composable
fun Pills(options: List<String>, selected: Int, modifier: Modifier = Modifier, onPick: (Int) -> Unit) {
    Row(modifier, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        options.forEachIndexed { i, o -> Pill(o, i == selected) { onPick(i) } }
    }
}

@Composable
fun Pill(text: String, on: Boolean, onClick: () -> Unit) {
    Box(
        Modifier.height(34.dp).clip(CircleShape).background(if (on) Ink else Raised).tap(onClick = onClick).padding(horizontal = 16.dp),
        contentAlignment = Alignment.Center,
    ) { Text(text, style = Type.Small.copy(color = if (on) Base else Muted), maxLines = 1) }
}

/** Two options in a track, with the chosen one's lighter pill sliding between them. */
@Composable
fun Segmented(options: List<String>, selected: Int, modifier: Modifier = Modifier, onPick: (Int) -> Unit) {
    val at = remember { Animatable(selected.toFloat()) }
    LaunchedEffect(selected) { at.animateTo(selected.toFloat(), spring(Motion.Damping, Motion.Stiffness)) }
    androidx.compose.foundation.layout.BoxWithConstraints(
        modifier.fillMaxWidth().clip(RoundedCornerShape(24.dp)).background(Raised).padding(4.dp),
    ) {
        val w = maxWidth / options.size
        Box(
            Modifier.graphicsLayer { translationX = at.value * w.toPx() }.width(w).height(40.dp)
                .clip(RoundedCornerShape(20.dp)).background(Lift),
        )
        Row(Modifier.fillMaxWidth()) {
            options.forEachIndexed { i, o ->
                Box(Modifier.weight(1f).height(40.dp).clip(RoundedCornerShape(20.dp)).tap { onPick(i) }, contentAlignment = Alignment.Center) {
                    Text(o, style = Type.Label.copy(color = if (i == selected) Ink else Faint))
                }
            }
        }
    }
}

// ---------- pages and grouped lists ----------

/** A tab's big title under the status bar. */
@Composable
fun PageTitle(text: String) {
    Text(text, style = Type.Page, modifier = Modifier.statusBarsPadding().padding(start = 22.dp, end = 22.dp, top = 20.dp))
}

/** The small grey words over a group. */
@Composable
fun GroupLabel(text: String, modifier: Modifier = Modifier, trailing: (@Composable () -> Unit)? = null) {
    Row(modifier.fillMaxWidth().padding(start = 22.dp, end = 22.dp, top = 28.dp, bottom = 10.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(text, style = Type.Small.copy(color = Faint), modifier = Modifier.weight(1f))
        trailing?.invoke()
    }
}

/** A borderless matte panel holding rows, with faint lines between them. */
@Composable
fun <T> Group(rows: List<T>, modifier: Modifier = Modifier, inset: Dp = 16.dp, row: @Composable (T) -> Unit) {
    Column(modifier.padding(horizontal = 16.dp).fillMaxWidth().clip(GroupShape).background(Raised)) {
        rows.forEachIndexed { i, r ->
            if (i > 0) Box(Modifier.padding(start = inset).fillMaxWidth().height(1.dp).background(Hair))
            row(r)
        }
    }
}

/** One line in a group: words on the left, [end] on the right. */
@Composable
fun GroupRow(
    title: String,
    modifier: Modifier = Modifier,
    sub: String? = null,
    titleColor: Color = Ink,
    onClick: (() -> Unit)? = null,
    end: @Composable RowScope.() -> Unit = {},
) {
    Row(
        modifier.fillMaxWidth().heightIn(min = 56.dp).then(if (onClick != null) Modifier.tap(onClick = onClick) else Modifier)
            .padding(horizontal = 16.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(Modifier.weight(1f)) {
            Text(title, style = Type.Row.copy(color = titleColor), maxLines = 1, overflow = TextOverflow.Ellipsis)
            if (!sub.isNullOrEmpty()) Text(sub, style = Type.Sub.figures(), maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(top = 2.dp))
        }
        end()
    }
}

/** A row's worded action: grey, or red when it takes something away. */
@Composable
fun RowAction(text: String, red: Boolean = false, onClick: () -> Unit) {
    Text(
        text, style = Type.Small.copy(color = if (red) Red else Muted, fontWeight = FontWeight.SemiBold),
        modifier = Modifier.clip(CircleShape).tap(onClick = onClick).padding(horizontal = 6.dp, vertical = 8.dp),
    )
}

/** Quiet grey words at the end of a row. */
@Composable
fun RowQuiet(text: String, color: Color = Faint) {
    Text(text, style = Type.Small.figures().copy(color = color, fontWeight = FontWeight.Normal), maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.widthIn(max = 200.dp))
}

/** A thin white bar on a faint track. [dim] for something paused. */
@Composable
fun ProgressBar(f: Float, modifier: Modifier = Modifier, dim: Boolean = false) {
    Box(modifier.fillMaxWidth().height(3.dp).clip(CircleShape).background(Color.White.copy(alpha = 0.1f))) {
        Box(Modifier.fillMaxWidth(f.coerceIn(0f, 1f)).height(3.dp).clip(CircleShape).background(if (dim) Faint else Ink))
    }
}

// ---------- sheets ----------

/** How many sheets are open: the floating pill steps aside while any is. */
object Sheets {
    var open by mutableIntStateOf(0)
}

/** A matte panel rising from the bottom over a dark veil. Back or a tap on the veil closes it. */
@Composable
fun Sheet(onDismiss: () -> Unit, title: String? = null, content: @Composable ColumnScope.() -> Unit) {
    BackHandler(onBack = onDismiss)
    DisposableEffect(Unit) {
        Sheets.open++
        onDispose { Sheets.open-- }
    }
    val shown = remember { MutableTransitionState(false).apply { targetState = true } }
    val scope = rememberCoroutineScope()
    val dragY = remember { Animatable(0f) }
    var rawY by remember { mutableFloatStateOf(0f) }
    val density = LocalDensity.current
    val dismissPx = with(density) { 88.dp.toPx() }
    val flingPx = with(density) { 500.dp.toPx() }
    fun settle(velocityY: Float) {
        if (rawY > dismissPx || (rawY > dismissPx * 0.25f && velocityY > flingPx)) {
            onDismiss()
        } else {
            rawY = 0f
            scope.launch { dragY.animateTo(0f, spring(Motion.Damping, Motion.Stiffness)) }
        }
    }
    val nested = remember(dismissPx, flingPx) {
        object : NestedScrollConnection {
            override fun onPreScroll(available: Offset, source: NestedScrollSource): Offset {
                if (available.y < 0f && rawY > 0f) {
                    val prev = rawY
                    rawY = (rawY + available.y).coerceAtLeast(0f)
                    val target = rawY
                    scope.launch { dragY.snapTo(target) }
                    return Offset(0f, rawY - prev)
                }
                return Offset.Zero
            }
            override fun onPostScroll(consumed: Offset, available: Offset, source: NestedScrollSource): Offset {
                if (available.y > 0f) {
                    rawY = (rawY + available.y).coerceAtLeast(0f)
                    val target = rawY
                    scope.launch { dragY.snapTo(target) }
                    return Offset(0f, available.y)
                }
                return Offset.Zero
            }
            override suspend fun onPreFling(available: Velocity): Velocity {
                if (rawY > 0f) {
                    settle(available.y)
                    return available
                }
                return Velocity.Zero
            }
        }
    }
    Box(Modifier.fillMaxSize()) {
        AnimatedVisibility(shown, enter = fadeIn(tween(Motion.FadeInMs))) {
            Box(Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.6f)).clickable(remember { MutableInteractionSource() }, null, onClick = onDismiss))
        }
        AnimatedVisibility(
            shown, modifier = Modifier.align(Alignment.BottomCenter),
            enter = slideInVertically(spring(0.9f, 500f)) { it } + fadeIn(tween(Motion.FadeInMs)),
        ) {
            Column(
                Modifier.fillMaxWidth()
                    .graphicsLayer { translationY = dragY.value.coerceAtLeast(0f) }
                    .clip(RoundedCornerShape(topStart = 26.dp, topEnd = 26.dp)).background(Raised)
                    .nestedScroll(nested)
                    .draggable(
                        orientation = Orientation.Vertical,
                        state = rememberDraggableState { delta ->
                            rawY = (rawY + delta).coerceAtLeast(0f)
                            val target = rawY
                            scope.launch { dragY.snapTo(target) }
                        },
                        onDragStopped = { velocity -> settle(velocity) },
                    )
                    .clickable(remember { MutableInteractionSource() }, null) {}
                    .navigationBarsPadding().imePadding().padding(start = 20.dp, end = 20.dp, bottom = 20.dp),
            ) {
                Box(Modifier.fillMaxWidth().padding(top = 10.dp, bottom = 14.dp), contentAlignment = Alignment.Center) {
                    Box(Modifier.width(36.dp).height(4.dp).clip(CircleShape).background(Rim))
                }
                if (title != null) Text(title, style = Type.Title, modifier = Modifier.padding(bottom = 16.dp))
                content()
            }
        }
    }
}

/** "Are you sure?" as a sheet: the words, then the action (red when it destroys) and Cancel. */
@Composable
fun ConfirmSheet(title: String, body: String, action: String, red: Boolean = true, onConfirm: () -> Unit, onDismiss: () -> Unit) {
    Sheet(onDismiss, title) {
        Text(body, style = Type.Body.copy(color = Muted))
        Spacer(Modifier.height(24.dp))
        Box(
            Modifier.fillMaxWidth().height(50.dp).clip(CircleShape).background(if (red) Red.copy(alpha = 0.14f) else Ink)
                .tap { onConfirm(); onDismiss() },
            contentAlignment = Alignment.Center,
        ) { Text(action, style = Type.Button.copy(color = if (red) Red else Base)) }
        Spacer(Modifier.height(8.dp))
        Box(Modifier.fillMaxWidth().height(50.dp).clip(CircleShape).tap(onClick = onDismiss), contentAlignment = Alignment.Center) {
            Text("Cancel", style = Type.Button.copy(color = Muted))
        }
    }
}

/** A rounded field with grey words until something's typed. */
@Composable
fun Field(
    value: String,
    onChange: (String) -> Unit,
    placeholder: String,
    modifier: Modifier = Modifier,
    singleLine: Boolean = true,
    keyboard: KeyboardType = KeyboardType.Text,
    ime: ImeAction = ImeAction.Done,
    onIme: () -> Unit = {},
    leading: ImageVector? = null,
    trailing: (@Composable () -> Unit)? = null,
) {
    Row(
        modifier.fillMaxWidth().heightIn(min = 48.dp).clip(RoundedCornerShape(16.dp)).background(Overlay).padding(start = 14.dp, end = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (leading != null) Icon(leading, null, tint = Faint, modifier = Modifier.padding(end = 10.dp).size(20.dp))
        Box(Modifier.weight(1f).padding(vertical = 13.dp, horizontal = 0.dp)) {
            if (value.isEmpty()) Text(placeholder, style = Type.Body.copy(color = Faint), maxLines = 1, overflow = TextOverflow.Ellipsis)
            BasicTextField(
                value, onChange, singleLine = singleLine, maxLines = if (singleLine) 1 else 4,
                textStyle = Type.Body,
                cursorBrush = SolidColor(Ink),
                keyboardOptions = KeyboardOptions(keyboardType = keyboard, imeAction = ime, autoCorrectEnabled = false),
                keyboardActions = KeyboardActions(onDone = { onIme() }, onGo = { onIme() }, onSearch = { onIme() }),
                modifier = Modifier.fillMaxWidth(),
            )
        }
        trailing?.invoke()
        if (trailing == null) Spacer(Modifier.width(8.dp))
    }
}

/** Centered quiet words where a list would be. */
@Composable
fun EmptyNote(title: String, body: String? = null, modifier: Modifier = Modifier) {
    Column(modifier.fillMaxWidth().padding(horizontal = 40.dp, vertical = 48.dp), horizontalAlignment = Alignment.CenterHorizontally) {
        Text(title, style = Type.Heading.copy(color = Muted), textAlign = TextAlign.Center)
        if (body != null) Text(body, style = Type.Sub, textAlign = TextAlign.Center, modifier = Modifier.padding(top = 6.dp))
    }
}

// ---------- the brand ----------

/** The machined disc: a brushed-metal ring around a dark well with a bright hub. */
@Composable
fun Disc(size: Dp, modifier: Modifier = Modifier) {
    Canvas(modifier.size(size)) {
        val r = this.size.minDimension / 2
        drawCircle(
            Brush.sweepGradient(
                0f to Color(0xFF2A2D33), 0.078f to Color(0xFF8D929C), 0.194f to Color(0xFF2B2E34), 0.333f to Color(0xFF17191D),
                0.472f to Color(0xFF6F747E), 0.556f to Color(0xFFCFD3DA), 0.653f to Color(0xFF4A4E56), 0.806f to Color(0xFF16181C),
                0.93f to Color(0xFF5C6069), 1f to Color(0xFF2A2D33),
            ),
            radius = r,
        )
        drawCircle(Brush.radialGradient(listOf(Color(0xFF16181D), Color(0xFF07080A)), center = center, radius = r * 0.46f), radius = r * 0.46f)
        drawCircle(
            Brush.radialGradient(
                0.06f to Color(0xFFE8EEFF), 0.14f to Color(0xFF9DB4FF), 0.40f to Color(0xFF5677F5), 0.72f to Color(0xFF2A3FC4), 1f to Color(0xFF16226E),
                center = Offset(center.x - r * 0.07f, center.y - r * 0.09f), radius = r * 0.28f,
            ),
            radius = r * 0.26f,
        )
    }
}

/** MEDIA CORE, tracked wide: the first word bright, the second soft. */
@Composable
fun Wordmark(modifier: Modifier = Modifier) {
    Row(modifier, verticalAlignment = Alignment.CenterVertically) {
        val s = TextStyle(fontFamily = Inter, fontSize = 11.5.sp, letterSpacing = 0.2.em, lineHeight = 12.sp)
        Text("MEDIA", style = s.copy(color = Ink, fontWeight = W650))
        Text("CORE", style = s.copy(color = Muted, fontWeight = FontWeight.Light), modifier = Modifier.padding(start = 4.dp))
    }
}

@Composable
fun LoadingRing(modifier: Modifier = Modifier, size: Dp = 26.dp) {
    val turn = rememberInfiniteTransition(label = "loading")
    val angle by turn.animateFloat(0f, 360f, infiniteRepeatable(tween(1000, easing = LinearEasing)), label = "angle")
    Canvas(modifier.size(size)) {
        val w = 2.dp.toPx()
        drawCircle(Ink.copy(alpha = 0.16f), radius = (this.size.minDimension - w) / 2, style = Stroke(w))
        drawArc(
            Ink, angle, 90f, false, topLeft = Offset(w / 2, w / 2),
            size = this.size.copy(this.size.width - w, this.size.height - w), style = Stroke(w, cap = StrokeCap.Round),
        )
    }
}
