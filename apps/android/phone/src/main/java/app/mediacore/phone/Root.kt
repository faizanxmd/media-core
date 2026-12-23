package app.mediacore.phone

import app.mediacore.common.AppUpdate
import android.content.Context
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.key
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import app.mediacore.common.Api
import kotlinx.coroutines.delay
import org.json.JSONObject

/** Home owns the collection. Other screens are pushed on top. */
@Composable
fun Root(nav: Nav, update: AppUpdate) {
    val ctx = LocalContext.current
    WhoAmI(nav)
    AdminWatch(nav)
    LaunchedEffect(Unit) { nav.restoreProfiles(ctx) }
    LaunchedEffect(nav.refresh) {
        // no answer and none known: straight to Home, which says so itself
        if (nav.loadProfiles(ctx) == null && !nav.profilesLoaded) {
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
    Box(Modifier.fillMaxSize().background(Base)) {
        BackHandler(enabled = nav.stack.size > 1) { nav.back() }
        val screen = nav.stack.last()
        key(screen) {
            FadeIn {
                when (screen) {
                    Screen.Downloads -> DownloadsScreen(nav)
                    Screen.Manage -> ManageScreen(nav, update)
                    is Screen.Detail -> TitleScreen(nav, screen.id)
                    Screen.Home -> HomeScreen(nav)
                }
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

/** On an admin phone: devices asking to pair and downloads under way, for the Home menu. */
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
