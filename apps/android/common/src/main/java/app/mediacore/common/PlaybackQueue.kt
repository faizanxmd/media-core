package app.mediacore.common

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.widget.Toast
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

object PlaybackQueue {
    private val scope = MainScope()
    private fun store(ctx: Context) = QueueStore(File(ctx.noBackupFilesDir, "playback-queues"))

    suspend fun launch(ctx: Context, intent: Intent, queue: List<Item>): Boolean {
        val ready = withContext(Dispatchers.IO) {
            runCatching {
                val json = JSONArray(queue.map { it.raw }).toString()
                if (json.length <= 200_000) intent.putExtra("queue", json)
                else intent.putExtra("queueKey", store(ctx).save(json))
            }.isSuccess
        }
        if (!ready) {
            Toast.makeText(ctx, "Couldn’t save the episode list. Check device storage.", Toast.LENGTH_LONG).show()
            return false
        }
        if (ctx is Activity && (ctx.isFinishing || ctx.isDestroyed)) {
            discard(ctx, intent)
            return false
        }
        ctx.startActivity(intent)
        return true
    }

    suspend fun <T> prepare(ctx: Context, intent: Intent, build: (JSONObject, File?) -> T) =
        withContext(Dispatchers.IO) {
            runCatching {
                val entries = store(ctx).read(intent.getStringExtra("queue"), intent.getStringExtra("queueKey"))
                prepareQueue(entries, Offline::localVideo, build)
            }
        }

    fun discard(ctx: Context, intent: Intent) {
        val key = intent.getStringExtra("queueKey") ?: return
        val app = ctx.applicationContext
        scope.launch(Dispatchers.IO) { runCatching { store(app).remove(key) } }
    }
}
