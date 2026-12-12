package app.mediacore.phone

import android.content.Context
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.windowInsetsBottomHeight
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.key
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.input.nestedscroll.NestedScrollConnection
import androidx.compose.ui.input.nestedscroll.NestedScrollSource
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import app.mediacore.core.Api
import app.mediacore.core.objects
import kotlinx.coroutines.delay
import org.json.JSONObject

/** The three tabs under the floating pill; a title page covers everything. */
@Composable
fun Root(nav: Nav, onUpdate: () -> Unit) {
    val ctx = LocalContext.current
    WhoAmI(nav)
    AdminWatch(nav)
    val profilePrefs = remember { ctx.getSharedPreferences("phone-ui", Context.MODE_PRIVATE) }
    LaunchedEffect(Unit) {
        if (!nav.profilesLoaded) {
            profilePrefs.getString("profiles", null)?.let { raw ->
                val cached = runCatching {
                    org.json.JSONArray(raw).objects()
                        .map { it.optString("id") to it.optString("name") }
                        .filter { it.first.isNotEmpty() }
                }.getOrNull()
                if (cached != null && cached.size > 1) {
                    nav.profiles = cached
                    nav.profilesLoaded = true
                }
            }
        }
    }
    LaunchedEffect(nav.refresh) {
        val arr = runCatching {
            Api.settled()
            Api.get("/api/v1/profiles").optJSONArray("profiles")
        }.getOrNull()
        if (arr != null) {
            val list = arr.objects()
                .map { it.optString("id") to it.optString("name") }
                .filter { it.first.isNotEmpty() }
            profilePrefs.edit().putString("profiles", arr.toString()).apply()
            nav.profiles = list
            if (list.isNotEmpty() && list.none { it.first == Api.profileId }) {
                nav.profilePicked = false
                if (list.size == 1) Api.setProfile(list.first().first)
                nav.home = null
                nav.homeJson = null
                nav.titles.clear()
                java.io.File(ctx.cacheDir, "home.json").delete()
                if (list.size == 1) nav.refresh++
            }
            if (list.size <= 1) nav.profilePicked = true
            nav.profilesLoaded = true
        } else if (!nav.profilesLoaded) {
            nav.profilePicked = true
            nav.profilesLoaded = true
        }
    }
    if (!nav.profilesLoaded) {
        Box(Modifier.fillMaxSize().background(Base), contentAlignment = Alignment.Center) {
            LoadingRing()
        }
        return
    }
    if (!nav.profilePicked && nav.profiles.size > 1) {
        ProfilePickerScreen(nav)
        return
    }
    // a link shared to a phone that can't add downloads
    LaunchedEffect(nav.adding, nav.me) {
        val me = nav.me ?: return@LaunchedEffect
        if (nav.adding != null && !me.admin) {
            Toast.makeText(ctx, "Only an admin phone can add downloads to ${Api.name}", Toast.LENGTH_LONG).show()
            nav.adding = null
        }
    }
    // scrolling down folds the pill to one circle; scrolling up opens it again
    val fold = remember {
        object : NestedScrollConnection {
            override fun onPreScroll(available: Offset, source: NestedScrollSource): Offset {
                if (available.y < -6f) nav.collapsed = true else if (available.y > 6f) nav.collapsed = false
                return Offset.Zero
            }
        }
    }
    Box(Modifier.fillMaxSize().background(Base)) {
        BackHandler(enabled = nav.stack.size > 1) { nav.back() }
        val s = nav.stack.last()
        if (s is Screen.Detail) {
            key(s) { FadeIn { TitleScreen(nav, s.id) } }
        } else {
            Box(Modifier.fillMaxSize().nestedScroll(fold)) {
                key(s) {
                    FadeIn {
                        when (s) {
                            Screen.Downloads -> DownloadsScreen(nav)
                            Screen.Manage -> ManageScreen(nav, onUpdate)
                            else -> HomeScreen(nav)
                        }
                    }
                }
            }
            if (Sheets.open == 0) {
                // content melts away under the pill
                Column(Modifier.align(Alignment.BottomCenter).fillMaxWidth()) {
                    Box(Modifier.fillMaxWidth().height(110.dp).background(Brush.verticalGradient(0f to Base.copy(alpha = 0f), 0.5f to Base.copy(alpha = 0.7f), 1f to Base.copy(alpha = 0.95f))))
                    Box(Modifier.fillMaxWidth().windowInsetsBottomHeight(WindowInsets.navigationBars).background(Base.copy(alpha = 0.95f)))
                }
                FloatingNav(nav)
            }
        }
    }
}

/** Who this phone is to the server. Kept between launches, so an admin phone opens as one. */
@Composable
private fun WhoAmI(nav: Nav) {
    val ctx = LocalContext.current
    val prefs = remember { ctx.getSharedPreferences("phone-ui", Context.MODE_PRIVATE) }
    LaunchedEffect(Unit) {
        if (nav.me == null) prefs.getString("me", null)?.let { runCatching { nav.me = parseMe(JSONObject(it)) } }
    }
    LaunchedEffect(nav.refresh) {
        runCatching {
            val j = Api.get("/api/v1/me")
            nav.me = parseMe(j)
            prefs.edit().putString("me", j.toString()).apply()
        }
    }
}

private fun parseMe(j: JSONObject) = Me(j.optString("id"), j.optString("name"), j.optString("role"))

/** On an admin phone: devices asking to pair and downloads under way, for the pill's dots. */
@Composable
private fun AdminWatch(nav: Nav) {
    LaunchedEffect(nav.admin, nav.visible) {
        while (nav.admin && nav.visible) {
            runCatching { nav.waitingPairs = Api.get("/api/devices").optJSONArray("waiting")?.length() ?: 0 }
            runCatching { nav.activeJobs = Api.get("/api/system").optInt("jobs_active") }
            delay(10_000)
        }
    }
}
