package app.mediacore.common

import android.content.Intent
import android.graphics.Color
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.Composable
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch

/**
 * The window every screen but the player lives in: it finds the server, pairs when the server asks, keeps what's on
 * screen fresh while the app sits open, and looks for a newer build. Each app brings its look and its screens.
 */
abstract class AppActivity(private val updateAddress: String, private val version: Int) : ComponentActivity() {
    protected abstract val nav: AppState<*>
    protected val scope = MainScope()
    protected val update by lazy { AppUpdate(this, scope, nav, updateAddress, version) }

    /** The app's colours and type around [content]. */
    @Composable protected abstract fun Look(content: @Composable () -> Unit)
    @Composable protected abstract fun PairingScreen(onPaired: () -> Unit)
    @Composable protected abstract fun Screens()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Api.init(this)
        Api.connect(intent?.data)
        // always light icons: the app is dark whatever the device's own theme is
        val bars = SystemBarStyle.dark(Color.TRANSPARENT)
        enableEdgeToEdge(statusBarStyle = bars, navigationBarStyle = bars)
        val opening = savedInstanceState == null && intent.action == Intent.ACTION_MAIN
        setContent {
            Look {
                StudioOpening(opening) {
                    if (Api.needsPair) PairingScreen { nav.refresh++ } else Screens()
                }
            }
        }
    }

    // while the app sits open, pick up what's being watched on other devices
    private val ui = Handler(Looper.getMainLooper())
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
    }

    private var opened = false

    override fun onResume() {
        super.onResume()
        if (opened) keepUp.run()
        else { opened = true; ui.postDelayed(keepUp, 60_000) } // the screens ask for themselves as they first show
        scope.launch { update.check() }
    }

    override fun onPause() {
        super.onPause()
        ui.removeCallbacks(keepUp)
    }

    override fun onDestroy() {
        super.onDestroy()
        scope.cancel()
    }
}
