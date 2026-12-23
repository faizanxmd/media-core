package app.mediacore

import android.content.Context
import android.os.Bundle
import androidx.compose.animation.core.Animatable
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.AndroidUiDispatcher
import app.mediacore.common.AppActivity
import app.mediacore.common.AppState
import app.mediacore.common.Item
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch

sealed interface Screen {
    data object Home : Screen
    data class Detail(val id: String) : Screen
    /** A title still downloading: not in the library yet, so all there is to show is its name and progress. */
    data class Pending(val title: String) : Screen
    data object Settings : Screen
}

/** App-wide state that must outlive a screen (so Back lands where you were). */
class Nav : AppState<Screen>(Screen.Home, "tv-ui") {
    var offline by mutableStateOf(false) // the server isn't answering
    /** Home's focus, kept while a title page is open: "settings", "play", "info", or "row/id". */
    var homeFocus: String? = null
    val homeCols = mutableMapOf<String, Int>() // the card each row last had focused
    /** Title pages already fetched, shown at once when opened again, then refreshed. */
    val details = mutableMapOf<String, Pair<Item, Item?>>()
    /** Into the player: the screen goes black first, and comes back from black. */
    val black = Animatable(0f)
    var inPlayer = false
    /** The app's own screens are showing (false once MainActivity stops, e.g. under the player): no background polling then. */
    val visible = MutableStateFlow(true)
    /** For work that outlives a screen (the fade into the player); it has Compose's frame clock for animations. */
    val scope = CoroutineScope(SupervisorJob() + AndroidUiDispatcher.Main)
    var titleFocus: String? = null // the title page's button to land on when it comes back
    var introDone by mutableStateOf(false) // the wordmark at start has made way for Home
    var heroKey: String? = null // the title Home's hero last showed

    override fun forget(ctx: Context) {
        super.forget(ctx)
        details.clear()
    }
}

class MainActivity : AppActivity("/api/v1/app", BuildConfig.VERSION_CODE) {
    override val nav = Nav()

    @Composable override fun Look(content: @Composable () -> Unit) = AppTheme(content)
    @Composable override fun PairingScreen(onPaired: () -> Unit) = PairScreen(onPaired)
    @Composable override fun Screens() = Root(nav, update::install)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Px.init(this)
        Move.read(this)
        // Root paints the whole screen itself; the window's own fill under it was one more full-screen pass a frame
        window.setBackgroundDrawable(null)
    }

    override fun onStart() {
        super.onStart()
        nav.visible.value = true
    }

    // under the player (or in the background): Home's download polling stops, so nothing fetches or writes during playback
    override fun onStop() {
        nav.visible.value = false
        super.onStop()
    }

    override fun onResume() {
        super.onResume()
        Move.read(this)
        if (nav.inPlayer) { // back from the player: the title page fades up from black
            nav.inPlayer = false
            // an animation needs Compose's frame clock: MainScope alone has none, and the app crashed here
            scope.launch(AndroidUiDispatcher.Main) { nav.black.animateTo(0f, Move.fade(Move.Screen)) }
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        nav.scope.cancel()
    }
}
