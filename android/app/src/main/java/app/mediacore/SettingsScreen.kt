package app.mediacore

import android.content.Context
import android.os.SystemClock
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.background
import androidx.compose.foundation.focusable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.platform.LocalContext
import app.mediacore.core.Api
import app.mediacore.core.objects
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import okhttp3.Request

/** One setting: its name, the values it steps through, and where it's kept. */
private class Setting(val key: String, val name: String, val values: List<String>, val default: String, val onChange: (String) -> Unit = {})

private val Look = listOf(
    Setting("accent", "Accent colour", AccentColor.entries.map { it.name }, AccentColor.Blue.name) { v -> Pal.accent = AccentColor.valueOf(v) },
)

/** The accent kept in Settings, read once at start. */
fun loadAccent(ctx: Context) {
    val v = ctx.getSharedPreferences("settings", Context.MODE_PRIVATE).getString("accent", null)
    Pal.accent = AccentColor.entries.firstOrNull { it.name == v } ?: AccentColor.Blue
}

/**
 * Settings (board 12): one list. Up and Down move, Left and Right change the value in place. On the right, read-only,
 * how well the server reaches this TV, measured when the screen opens.
 *
 * The values are kept in "settings". Only real settings belong here: one the app doesn't act on is not shown.
 */
@Composable
fun SettingsScreen(nav: Nav) {
    val ctx = LocalContext.current
    val art = LocalArt.current
    val prefs = remember { ctx.getSharedPreferences("settings", Context.MODE_PRIVATE) }
    LaunchedEffect(Unit) {
        val h = nav.home?.let { (it.cont + it.recent).firstOrNull() }
        // blurred and darkened to near black: a small picture does, no need for the original
        val pic = h?.let { nav.home?.shows?.firstOrNull { s -> s.id == h.showId } ?: h }?.meta?.backdrop?.let { b -> app.mediacore.core.Api.img(b, "w780") }
        art.show(ArtSpec(pic, ArtStyle.Blurred), Move.Screen)
    }
    val all = Look
    var profiles by remember { mutableStateOf<List<Pair<String, String>>>(emptyList()) }
    LaunchedEffect(Unit) {
        val list = runCatching {
            Api.get("/api/v1/profiles").optJSONArray("profiles").objects()
                .map { it.optString("id") to it.optString("name") }
                .filter { it.first.isNotEmpty() && it.second.isNotEmpty() }
        }.getOrDefault(emptyList())
        profiles = list
    }
    val cacheDir = LocalContext.current.cacheDir
    val profileSetting = remember(profiles) {
        if (profiles.size < 2) null
        else {
            val curIdx = profiles.indexOfFirst { it.first == Api.profileId }.coerceAtLeast(0)
            Setting("profile_ui", "Profile", profiles.map { it.second }, profiles[curIdx].second) { _ -> }
        }
    }
    val requesters = remember { (all.map { it.key } + "profile_ui").associateWith { FocusRequester() } }
    LaunchedEffect(Unit) { withFrameNanos { }; runCatching { requesters.getValue(all.first().key).requestFocus() } }
    LaunchedEffect(nav.offline) {
        if (!nav.offline) { withFrameNanos { }; runCatching { requesters.getValue(all.first().key).requestFocus() } }
    }

    Box(Modifier.fillMaxSize()) {
        Text("Settings", style = ts(60, 68, 700, track = -0.015f), modifier = Modifier.offset(EDGE.px, 110.px))
        // the rows' words line up with the edge; a focused row's white reaches 24 px out from them
        Column(Modifier.offset((EDGE - 24).px, 210.px).width(940.px)) {
            if (profileSetting != null) {
                Section("Who's watching", top = 0)
                val initialIndex = profiles.indexOfFirst { it.first == Api.profileId }.coerceAtLeast(0)
                SettingRow(
                    profileSetting,
                    prefs,
                    requesters.getValue("profile_ui"),
                    up = null,
                    initialIndexOverride = initialIndex,
                    persist = false,
                    onIndexChange = { idx ->
                        val id = profiles.getOrNull(idx)?.first ?: "default"
                        Api.setProfile(id)
                        nav.home = null
                        nav.homeJson = null
                        nav.details.clear()
                        java.io.File(cacheDir, "home.json").delete()
                        nav.refresh++
                    },
                )
            }
            Section("Look", top = if (profileSetting != null) 32 else 0)
            Look.forEach { s -> SettingRow(s, prefs, requesters.getValue(s.key), up = null) }
        }
        Connection(nav, Modifier.offset(1180.px, 210.px).width(660.px))
        Text(
            "Film and show information from TMDB. This app is not endorsed or certified by TMDB.",
            style = ts(23, 28, 400, Pal.Faint), modifier = Modifier.align(Alignment.BottomStart).padding(start = EDGE.px, bottom = TOP.px),
        )
    }
}

@Composable
private fun Section(text: String, top: Int) {
    Text(text, style = ts(29, 36, 700, Pal.AccentText, cond = true, track = 0.01f), modifier = Modifier.padding(top = top.px, bottom = 8.px, start = 24.px))
}

/** A row: its name on the left, its value on the right; focused, it turns white with ‹ value › to change. */
@Composable
private fun SettingRow(
    s: Setting,
    prefs: android.content.SharedPreferences,
    fr: FocusRequester,
    @Suppress("UNUSED_PARAMETER") up: FocusRequester?,
    initialIndexOverride: Int? = null,
    persist: Boolean = true,
    onIndexChange: ((Int) -> Unit)? = null,
) {
    var focused by remember { mutableStateOf(false) }
    var index by remember(s.key, initialIndexOverride) {
        mutableIntStateOf(initialIndexOverride ?: s.values.indexOf(prefs.getString(s.key, s.default)).coerceAtLeast(0))
    }
    var dir by remember { mutableIntStateOf(1) }
    val fill = focusFill(focused, Pal.Ink.copy(alpha = 0f), Pal.Ink)
    val ink = focusFill(focused, Pal.Ink, Pal.OnInk)
    val step = { d: Int ->
        val n = (index + d).coerceIn(0, s.values.lastIndex)
        if (n != index) {
            dir = d
            index = n
            if (persist) prefs.edit().putString(s.key, s.values[n]).apply()
            if (onIndexChange != null) onIndexChange(n) else s.onChange(s.values[n])
        }
    }
    Row(
        Modifier.padding(bottom = 4.px).fillMaxWidth().height(68.px).clip(Corner).background(fill)
            .focusRequester(fr).onFocusChanged { focused = it.isFocused }
            .onPreviewKeyEvent { e ->
                if (e.type != KeyEventType.KeyDown) return@onPreviewKeyEvent false
                when (e.key) {
                    Key.DirectionLeft -> { step(-1); true }
                    Key.DirectionRight -> { step(1); true }
                    Key.DirectionCenter, Key.Enter, Key.NumPadEnter -> { step(if (index == s.values.lastIndex) -index else 1); true }
                    else -> false
                }
            }
            .focusable()
            .padding(start = 24.px, end = if (focused) 20.px else 24.px),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(s.name, style = ts(29, 36, 600, ink))
        Spacer(Modifier.weight(1f))
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(16.px)) {
            if (focused) Icon(Icons.Left, null, tint = Pal.OnInkSoft.copy(alpha = if (index > 0) 1f else 0.35f), modifier = Modifier.size(26.px))
            // a new value slides in about 8 px from the side pressed, fading (150 ms)
            AnimatedContent(
                index,
                transitionSpec = {
                    val dx = { _: Int -> (if (Move.reduced) 0f else 8f * Px.screen).toInt() * dir }
                    (slideInHorizontally(Move.slide(Move.Focus), dx) + fadeIn(Move.fade(Move.Focus))) togetherWith
                        (slideOutHorizontally(Move.slide(Move.Focus)) { -dx(it) } + fadeOut(Move.fade(Move.Focus)))
                },
                label = "value",
            ) { i ->
                Text(
                    s.values[i], style = ts(29, 36, 600, if (focused) Pal.OnInk else Pal.InkSoft),
                    textAlign = androidx.compose.ui.text.style.TextAlign.Center,
                    modifier = if (focused) Modifier.widthIn(min = 56.px) else Modifier,
                )
            }
            if (focused) Icon(Icons.Right, null, tint = Pal.OnInkSoft.copy(alpha = if (index < s.values.lastIndex) 1f else 0.35f), modifier = Modifier.size(26.px))
        }
    }
}

/** How fast the server reaches this TV and how long a request takes, and whether that's enough for the heaviest file. */
@Composable
private fun Connection(nav: Nav, modifier: Modifier) {
    var speed by remember { mutableStateOf<Double?>(null) }
    var delay by remember { mutableStateOf<Long?>(null) }
    LaunchedEffect(Unit) {
        withContext(Dispatchers.IO) {
            delay = runCatching { (1..3).minOf { ping() } }.getOrNull()
            val job = coroutineContext[kotlinx.coroutines.Job]
            speed = runCatching { measure { job?.isActive != false } }.getOrNull()
        }
    }
    val heaviest = nav.home?.let { h -> (h.cont + h.recent + h.movies).mapNotNull { it.info?.mbps }.maxOrNull() }
    Column(modifier) {
        Text("Connection to ${Api.name}", style = ts(29, 36, 700, Pal.AccentText, cond = true, track = 0.01f), modifier = Modifier.padding(bottom = 8.px))
        Row(Modifier.padding(top = 10.px), horizontalArrangement = Arrangement.spacedBy(80.px)) {
            Reading(speed?.let { "%.0f".format(it) } ?: "–", "Mb/s", "Speed")
            Reading(delay?.toString() ?: "–", "ms", "Delay")
        }
        val verdict = when {
            speed == null -> "Measuring…"
            heaviest == null -> null
            speed!! >= heaviest * 1.3 && (speed!! >= 60 || nav.home?.movies?.any { it.info?.res == "4K" } == true) -> "Good for 4K streaming"
            speed!! >= heaviest * 1.3 -> "Good for every file"
            else -> "Too slow for the heaviest file (%.0f Mb/s)".format(heaviest)
        }
        if (verdict != null) Text(verdict, style = ts(29, 36, 650), modifier = Modifier.padding(top = 32.px))
    }
}

@Composable
private fun Reading(value: String, unit: String, name: String) {
    Column {
        Row(verticalAlignment = Alignment.Bottom) {
            Text(value, style = ts(80, 84, 650, tabular = true, track = -0.02f))
            Text(unit, style = ts(32, 62, 500, Pal.Muted), modifier = Modifier.padding(start = 10.px))
        }
        Text(name, style = ts(25, 30, 400, Pal.Muted), modifier = Modifier.padding(top = 4.px))
    }
}

/** One small request's round trip, in ms. */
private fun ping(): Long {
    val t = SystemClock.elapsedRealtime()
    Api.http.newCall(Request.Builder().url("${Api.base}/api/v1/hello").build()).execute().use { it.body?.bytes() }
    return SystemClock.elapsedRealtime() - t
}

/** Megabits per second over a 16 MB download from the server's speed test. */
private fun measure(alive: () -> Boolean): Double {
    val bytes = 16L shl 20
    var total = 0L
    val t = SystemClock.elapsedRealtime()
    Api.http.newCall(Request.Builder().url("${Api.base}/api/v1/speedtest?bytes=$bytes").build()).execute().use { r ->
        check(r.isSuccessful) { "HTTP ${r.code}" }
        val s = r.body!!.byteStream()
        val buf = ByteArray(64 shl 10)
        while (true) {
            val n = s.read(buf)
            if (n < 0) break
            total += n
            if (!alive()) error("left Settings") // stop reading once Settings closes
        }
    }
    check(total > 0) { "empty response" }
    val sec = (SystemClock.elapsedRealtime() - t).coerceAtLeast(1) / 1000.0
    return total * 8 / sec / 1e6
}
