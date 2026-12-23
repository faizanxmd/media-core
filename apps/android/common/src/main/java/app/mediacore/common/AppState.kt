package app.mediacore.common

import android.content.Context
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CancellationException
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/**
 * What the TV and the phone both keep while they're open, whichever screen is up: the screens opened so far, Home as
 * the server last told it, and who's watching. [S] is the app's own list of screens; [prefsName] is where it keeps
 * things between launches.
 */
abstract class AppState<S : Any>(first: S, private val prefsName: String) {
    val stack = mutableStateListOf(first)
    var refresh by mutableIntStateOf(0) // bumped to ask the server again: back from the player, another profile
    var update by mutableStateOf(false) // the server has a newer build of this app

    fun open(s: S) { stack.add(s) }
    fun back() { if (stack.size > 1) stack.removeAt(stack.lastIndex) }

    // ---------- Home ----------

    var home by mutableStateOf<Home?>(null)
        private set
    private var homeText: String? = null // what [home] was read from: an identical answer changes nothing on screen

    private fun homeFile(ctx: Context) = File(ctx.cacheDir, "home.json")

    private fun take(snapshot: HomeSnapshot) {
        if (snapshot.owner != Api.viewer()) return // another profile was picked meanwhile
        homeText = snapshot.text
        home = snapshot.home
    }

    /** The last Home seen, so the app opens on it at once. */
    suspend fun restoreHome(ctx: Context) {
        if (home != null) return
        HomeSnapshot.restore(homeFile(ctx))?.let { if (home == null) take(it) }
    }

    /** Asks the server for Home. Throws when it doesn't answer. */
    suspend fun loadHome(ctx: Context) {
        HomeSnapshot.refresh(homeFile(ctx), homeText)?.let(::take)
    }

    /** Drops everything that belonged to the last profile or server. */
    open fun forget(ctx: Context) {
        home = null
        homeText = null
        homeFile(ctx).delete()
    }

    // ---------- who's watching ----------

    /** Every profile's id and name. */
    var profiles by mutableStateOf<List<Pair<String, String>>>(emptyList())
        private set
    var profilesLoaded by mutableStateOf(false)
    var profilePicked by mutableStateOf(false)

    private fun prefs(ctx: Context) = ctx.getSharedPreferences(prefsName, Context.MODE_PRIVATE)

    private fun named(all: List<JSONObject>) =
        all.map { it.optString("id") to it.optString("name") }.filter { it.first.isNotEmpty() }

    /** The profiles last seen, so "Who's watching?" shows before the server answers. */
    fun restoreProfiles(ctx: Context) {
        if (profilesLoaded) return
        val kept = runCatching { named(JSONArray(prefs(ctx).getString("profiles", null)).objects()) }.getOrNull() ?: return
        if (kept.size > 1) {
            profiles = kept
            profilesLoaded = true
        }
    }

    /**
     * Asks the server who watches here; null when it doesn't answer. If this device's profile is gone, it asks who's
     * watching again, or takes the only one left.
     */
    suspend fun loadProfiles(ctx: Context): List<JSONObject>? {
        val answer = try {
            Api.settled()
            Api.get("/api/v1/profiles").optJSONArray("profiles")
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            null
        } ?: return null
        prefs(ctx).edit().putString("profiles", answer.toString()).apply()
        profiles = named(answer.objects())
        if (profiles.isNotEmpty() && profiles.none { it.first == Api.profileId }) {
            if (profiles.size == 1) selectProfile(ctx, profiles.first().first)
            else {
                profilePicked = false
                forget(ctx)
            }
        }
        if (profiles.size <= 1) profilePicked = true
        profilesLoaded = true
        return answer.objects()
    }

    fun selectProfile(ctx: Context, id: String) {
        if (id != Api.profileId) {
            Api.setProfile(id)
            forget(ctx)
            refresh++
        }
        profilePicked = true
    }
}
