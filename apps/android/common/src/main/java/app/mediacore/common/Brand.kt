package app.mediacore.common

import android.content.ComponentName
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.graphics.Color

/** Local to this installation. The packaged icon uses Mulberry until a choice is saved. */
enum class Accent(val label: String, val ink: Color, val deep: Color, val logo: Int, val mark: Int, val lens: Int, val film: Int) {
    Neutral("Neutral", Color(0xFFEEEDE9), Color(0xFF343536), R.drawable.studio_neutral, R.drawable.horizon_neutral, R.drawable.lens_neutral, 0xffc7c7c9.toInt()),
    Mulberry("Mulberry", Color(0xFFCE94BC), Color(0xFF743963), R.drawable.studio_mulberry, R.drawable.horizon_mulberry, R.drawable.lens_mulberry, 0xffd6b9d0.toInt()),
    DustyRose("Dusty Rose", Color(0xFFE79CAF), Color(0xFF783A49), R.drawable.studio_dusty_rose, R.drawable.horizon_dusty_rose, R.drawable.lens_dusty_rose, 0xffe0b6ba.toInt()),
    Sand("Sand", Color(0xFFD4B896), Color(0xFF684B32), R.drawable.studio_sand, R.drawable.horizon_sand, R.drawable.lens_sand, 0xffdac4ac.toInt()),
    Denim("Denim", Color(0xFF91A8D6), Color(0xFF374E7A), R.drawable.studio_denim, R.drawable.horizon_denim, R.drawable.lens_denim, 0xffbbc9e2.toInt());

    companion object {
        fun fromPreference(value: String?): Accent = when (value) {
            "Blue" -> Denim
            "Ember" -> Sand
            "Red" -> DustyRose
            else -> entries.firstOrNull { it.label == value } ?: Neutral
        }
    }
}

object Brand {
    var accent by mutableStateOf(Accent.Neutral)
        private set

    private fun prefs(context: Context) = context.getSharedPreferences("settings", Context.MODE_PRIVATE)

    fun load(context: Context) {
        val saved = prefs(context).getString("accent", null)
        accent = Accent.fromPreference(saved)
        if (saved != null) updateLauncher(context)
    }

    fun select(context: Context, choice: Accent) {
        accent = choice
        prefs(context).edit().putString("accent", choice.label).apply()
        updateLauncher(context)
    }

    // TV arrows can step through several colours in a second. Only publish the last.
    private val handler by lazy { Handler(Looper.getMainLooper()) }
    private var pending: Runnable? = null

    private fun updateLauncher(context: Context) {
        val app = context.applicationContext
        pending?.let { handler.removeCallbacks(it) }
        val task = Runnable {
            try {
                switchLauncher(app, accent)
            } catch (e: RuntimeException) {
                // A restricted launcher must not prevent opening or using the app.
                Log.w("Brand", "Could not change launcher icon", e)
            }
        }
        pending = task
        handler.postDelayed(task, 500)
    }

    private fun switchLauncher(context: Context, choice: Accent) {
        val pm = context.packageManager
        val flags = PackageManager.DONT_KILL_APP
        // Enable first on older releases so an interruption cannot hide the app.
        val changes = Accent.entries.sortedBy { it != choice }.mapNotNull { entry ->
            val alias = ComponentName(context, "${context.packageName}.Launcher${entry.name}")
            val enabled = when (pm.getComponentEnabledSetting(alias)) {
                PackageManager.COMPONENT_ENABLED_STATE_DEFAULT -> entry == Accent.Mulberry
                PackageManager.COMPONENT_ENABLED_STATE_ENABLED -> true
                else -> false
            }
            val wanted = entry == choice
            if (enabled == wanted) return@mapNotNull null
            alias to if (wanted) PackageManager.COMPONENT_ENABLED_STATE_ENABLED
                     else PackageManager.COMPONENT_ENABLED_STATE_DISABLED
        }
        if (changes.isEmpty()) return
        if (Build.VERSION.SDK_INT >= 33) {
            pm.setComponentEnabledSettings(changes.map { (alias, state) ->
                PackageManager.ComponentEnabledSetting(alias, state, flags)
            })
        } else {
            changes.forEach { (alias, state) -> pm.setComponentEnabledSetting(alias, state, flags) }
        }
    }
}
