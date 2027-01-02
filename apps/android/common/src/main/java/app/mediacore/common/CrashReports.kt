package app.mediacore.common

import android.app.ActivityManager
import android.app.ActivityManager.RunningAppProcessInfo.IMPORTANCE_VISIBLE
import android.app.ApplicationExitInfo
import android.content.Context
import android.os.Build
import android.os.Process
import androidx.annotation.RequiresApi
import org.json.JSONObject
import java.io.File

/**
 * Why the app stopped the last time, for the server's Journal. A crash in Kotlin is written down while it happens;
 * what the app can't see itself (a freeze, a crash in native code, running out of memory) Android tells at the next
 * start, from version 11 on. It is sent as soon as the server answers, and kept on the device until then.
 */
object CrashReports {
    private lateinit var store: CrashStore
    private lateinit var about: About
    private var ready = false
    private val sending = java.util.concurrent.atomic.AtomicBoolean()

    private class About(val platform: String, val version: String)

    /** Before anything else the app does. Trouble in here never keeps the app from opening. */
    fun install(app: Context, platform: String) {
        runCatching {
            store = CrashStore(File(app.filesDir, "crashes"))
            about = About(platform, app.packageManager.getPackageInfo(app.packageName, 0).versionName ?: "")
            val system = Thread.getDefaultUncaughtExceptionHandler()
            Thread.setDefaultUncaughtExceptionHandler { thread, e ->
                // also when memory ran out: then it may fail, and Android still hears of it
                runCatching {
                    val detail = "Thread ${thread.name}\n${e.stackTraceToString()}"
                    keep(System.currentTimeMillis(), Process.myPid(), "crash", CrashText.line(e), detail)
                }
                system?.uncaughtException(thread, e)
            }
            ready = true
            Thread({
                if (Build.VERSION.SDK_INT >= 30) runCatching { askAndroid(app) }
                // at once, not when Home is there: it may crash again before that
                if (store.waiting().isNotEmpty()) runCatching {
                    Api.init(app)
                    send()
                }
            }, "crash-reports").start()
        }
    }

    /** The server answers: whatever still waits goes now. */
    fun sendSoon() {
        if (ready && store.waiting().isNotEmpty()) Thread(::send, "crash-reports").start()
    }

    private fun send() {
        if (!sending.compareAndSet(false, true)) return
        try {
            for (f in store.waiting()) {
                val body = runCatching { JSONObject(f.readText()) }.getOrNull()
                val status = if (body == null) 400 else Api.crash(body) ?: return
                if (CrashStore.isOver(status)) f.delete() else return
            }
        } finally {
            sending.set(false)
        }
    }

    private fun keep(at: Long, pid: Int, kind: String, message: String, detail: String, version: String = about.version) {
        val id = "${about.platform}-$at-$pid"
        val report = JSONObject()
            .put("id", id)
            .put("at", at / 1000)
            .put("platform", about.platform)
            .put("app_version", version)
            .put("system", "${Build.MANUFACTURER} ${Build.MODEL}, Android ${Build.VERSION.RELEASE}")
            .put("kind", kind)
            .put("message", message.take(300))
            .put("detail", detail.take(CrashStore.LONGEST))
        store.keep(at, id, report.toString())
    }

    /** What Android knows of the times the app ended since it was last asked. */
    @RequiresApi(30)
    private fun askAndroid(app: Context) {
        val android = app.getSystemService(ActivityManager::class.java)
        val prefs = app.getSharedPreferences("crashes", Context.MODE_PRIVATE)
        val since = maxOf(prefs.getLong("seen", 0L), System.currentTimeMillis() - WEEK_MS)
        val ends = android.getHistoricalProcessExitReasons(null, 0, 0).filter { it.timestamp > since }
        // what this run is, for the next one: by then the app may have been updated
        runCatching { android.setProcessStateSummary(about.version.toByteArray()) }
        ends.forEach { runCatching { take(it) } }
        ends.maxOfOrNull { it.timestamp }?.let { prefs.edit().putLong("seen", it).apply() }
    }

    @RequiresApi(30)
    private fun take(end: ApplicationExitInfo) {
        val said = end.description.orEmpty()
        // closing an app that is out of sight to make room is what Android always does
        val seen = end.importance <= IMPORTANCE_VISIBLE
        val memory = "Memory used: ${end.rss / 1024} MB"
        val version = end.processStateSummary?.let { String(it) }.orEmpty()
        fun keep(kind: String, message: String, detail: String) = keep(end.timestamp, end.pid, kind, message, detail, version)
        when (end.reason) {
            // ours tells more, when there was time to write it
            ApplicationExitInfo.REASON_CRASH -> if (!store.hasCrash(end.pid, end.timestamp)) keep("crash", said, memory)
            ApplicationExitInfo.REASON_CRASH_NATIVE -> {
                val stack = trace(end)?.let(CrashText::tombstone)
                keep("native_crash", stack?.message ?: said, stack?.detail ?: memory)
            }
            ApplicationExitInfo.REASON_ANR -> keep("freeze", said, trace(end)?.let { CrashText.frozen(String(it)) } ?: memory)
            ApplicationExitInfo.REASON_LOW_MEMORY -> if (seen) keep("memory", said, memory)
            // many devices say only this when memory ran out
            ApplicationExitInfo.REASON_SIGNALED -> if (seen) keep("killed", "signal ${end.status} $said".trim(), memory)
            ApplicationExitInfo.REASON_EXCESSIVE_RESOURCE_USAGE,
            ApplicationExitInfo.REASON_INITIALIZATION_FAILURE -> keep("killed", said, memory)
        }
    }

    @RequiresApi(30)
    private fun trace(end: ApplicationExitInfo): ByteArray? = end.traceInputStream?.use { from ->
        val out = java.io.ByteArrayOutputStream()
        val buf = ByteArray(64 shl 10)
        while (out.size() < TRACE_MAX) {
            val n = from.read(buf)
            if (n < 0) break
            out.write(buf, 0, n)
        }
        out.toByteArray()
    }

    private const val WEEK_MS = 7L * 24 * 3600 * 1000
    private const val TRACE_MAX = 8 shl 20
}

/** The reports that wait for the server, a file each. */
internal class CrashStore(private val dir: File) {
    /** Written whole or not at all. An app that crashes at every start keeps only the last few. */
    fun keep(at: Long, id: String, text: String) {
        dir.mkdirs()
        val tmp = File(dir, "$id.tmp")
        tmp.writeText(text)
        tmp.renameTo(File(dir, "$at-$id.json"))
        waiting().dropLast(MOST).forEach { it.delete() }
    }

    /** Oldest first. */
    fun waiting(): List<File> =
        dir.listFiles { f -> f.name.endsWith(".json") }.orEmpty().sortedBy { it.name }

    /** Whether process [pid] wrote down its own crash, shortly before Android saw it end at [at]. */
    fun hasCrash(pid: Int, at: Long) = waiting().any { f ->
        val name = f.name.removeSuffix(".json")
        name.substringAfterLast('-') == "$pid" && at - (name.substringBefore('-').toLongOrNull() ?: 0L) in -1_000L..60_000L
    }

    companion object {
        const val MOST = 10
        /** As much of a stack as the server takes. */
        const val LONGEST = 48 shl 10

        /** The server took it, or never will. */
        fun isOver(status: Int) = status in 200..299 || status == 400 || status == 413
    }
}
