package app.mediacore.phone

import app.mediacore.common.Brand
import app.mediacore.common.Accent
import androidx.compose.foundation.Image
import androidx.compose.ui.res.painterResource
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.toggleableState
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.state.ToggleableState
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.em
import androidx.compose.ui.unit.sp
import app.mediacore.common.Api
import app.mediacore.common.objects
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.json.JSONObject

/**
 * Manage: on an admin phone, the server's pairing requests, what's playing, its devices and library; on any phone,
 * which server this is and the app's version.
 */
@Composable
fun ManageScreen(nav: Nav, onUpdate: () -> Unit) {
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    var choosingAccent by remember { mutableStateOf(false) }
    val admin = nav.admin
    var waiting by remember { mutableStateOf<List<JSONObject>>(emptyList()) }
    var devices by remember { mutableStateOf<List<JSONObject>?>(null) }
    var playing by remember { mutableStateOf<List<JSONObject>>(emptyList()) }
    var profiles by remember { mutableStateOf<List<JSONObject>>(emptyList()) }
    var activeProfile by remember { mutableStateOf(Api.profileId) }
    var system by remember { mutableStateOf<JSONObject?>(null) }
    var poke by remember { mutableIntStateOf(0) }
    LaunchedEffect(nav.visible, poke) {
        if (!nav.visible) return@LaunchedEffect
        runCatching {
            val list = Api.get("/api/v1/profiles").optJSONArray("profiles").objects()
            profiles = list
            nav.profiles = list.map { it.optString("id") to it.optString("name") }
            phoneSettings(ctx).edit().putString("profiles", org.json.JSONArray(list).toString()).apply()
            if (list.isNotEmpty() && list.none { it.optString("id") == activeProfile }) {
                nav.selectProfile(ctx, "default")
                activeProfile = "default"
            }
        }
    }
    LaunchedEffect(admin, nav.visible, poke) {
        var n = 0
        while (admin && nav.visible) {
            runCatching {
                val d = Api.get("/api/devices")
                devices = d.optJSONArray("devices").objects()
                waiting = d.optJSONArray("waiting").objects()
                nav.waitingPairs = waiting.size
            }
            runCatching { playing = Api.get("/api/playing").optJSONArray("playing").objects() }
            if (n++ % 10 == 0) runCatching { system = Api.get("/api/system") }
            delay(3000)
        }
    }
    fun post(path: String, body: JSONObject, done: String? = null) = scope.launch {
        try {
            Api.post(path, body)
            if (done != null) Toast.makeText(ctx, done, Toast.LENGTH_SHORT).show()
        } catch (e: Exception) {
            Toast.makeText(ctx, e.message ?: Api.unreachable, Toast.LENGTH_LONG).show()
        }
        poke++
    }

    var revoking by remember { mutableStateOf<JSONObject?>(null) }
    var deletingProfile by remember { mutableStateOf<JSONObject?>(null) }
    var addingProfile by remember { mutableStateOf(false) }
    var unpairing by remember { mutableStateOf(false) }
    var switching by remember { mutableStateOf(false) }

    val prefs = rememberPhonePrefs()
    var section by rememberSaveable { mutableStateOf("") }
    var editing by remember { mutableStateOf(false) }
    var density by remember { mutableStateOf(false) }
    fun back() {
        editing = false
        if (section.isEmpty()) nav.back() else section = ""
    }
    BackHandler(section.isNotEmpty()) { back() }

    if (section.isEmpty()) {
        PhonePage(nav, prefs.bottomNavigation) {
            LazyColumn(Modifier.fillMaxSize(), state = nav.manageList, contentPadding = PaddingValues(bottom = 28.dp)) {
                item { PhoneHeader("Settings", if (prefs.bottomNavigation) null else ::back) }
                item {
                    Box(Modifier.padding(horizontal = 22.dp)) {
                        val name = nav.profiles.find { it.first == activeProfile }?.second ?: "Profile"
                        ProfileLine(activeProfile, name, { section = "Profiles" }) {
                            RowQuiet("Profiles")
                            Chevron()
                        }
                    }
                }
                item {
                    GroupLabel("Appearance")
                    Group(listOf("Accent", "Density", "Bottom navigation", "Customise Home")) { label ->
                        when (label) {
                            "Bottom navigation" -> ToggleRow(label, prefs.bottomNavigation, "Home, Downloads and Settings") {
                                prefs.bottomNavigation = !prefs.bottomNavigation
                            }
                            "Accent" -> GroupRow(label, onClick = { choosingAccent = true }) {
                                Box(Modifier.size(14.dp).clip(androidx.compose.foundation.shape.CircleShape).background(Brand.accent.ink))
                                RowQuiet(Brand.accent.label)
                                Chevron()
                            }
                            "Density" -> {
                                val options = listOf("Roomy", "Balanced", "Compact")
                                Box {
                                    GroupRow(label, onClick = { density = true }) {
                                        RowQuiet(options[prefs.columns - 2])
                                        Chevron()
                                    }
                                    PopupList(density, { density = false }) {
                                        options.forEachIndexed { i, name ->
                                            ChoiceLine(name, prefs.columns == i + 2) { prefs.columns = i + 2; density = false }
                                        }
                                    }
                                }
                            }
                            else -> GroupRow(label, onClick = { section = label }) { Chevron() }
                        }
                    }
                }
                item {
                    GroupLabel("Playback and downloads")
                    val playback = listOf("Left-handed player", "Wi-Fi only")
                    Group(if (prefs.bottomNavigation) playback else playback + "Downloads") { label ->
                        when (label) {
                            "Downloads" -> GroupRow(label, onClick = { nav.downloadsTab = 1; nav.open(Screen.Downloads) }) { Chevron() }
                            "Wi-Fi only" -> ToggleRow(label, prefs.wifiOnly, "For new downloads") { prefs.changeWifi(ctx) }
                            else -> ToggleRow(label, prefs.leftPlay) { prefs.leftPlay = !prefs.leftPlay }
                        }
                    }
                }
                item {
                    GroupLabel("Connection")
                    Group(if (admin) listOf("Paired devices", "Server") else listOf("Server")) { label ->
                        GroupRow(label, sub = if (label == "Server") Api.name else null, onClick = { section = label }) {
                            if (label == "Server") RowQuiet(if (nav.update) "Update available" else "v${BuildConfig.VERSION_NAME}")
                            else if (waiting.isNotEmpty()) RowQuiet("${waiting.size} waiting")
                            else devices?.let { RowQuiet(it.size.toString()) }
                            Chevron()
                        }
                    }
                }
            }
        }
    } else androidx.compose.runtime.key(section) {
        LazyColumn(Modifier.fillMaxSize().safeDrawingPadding(), contentPadding = PaddingValues(bottom = 28.dp)) {
            item("title") {
                PhoneHeader(section, ::back) {
                    if (section == "Profiles" && admin) Text(if (editing) "Done" else "Edit",
                        style = Type.Label, modifier = Modifier.tap { editing = !editing }.padding(12.dp))
                }
            }
            if (section == "Customise Home") item {
                Group(listOf("Movie and series tabs", "Poster titles")) { label ->
                    when (label) {
                        "Movie and series tabs" -> ToggleRow(label, prefs.tabs) { prefs.tabs = !prefs.tabs }
                        else -> ToggleRow(label, prefs.labels) { prefs.labels = !prefs.labels }
                    }
                }
            }
            if (section == "Profiles") {
                items(nav.profiles, key = { "profile-" + it.first }) { (id, name) ->
                    val profile = profiles.find { it.optString("id") == id }
                    Box(Modifier.padding(horizontal = 22.dp)) {
                        ProfileLine(id, name, {
                            if (!editing) {
                                nav.selectProfile(ctx, id)
                                activeProfile = id
                                section = ""
                                nav.back()
                            }
                        }) {
                            if (editing && admin && profile != null && !profile.optBoolean("default") && id != "default")
                                RowAction("Remove", red = true) { deletingProfile = profile }
                            else if (id == activeProfile) Icon(AppIcons.CheckLine, "Current profile", tint = Ink)
                        }
                    }
                }
                if (admin) item {
                    GroupRow("Add profile", Modifier.padding(horizontal = 6.dp), onClick = { addingProfile = true }) {
                        Icon(AppIcons.Plus, null, tint = Ink)
                    }
                }
            }
            if (admin && section == "Paired devices") {
                if (waiting.isNotEmpty()) {
                    item("pair-label") { GroupLabel("Waiting to pair", Modifier.padding(top = 0.dp)) }
                    items(waiting, key = { "pair-" + it.optString("code") }) { p ->
                        PairCard(
                            p,
                            onApprove = { post("/api/pair/approve", JSONObject().put("code", p.optString("code")).put("name", p.optString("name")).put("role", "player"), "${p.optString("name")} paired") },
                            onAdmin = { post("/api/pair/approve", JSONObject().put("code", p.optString("code")).put("name", p.optString("name")).put("role", "admin"), "${p.optString("name")} paired as admin") },
                            onDeny = { post("/api/pair/deny", JSONObject().put("code", p.optString("code"))) },
                        )
                    }
                }
                if (playing.isNotEmpty()) {
                    item("playing-label") { GroupLabel("Now playing") }
                    item("playing") {
                        Group(playing) { p ->
                            val what = if (p.has("show")) "${p.optString("show")} · S${p.optInt("season")} E${p.optInt("episode")}" else p.optString("title")
                            GroupRow(p.optString("device")) { RowQuiet(what) }
                        }
                    }
                }
                item("devices-label") { GroupLabel("Devices") }
                item("devices") {
                    val list = devices
                    if (list == null) EmptyNote("Loading…")
                    else Group(list) { d ->
                        val self = d.optString("id") == nav.me?.id
                        GroupRow(if (self) "This phone" else d.optString("name"), sub = if (self) d.optString("name") else kindName(d.optString("kind"))) {
                            RowQuiet(d.optString("role").replaceFirstChar { it.uppercase() })
                            if (!self) RowAction("Revoke", red = true) { revoking = d }
                        }
                    }
                }
            }
            if (admin && section == "Server") {
                item("library-label") { GroupLabel("Library") }
                item("library") {
                    Group(listOf(0, 1)) { i ->
                        if (i == 0) JobLine("Rescan library") {
                            val r = Api.post("/api/library/rescan", JSONObject())
                            "${r.optInt("items")} items"
                        } else JobLine("Sync metadata") {
                            val r = Api.post("/api/tmdb/sync", JSONObject())
                            when (val n = r.optInt("updated")) {
                                0 -> "Up to date"
                                1 -> "1 updated"
                                else -> "$n updated"
                            }
                        }
                    }
                }
            }
            if (section == "Server") {
                item("server-label") { GroupLabel("Server") }
                item("server") {
                    val version = system?.optString("version")?.ifEmpty { null }
                    val engineNews = system?.optJSONObject("update")?.let { u -> if (u.optBoolean("available")) u.optString("latest") else null }
                    Group(listOf(0, 1, 2)) { i ->
                        when (i) {
                            0 -> GroupRow(
                                Api.name,
                                sub = listOfNotNull(version?.let { "v$it" }, engineNews?.let { "v$it available" }, if (admin) "Admin" else "Player").joinToString(" · "),
                            ) { RowAction("Switch server") { switching = true } }
                            1 -> GroupRow("App", sub = "v${BuildConfig.VERSION_NAME}") {
                                if (nav.update) WhitePill("Update", height = 36.dp, onClick = onUpdate)
                                else RowAction("Check") {
                                    scope.launch {
                                        val code = runCatching { Api.get("/api/v1/phone-app").optInt("version_code") }.getOrNull()
                                        when {
                                            code == null -> Toast.makeText(ctx, Api.unreachable, Toast.LENGTH_SHORT).show()
                                            code > BuildConfig.VERSION_CODE -> nav.update = true
                                            else -> Toast.makeText(ctx, "You have the latest app", Toast.LENGTH_SHORT).show()
                                        }
                                    }
                                }
                            }
                            else -> GroupRow("Unpair this phone", titleColor = Red, onClick = { unpairing = true })
                        }
                    }
                }
            }
        }
    }

    revoking?.let { d ->
        ConfirmSheet(
            "Revoke ${d.optString("name")}?", "It stops working with ${Api.name} at once, and has to pair again to come back.", "Revoke",
            onConfirm = { post("/api/devices/${d.optString("id")}/revoke", JSONObject(), "${d.optString("name")} revoked") },
            onDismiss = { revoking = null },
        )
    }
    if (choosingAccent) Sheet({ choosingAccent = false }, "Accent colour") {
        Accent.entries.forEach { accent ->
            GroupRow(accent.label, onClick = {
                Brand.select(ctx, accent)
                choosingAccent = false
            }) {
                if (Brand.accent == accent) Icon(AppIcons.Check, "Selected", tint = accent.ink)
                Image(painterResource(accent.mark), null, Modifier.size(32.dp))
            }
        }
    }
    if (unpairing) ConfirmSheet(
        "Unpair this phone?", "It forgets its key for ${Api.name}. To use it again, it pairs with a new code.", "Unpair",
        onConfirm = { Api.unpair(); nav.me = null }, onDismiss = { unpairing = false },
    )
    deletingProfile?.let { p ->
        ConfirmSheet(
            "Remove ${p.optString("name")}?", "Its watch progress on ${Api.name} will be deleted.", "Remove",
            onConfirm = {
                val id = p.optString("id")
                val pname = p.optString("name")
                scope.launch {
                    try {
                        Api.post("/api/profiles/$id/delete", JSONObject())
                        if (activeProfile == id) {
                            nav.selectProfile(ctx, "default")
                            activeProfile = "default"
                        }
                        Toast.makeText(ctx, "$pname removed", Toast.LENGTH_SHORT).show()
                        poke++
                    } catch (e: Exception) {
                        Toast.makeText(ctx, e.message ?: Api.unreachable, Toast.LENGTH_LONG).show()
                    }
                }
            },
            onDismiss = { deletingProfile = null },
        )
    }
    if (addingProfile) AddProfileSheet(
        onAdd = { name -> post("/api/profiles", JSONObject().put("name", name), "$name added") },
        onDismiss = { addingProfile = false },
    )
    if (switching) SwitchServerSheet(onDone = {
        java.io.File(ctx.cacheDir, "home.json").delete()
        nav.me = null; nav.home = null; nav.homeJson = null; nav.titles.clear(); nav.refresh++
    }) { switching = false }
}

@Composable
private fun AddProfileSheet(onAdd: (String) -> Unit, onDismiss: () -> Unit) {
    var name by remember { mutableStateOf("") }
    var err by remember { mutableStateOf<String?>(null) }
    fun submit() {
        val clean = name.trim()
        if (clean.isEmpty()) { err = "Enter a name"; return }
        onAdd(clean)
        onDismiss()
    }
    Sheet(onDismiss) {
        Text("New profile", style = Type.Title)
        Field(name, { name = it; err = null }, "Name (e.g. Grandma)", Modifier.padding(top = 18.dp), onIme = ::submit)
        err?.let { Text(it, style = Type.Sub.copy(color = Red), modifier = Modifier.padding(top = 8.dp)) }
        Row(Modifier.fillMaxWidth().padding(top = 20.dp), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
            GreyPill("Cancel", Modifier.weight(1f), onClick = onDismiss)
            WhitePill("Add", Modifier.weight(1f), onClick = ::submit)
        }
    }
}

/** A device asking to pair: its name, its code large, and the three answers. */
@Composable
private fun PairCard(p: JSONObject, onApprove: () -> Unit, onAdmin: () -> Unit, onDeny: () -> Unit) {
    Column(
        Modifier.padding(start = 16.dp, end = 16.dp, bottom = 10.dp).fillMaxWidth().clip(GroupShape).background(Raised)
            .padding(start = 18.dp, end = 18.dp, top = 20.dp, bottom = 16.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Text(p.optString("name").ifEmpty { kindName(p.optString("kind")) }, style = Type.Heading.copy(fontWeight = W650), textAlign = TextAlign.Center, maxLines = 1, overflow = TextOverflow.Ellipsis)
        Text(
            p.optString("code").replace('-', ' '),
            style = Type.Display.figures().copy(fontSize = 36.sp, lineHeight = 38.sp, fontWeight = androidx.compose.ui.text.font.FontWeight.SemiBold, letterSpacing = 0.16.em),
            modifier = Modifier.padding(top = 12.dp),
        )
        Row(Modifier.fillMaxWidth().padding(top = 20.dp), horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            WhitePill("Approve", Modifier.weight(1f), height = 46.dp, onClick = onApprove)
            GreyPill("As Admin", onClick = onAdmin)
            Text("Deny", style = Type.Label.copy(color = Red), modifier = Modifier.clip(GroupShape).tap(onClick = onDeny).padding(horizontal = 12.dp, vertical = 13.dp))
        }
    }
}

/** A library action: tap it, a small ring while it runs, then what came of it for a few seconds. */
@Composable
private fun JobLine(title: String, run: suspend () -> String) {
    val scope = rememberCoroutineScope()
    var busy by remember { mutableStateOf(false) }
    var said by remember { mutableStateOf<Pair<String, Boolean>?>(null) }
    GroupRow(title, onClick = {
        if (!busy) scope.launch {
            busy = true
            said = try { run() to false } catch (e: Exception) { (e.message ?: Api.unreachable) to true }
            busy = false
            delay(4000)
            said = null
        }
    }) {
        val s = said
        when {
            busy -> LoadingRing(size = 18.dp)
            s != null -> RowQuiet(s.first, if (s.second) Red else Muted)
            else -> Icon(AppIcons.Chevron, null, tint = Faint, modifier = Modifier.size(18.dp))
        }
    }
}

/** Another server: type its address, or look on this network again. */
@Composable
private fun SwitchServerSheet(onDone: () -> Unit, onDismiss: () -> Unit) {
    var address by remember { mutableStateOf("") }
    var err by remember { mutableStateOf<String?>(null) }
    fun connect() {
        if (!Api.useAddress(address)) {
            err = "That isn't an address"
            return
        }
        onDone()
        onDismiss()
    }
    Sheet(onDismiss, "Switch server") {
        Text("Connected to ${Api.name}. Another server asks this phone to pair with it.", style = Type.Body.copy(color = Muted))
        Field(
            address, { address = it; err = null }, "Its address, like 10.0.0.20",
            modifier = Modifier.padding(top = 16.dp), keyboard = androidx.compose.ui.text.input.KeyboardType.Uri,
            ime = androidx.compose.ui.text.input.ImeAction.Go,
            onIme = { connect() },
        )
        err?.let { Text(it, style = Type.Sub.copy(color = Red), modifier = Modifier.padding(top = 10.dp)) }
        WhitePill("Connect", Modifier.fillMaxWidth().padding(top = 18.dp), enabled = address.isNotBlank()) { connect() }
        GreyPill("Find on this network", Modifier.fillMaxWidth().padding(top = 8.dp), height = 50.dp, bg = Overlay, color = Ink) {
            Api.findAgain()
            onDone()
            onDismiss()
        }
    }
}

private fun kindName(kind: String) = when (kind) {
    "tv" -> "TV"
    "phone" -> "Phone"
    "web" -> "Browser"
    "cli" -> "Computer"
    else -> kind.replaceFirstChar { it.uppercase() }
}

@Composable
private fun Chevron() {
    Icon(AppIcons.Chevron, null, tint = Faint, modifier = Modifier.size(18.dp))
}

@Composable
private fun ToggleRow(label: String, value: Boolean, sub: String? = null, toggle: () -> Unit) {
    GroupRow(label, Modifier.semantics {
        role = Role.Switch
        toggleableState = ToggleableState(value)
    }, sub = sub, onClick = toggle) {
        Switch(value, onCheckedChange = null, colors = SwitchDefaults.colors(
            checkedTrackColor = Ink, checkedThumbColor = Base,
            uncheckedTrackColor = Overlay, uncheckedThumbColor = Muted, uncheckedBorderColor = Faint,
        ))
    }
}
