package app.mediacore

import android.content.ComponentCallbacks2
import app.mediacore.common.MediaCoreApp

class App : MediaCoreApp() {
    override val platform = "tv"
    override val downloadsOverMetered = true

    @Suppress("DEPRECATION")
    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        if (level >= ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW || level == ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN) {
            Art.clear()
            Shadows.clear()
            Logos.clear()
        }
    }
}
