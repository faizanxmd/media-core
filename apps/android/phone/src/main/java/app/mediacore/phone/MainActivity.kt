package app.mediacore.phone

import android.content.Context
import androidx.activity.viewModels
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.grid.LazyGridState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import app.mediacore.common.AppActivity
import app.mediacore.common.AppState
import org.json.JSONObject

sealed interface Screen {
    data object Home : Screen
    data object Downloads : Screen
    data object Manage : Screen
    data class Detail(val id: String) : Screen
}

/** Who this phone is to the server, from /api/v1/me: an admin phone also runs the server from here. */
data class Me(val id: String, val name: String, val role: String) {
    val admin get() = role == "admin"
}

/** App-wide state that must outlive a screen (so Back lands where you were, as you left it). */
class Nav : AppState<Screen>(Screen.Home, "phone-ui") {
    val homeGrid = LazyGridState()
    val shelf = LazyListState()
    val searchList = LazyListState()
    var collection by mutableStateOf(HomeCollection.Home)
    val searching = mutableStateOf(false)
    val downloadsList = LazyListState()
    val manageList = LazyListState()
    val titles = mutableMapOf<String, JSONObject>() // each title page's last answer
    var query = ""
    var filter by mutableIntStateOf(0) // Home's library: All, Films, Shows
    var downloadsTab by mutableIntStateOf(1) // Server, On Phone
    var jobs by mutableStateOf<List<JSONObject>?>(null) // the server's downloads, last seen
    var me by mutableStateOf<Me?>(null)
    var visible by mutableStateOf(false) // the app is on screen: pollers run only then
    var waitingPairs by mutableIntStateOf(0) // devices asking to pair (a dot on Manage)
    var activeJobs by mutableIntStateOf(0) // server downloads under way (a dot on Downloads)

    val admin: Boolean get() = me?.admin == true

    override fun forget(ctx: Context) {
        super.forget(ctx)
        titles.clear()
        query = ""
        searching.value = false
        collection = HomeCollection.Home
        filter = 0
    }
}

/** Holds [Nav] across anything that rebuilds the activity, with its scroll positions and caches. */
class NavModel : ViewModel() {
    val nav = Nav()
}

class MainActivity : AppActivity("/api/v1/phone-app", BuildConfig.VERSION_CODE) {
    private val model: NavModel by viewModels()
    override val nav get() = model.nav

    @Composable override fun Look(content: @Composable () -> Unit) = AppTheme(content)
    @Composable override fun PairingScreen(onPaired: () -> Unit) = PairScreen(onPaired)
    @Composable override fun Screens() = Root(nav, update)

    override fun onPause() {
        super.onPause()
        nav.visible = false
    }

    override fun onResume() {
        super.onResume()
        nav.visible = true
    }
}
