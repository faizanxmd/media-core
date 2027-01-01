package app.mediacore.phone

import app.mediacore.common.MediaCoreApp

class App : MediaCoreApp() {
    override val platform = "phone"
    override val downloadsOverMetered get() = !phoneSettings(this).getBoolean("wifi", true)
}
