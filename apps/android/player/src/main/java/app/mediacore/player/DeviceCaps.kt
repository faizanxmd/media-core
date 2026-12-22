package app.mediacore.player

import android.content.Context
import android.content.IntentFilter
import android.hardware.display.DisplayManager
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.os.Build
import android.view.Display

/**
 * What this device can decode and pass through, as the Rust player reads it (player/android/src/device.rs):
 * `video|mime|name|maxW|maxH|profile:level;…|hw`, `audio|…`, `pass|encoding|channels`, `vsync|ns`,
 * `memory|bytes`, `pcm|channels`.
 * Hardware decoders come first; the Rust player takes the first that fits.
 */
object DeviceCaps {
    /** The decoders never change while the app runs; what the TV's audio output takes can. */
    @Volatile private var decoders: Array<String>? = null

    fun lines(context: Context): Array<String> =
        (decoders ?: listDecoders().also { decoders = it }) + passthrough(context) + live(context) + pcm(context)

    private fun listDecoders(): Array<String> {
        val out = ArrayList<String>()
        val infos = runCatching { MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.toList() }.getOrDefault(emptyList())
        val decoders = infos.filter { !it.isEncoder && !it.name.endsWith(".secure") }
        val software = { name: String ->
            val n = name.lowercase()
            n.startsWith("omx.google.") || n.startsWith("c2.android.") || n.contains("ffmpeg") || n.contains(".sw.")
        }
        val isHardware = { info: MediaCodecInfo ->
            if (Build.VERSION.SDK_INT >= 29) info.isHardwareAccelerated else !software(info.name)
        }
        val ordered = decoders.sortedBy { if (isHardware(it)) 0 else 1 }
        for (info in ordered) {
            val hw = if (isHardware(info)) 1 else 0
            for (type in info.supportedTypes) {
                val caps = runCatching { info.getCapabilitiesForType(type) }.getOrNull() ?: continue
                val mime = type.lowercase()
                val kind = when {
                    mime.startsWith("video/") -> "video"
                    mime.startsWith("audio/") -> "audio"
                    else -> continue
                }
                val v = caps.videoCapabilities
                val w = v?.supportedWidths?.upper ?: 0
                val h = v?.supportedHeights?.upper ?: 0
                val profiles = caps.profileLevels.joinToString(";") { "${it.profile}:${it.level}" }
                out += if (kind == "video") "$kind|$mime|${info.name}|$w|$h|$profiles|$hw"
                else "$kind|$mime|${info.name}|$w|$h|$profiles"
            }
        }
        return out.toTypedArray()
    }

    /**
     * Compressed sound the output takes now, asked on every open: a soundbar switched on or off,
     * or headphones connected, changes it. Before Android 10 there's no direct question; the
     * HDMI plug broadcast (sticky) lists what the TV or receiver says it decodes, as ExoPlayer reads.
     */
    private fun passthrough(context: Context): List<String> {
        val compressed = listOf(
            18, // AudioFormat.ENCODING_E_AC3_JOC (API 28): DD+ with Atmos
            AudioFormat.ENCODING_E_AC3,
            AudioFormat.ENCODING_AC3,
            AudioFormat.ENCODING_DTS,
            AudioFormat.ENCODING_DTS_HD,
            AudioFormat.ENCODING_DOLBY_TRUEHD,
        )
        if (Build.VERSION.SDK_INT >= 29) {
            return compressed.mapNotNull { enc ->
                intArrayOf(8, 6, 2).firstOrNull { AudioOut.canPassThrough(enc, 48_000, it) }?.let { "pass|$enc|$it" }
            }
        }
        val hdmi = runCatching {
            context.registerReceiver(null, IntentFilter(AudioManager.ACTION_HDMI_AUDIO_PLUG))
        }.getOrNull() ?: return emptyList()
        if (hdmi.getIntExtra(AudioManager.EXTRA_AUDIO_PLUG_STATE, 0) != 1) return emptyList()
        val takes = hdmi.getIntArrayExtra(AudioManager.EXTRA_ENCODINGS) ?: return emptyList()
        val ch = hdmi.getIntExtra(AudioManager.EXTRA_MAX_CHANNEL_COUNT, 2).coerceAtLeast(2)
        return compressed.filter { it in takes }.map { "pass|$it|$ch" }
    }

    /**
     * The most PCM channels the sound plays in now, so the server mixes down what it decodes rather
     * than send 7.1 to stereo speakers. Headphones and Bluetooth take the sound when connected, and
     * are stereo; HDMI says what the TV or receiver takes (nothing listed: any); else the built-in
     * speakers, stereo.
     */
    private fun pcm(context: Context): Array<String> {
        val am = context.getSystemService(AudioManager::class.java) ?: return emptyArray()
        val outs = runCatching { am.getDevices(AudioManager.GET_DEVICES_OUTPUTS).toList() }.getOrNull()
            ?: return emptyArray()
        val personal = setOf(
            AudioDeviceInfo.TYPE_WIRED_HEADSET,
            AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
            AudioDeviceInfo.TYPE_BLUETOOTH_A2DP,
            AudioDeviceInfo.TYPE_USB_HEADSET,
            26, // AudioDeviceInfo.TYPE_BLE_HEADSET (API 31)
        )
        val hdmi = setOf(
            AudioDeviceInfo.TYPE_HDMI,
            AudioDeviceInfo.TYPE_HDMI_ARC,
            29, // AudioDeviceInfo.TYPE_HDMI_EARC (API 31)
        )
        val ch = when {
            outs.any { it.type in personal } -> 2
            outs.any { it.type in hdmi } -> outs.filter { it.type in hdmi }
                .maxOf { d -> d.channelCounts.maxOrNull() ?: 8 }
            else -> 2
        }
        return arrayOf("pcm|${ch.coerceIn(1, 8)}")
    }

    /** What changes from one open to the next: the display's rate, the memory. */
    private fun live(context: Context): Array<String> {
        val d = context.getSystemService(DisplayManager::class.java)?.getDisplay(Display.DEFAULT_DISPLAY)
        val hz = d?.refreshRate?.takeIf { it > 1f } ?: 60f
        val mem = android.app.ActivityManager.MemoryInfo()
        context.getSystemService(android.app.ActivityManager::class.java)?.getMemoryInfo(mem)
        return arrayOf("vsync|${(1e9 / hz).toLong()}", "memory|${mem.totalMem}")
    }

    /** Human-readable summary for the stats panel and bug reports. */
    fun summary(context: Context): String = lines(context).filter { !it.startsWith("audio|") }.joinToString("\n")
}
