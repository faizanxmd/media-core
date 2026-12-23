package app.mediacore.phone

import app.mediacore.common.MediaCoreApp

class App : MediaCoreApp() {
    override val downloadsOverMetered get() = !phoneSettings(this).getBoolean("wifi", true)
}
