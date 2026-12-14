package app.mediacore.phone

import androidx.compose.ui.res.painterResource
import android.content.Context
import android.content.SharedPreferences
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.style.TextAlign
import app.mediacore.core.Api
import app.mediacore.core.Offline

class PhonePrefs(private val storage: SharedPreferences) {
    private fun flag(key: String, default: Boolean) = mutableStateOf(storage.getBoolean(key, default))
    private var pinned by flag("pinned", false)
    var tabs: Boolean
        get() = pinned
        set(v) { pinned = v; storage.edit().putBoolean("pinned", v).apply() }
    private var year by flag("year", false)
    var byYear: Boolean
        get() = year
        set(v) { year = v; storage.edit().putBoolean("year", v).apply() }
    private var titles by flag("labels", true)
    var labels: Boolean
        get() = titles
        set(v) { titles = v; storage.edit().putBoolean("labels", v).apply() }
    private var shelf by flag("favourites", false)
    var showFavourites: Boolean
        get() = shelf
        set(v) { shelf = v; storage.edit().putBoolean("favourites", v).apply() }
    private var count by mutableIntStateOf(storage.getInt("columns", 3).coerceIn(2, 4))
    var columns: Int
        get() = count
        set(v) { count = v; storage.edit().putInt("columns", v).apply() }
    private var left by flag("leftPlay", false)
    var leftPlay: Boolean
        get() = left
        set(v) { left = v; storage.edit().putBoolean("leftPlay", v).apply() }
    private var wifi by flag("wifi", true)
    val wifiOnly get() = wifi
    fun changeWifi(ctx: Context) {
        wifi = !wifi
        storage.edit().putBoolean("wifi", wifi).apply()
        Offline.init(ctx, overMetered = !wifi)
    }
}

fun phoneSettings(ctx: Context): SharedPreferences = ctx.getSharedPreferences("phone-ui", Context.MODE_PRIVATE)

@Composable
fun rememberPhonePrefs(): PhonePrefs {
    val ctx = LocalContext.current
    return remember(ctx) { PhonePrefs(phoneSettings(ctx)) }
}

private fun favouriteKey() = Api.viewer().let { "saved/${it.server}/${it.profile}" }
fun favourites(ctx: Context): Set<String> = phoneSettings(ctx).getStringSet(favouriteKey(), emptySet()).orEmpty()
fun toggleFavourite(ctx: Context, id: String): Boolean {
    val old = favourites(ctx)
    val add = id !in old
    phoneSettings(ctx).edit().putStringSet(favouriteKey(), if (add) old + id else old - id).apply()
    return add
}

@Composable
fun PhoneHeader(title: String, back: () -> Unit, action: @Composable () -> Unit = {}) {
    Box(Modifier.fillMaxWidth().height(60.dp).padding(horizontal = 8.dp)) {
        IconTap(AppIcons.BackLine, "Back", Modifier.align(Alignment.CenterStart).size(48.dp), Ink, 22.dp, back)
        Text(title, style = Type.Heading, maxLines = 1, overflow = TextOverflow.Ellipsis,
            textAlign = TextAlign.Center, modifier = Modifier.align(Alignment.Center).padding(horizontal = 60.dp))
        Box(Modifier.align(Alignment.CenterEnd)) { action() }
    }
}

@Composable
fun PopupList(open: Boolean, close: () -> Unit, children: @Composable ColumnScope.() -> Unit) {
    DropdownMenu(expanded = open, onDismissRequest = close, shape = ArtShape, containerColor = Overlay,
        tonalElevation = 0.dp, shadowElevation = 8.dp, content = children)
}

@Composable
fun MenuLine(label: String, icon: ImageVector, count: Int = 0, click: () -> Unit) {
    DropdownMenuItem(text = { Text(label, style = Type.Row) }, onClick = click,
        leadingIcon = { Icon(icon, null, tint = Ink, modifier = Modifier.size(20.dp)) },
        trailingIcon = { if (count > 0) RowQuiet(count.toString()) })
}

@Composable
fun ChoiceLine(label: String, chosen: Boolean, click: () -> Unit) {
    DropdownMenuItem(text = { Text(label, style = Type.Row) }, onClick = click,
        trailingIcon = { if (chosen) Icon(AppIcons.CheckLine, "Selected", tint = Ink, modifier = Modifier.size(18.dp)) })
}

@Composable
fun TextTab(label: String, on: Boolean, onClick: () -> Unit) {
    Box(Modifier.padding(end = 16.dp).height(48.dp).semantics { selected = on }.tap(onClick = onClick), contentAlignment = Alignment.Center) {
        Text(label, style = Type.Label, color = if (on) Ink else Muted)
        if (on) Box(Modifier.align(Alignment.BottomCenter).height(2.dp).width(26.dp).background(Ink))
    }
}

/** Use both dimensions so widescreen films with cropped bars keep their resolution class. */
fun qualityClass(width: Int, height: Int): String? {
    if (width <= 0 || height <= 0) return null
    val long = maxOf(width, height)
    val short = minOf(width, height)
    return when {
        long >= 7000 || short >= 4000 -> "8K"
        long >= 3600 || short >= 2000 -> "4K"
        long >= 2500 || short >= 1400 -> "1440p"
        long >= 1800 || short >= 900 -> "1080p"
        long >= 1100 || short >= 600 -> "720p"
        else -> "SD"
    }
}

@Composable
fun QualityBadge(resolution: String?) {
    val badge = when (resolution?.uppercase()) {
        "SD", "480P" -> R.drawable.quality_sd
        "HD", "720P" -> R.drawable.quality_hd
        "FHD", "1080P" -> R.drawable.quality_fhd
        "QHD", "1440P" -> R.drawable.quality_qhd
        "4K", "2160P" -> R.drawable.quality_4k
        "8K", "4320P" -> R.drawable.quality_8k
        else -> return
    }
    Icon(painterResource(badge), resolution, Modifier.padding(start = 10.dp).size(34.dp, 20.dp), tint = Ink)
}
