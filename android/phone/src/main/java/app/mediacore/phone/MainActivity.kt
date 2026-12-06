package app.mediacore.phone

import android.content.Intent
import android.graphics.Color
import android.net.Uri
import android.os.Bundle
import android.provider.Settings
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.grid.LazyGridState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.FileProvider
import androidx.lifecycle.ViewModel
import app.mediacore.core.Api
import app.mediacore.core.Home
import app.mediacore.core.Offline
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import okhttp3.Request
import org.json.JSONObject

sealed interface Screen {
    data object Home : Screen
    data object Downloads : Screen
    data object Manage : Screen
    data class Detail(val id: String) : Screen
}

enum class Tab { Home, Downloads, Manage }

/** Who this phone is to the server, from /api/v1/me: an admin phone also runs the server from here. */
data class Me(val id: String, val name: String, val role: String) {
    val admin get() = role == "admin"
}

/** App-wide state that must outlive a screen (so Back lands where you were, as you left it). */
class Nav {
    val stack = mutableStateListOf<Screen>(Screen.Home)
    var refresh by mutableIntStateOf(0) // bumped when we come back from the player
    var home by mutableStateOf<Home?>(null)
    var homeJson: String? = null // what [home] was parsed from: an identical answer changes nothing on screen
    val homeGrid = LazyGridState()
    val downloadsList = LazyListState()
    val manageList = LazyListState()
    val titles = mutableMapOf<String, JSONObject>() // each title page's last answer
    var query = ""
    var filter by mutableIntStateOf(0) // Home's library: All, Films, Shows
    var downloadsTab by mutableIntStateOf(0) // Server, On Phone
    var jobs by mutableStateOf<List<JSONObject>?>(null) // the server's downloads, last seen
    var update by mutableStateOf(false) // a newer app build is on the server
    var me by mutableStateOf<Me?>(null)
    var adding by mutableStateOf<String?>(null) // the Add sheet: null closed, else the link it opens with ("" for none)
    var visible by mutableStateOf(false) // the app is on screen: pollers run only then
    var waitingPairs by mutableIntStateOf(0) // devices asking to pair (a dot on Manage)
    var activeJobs by mutableIntStateOf(0) // server downloads under way (a dot on Downloads)
    var collapsed by mutableStateOf(false) // the floating pill folded to one circle
    var profilesLoaded by mutableStateOf(false)
    var profilePicked by mutableStateOf(false)
    var profiles by mutableStateOf<List<Pair<String, String>>>(emptyList())

    val admin: Boolean get() = me?.admin == true

    val tab: Tab get() = when (stack.lastOrNull { it !is Screen.Detail }) {
        Screen.Downloads -> Tab.Downloads
        Screen.Manage -> Tab.Manage
        else -> Tab.Home
    }

    /** The pill: Home is always underneath, so Back from a tab lands on Home. */
    fun go(t: Tab) {
        if (t == tab && stack.size == (if (t == Tab.Home) 1 else 2)) return
        stack.clear()
        stack.add(Screen.Home)
        when (t) {
            Tab.Downloads -> stack.add(Screen.Downloads)
            Tab.Manage -> stack.add(Screen.Manage)
            Tab.Home -> {}
        }
        collapsed = false
    }

    fun open(s: Screen) { stack.add(s) }
    fun back() { if (stack.size > 1) stack.removeAt(stack.lastIndex) }
}

/** Holds [Nav] across anything that rebuilds the activity, with its scroll positions and caches. */
class NavModel : ViewModel() {
    val nav = Nav()
}

/** The first web or magnet link in shared text ("Look at this https://…"), without trailing punctuation. */
fun sharedLink(text: String?): String? {
    if (text.isNullOrBlank()) return null
    val m = Regex("""(magnet:\?\S+|https?://\S+)""", RegexOption.IGNORE_CASE).find(text) ?: return null
    return m.value.trimEnd('.', ',', ')', ']', '>', '"', '\'', ';')
}

class MainActivity : ComponentActivity() {
    private val model: NavModel by viewModels()
    private val nav get() = model.nav
    private val scope = MainScope()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Api.init(this)
        Api.connect(intent?.data)
        Offline.init(this)
        // always light icons: the app is dark whatever the phone's own theme is
        val bars = SystemBarStyle.dark(Color.TRANSPARENT)
        enableEdgeToEdge(statusBarStyle = bars, navigationBarStyle = bars)
        if (savedInstanceState == null) takeShare(intent)
        setContent { AppTheme { if (Api.needsPair) PairScreen { nav.refresh++ } else Root(nav, ::installUpdate) } }
    }

    // while the app sits open, pick up what's being watched on other devices
    private val ui = android.os.Handler(android.os.Looper.getMainLooper())
    private val keepUp = object : Runnable {
        override fun run() {
            nav.refresh++
            ui.postDelayed(this, 60_000)
        }
    }

    // the connect link while the app is already open: start over with its addresses
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        if (Api.connect(intent.data)) nav.refresh++
        takeShare(intent)
    }

    /** A link shared from another app (Chrome, Telegram): straight to Downloads, with the Add sheet filled in. */
    private fun takeShare(intent: Intent?) {
        if (intent?.action != Intent.ACTION_SEND) return
        val link = sharedLink(intent.getStringExtra(Intent.EXTRA_TEXT)) ?: return
        nav.adding = link
        nav.downloadsTab = 0
        nav.go(Tab.Downloads)
    }

    override fun onPause() {
        super.onPause()
        nav.visible = false
        ui.removeCallbacks(keepUp)
    }

    override fun onResume() {
        super.onResume()
        nav.visible = true
        keepUp.run()
        scope.launch { checkUpdate() }
    }

    override fun onDestroy() {
        super.onDestroy()
        scope.cancel()
    }

    private suspend fun checkUpdate() {
        val code = runCatching { Api.get("/api/v1/phone-app").optInt("version_code") }.getOrNull() ?: return
        nav.update = code > BuildConfig.VERSION_CODE
    }

    private var updating = false

    /** Downloads the new APK from the server and hands it to the system installer. */
    private fun installUpdate() {
        if (updating) return
        if (!packageManager.canRequestPackageInstalls()) {
            Toast.makeText(this, "Allow Media Core to install updates, then tap Update again", Toast.LENGTH_LONG).show()
            runCatching { startActivity(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:$packageName"))) }
            return
        }
        updating = true
        Toast.makeText(this, "Downloading update…", Toast.LENGTH_SHORT).show()
        scope.launch {
            val f = try {
                withContext(Dispatchers.IO) {
                    runCatching {
                        val dir = File(cacheDir, "update").apply { mkdirs() }
                        val out = File(dir, "media-core-phone.apk")
                        val part = File(dir, "media-core-phone.apk.part")
                        Api.http.newCall(Request.Builder().url("${Api.base}/api/v1/phone-app.apk").build()).execute().use { r ->
                            if (!r.isSuccessful) error("HTTP ${r.code}")
                            part.outputStream().use { r.body!!.byteStream().copyTo(it) }
                        }
                        if (!part.renameTo(out)) {
                            part.delete()
                            error("rename failed")
                        }
                        out
                    }.getOrNull()
                }
            } finally {
                updating = false
            }
            if (f == null) {
                Toast.makeText(this@MainActivity, "Update download failed", Toast.LENGTH_LONG).show()
                return@launch
            }
            val uri = FileProvider.getUriForFile(this@MainActivity, "$packageName.files", f)
            startActivity(
                Intent(Intent.ACTION_VIEW).setDataAndType(uri, "application/vnd.android.package-archive")
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK),
            )
        }
    }
}
