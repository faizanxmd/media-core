package app.mediacore.common

import android.content.Intent
import android.net.Uri
import android.provider.Settings
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.core.content.FileProvider
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import okhttp3.Request
import java.io.File

/** Newer builds of this app, from the server. [address] is where it answers about this app; [version] is this build. */
class AppUpdate(
    private val activity: ComponentActivity, private val scope: CoroutineScope, private val state: AppState<*>,
    private val address: String, private val version: Int,
) {
    private var busy = false

    /** Whether the server has a newer build (kept in [AppState.update]); null when it doesn't answer. */
    suspend fun check(): Boolean? {
        val latest = runCatching { Api.get(address).optInt("version_code") }.getOrNull() ?: return null
        state.update = latest > version
        return state.update
    }

    /** Downloads the new build and hands it to Android's installer. */
    fun install() {
        if (busy) return
        if (!activity.packageManager.canRequestPackageInstalls()) {
            say("Allow Media Core to install updates, then choose Update again")
            runCatching { activity.startActivity(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:${activity.packageName}"))) }
            return
        }
        busy = true
        say("Downloading update…", Toast.LENGTH_SHORT)
        scope.launch {
            try {
                val apk = withContext(Dispatchers.IO) { runCatching(::download).getOrNull() }
                if (apk == null) say("Update download failed") else open(apk)
            } finally {
                busy = false
            }
        }
    }

    private fun download(): File {
        val dir = File(activity.cacheDir, "update").apply { mkdirs() }
        val part = File(dir, "media-core.apk.part")
        val apk = File(dir, "media-core.apk")
        try {
            Api.http.newCall(Request.Builder().url("${Api.base}$address.apk").build()).execute().use { r ->
                if (!r.isSuccessful) error("HTTP ${r.code}")
                part.outputStream().use { r.body!!.byteStream().copyTo(it) }
            }
            if (!part.renameTo(apk)) error("rename failed")
            return apk
        } finally {
            part.delete() // nothing half-downloaded stays; after the rename there's nothing to delete
        }
    }

    private fun open(apk: File) {
        val uri = FileProvider.getUriForFile(activity, "${activity.packageName}.files", apk)
        activity.startActivity(
            Intent(Intent.ACTION_VIEW).setDataAndType(uri, "application/vnd.android.package-archive")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK),
        )
    }

    private fun say(text: String, length: Int = Toast.LENGTH_LONG) = Toast.makeText(activity, text, length).show()
}
