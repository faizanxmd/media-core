package app.mediacore.player

import android.graphics.Bitmap
import android.graphics.Typeface
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.style.StyleSpan
import androidx.media3.common.text.Cue
import androidx.media3.common.text.CueGroup
import androidx.media3.common.util.UnstableApi
import org.json.JSONArray

/**
 * The Rust player's subtitles as Media3 cues, drawn by the app's SubtitleView in its own style.
 * Text keeps italics; pictures (PGS) are placed where the disc put them on the frame.
 */
@UnstableApi
internal object CoreCues {
    fun parse(json: String, bitmaps: Array<IntArray>?): CueGroup {
        val arr = runCatching { JSONArray(json) }.getOrNull() ?: return CueGroup.EMPTY_TIME_ZERO
        val out = ArrayList<Cue>(arr.length())
        for (i in 0 until arr.length()) {
            val c = arr.getJSONObject(i)
            if (c.has("text")) {
                val b = Cue.Builder().setText(styled(c.getString("text")))
                if (c.optBoolean("top")) b.setLine(0.05f, Cue.LINE_TYPE_FRACTION).setLineAnchor(Cue.ANCHOR_TYPE_START)
                out += b.build()
            } else {
                val px = bitmaps?.getOrNull(c.optInt("bitmap", -1)) ?: continue
                val w = c.getInt("w")
                val h = c.getInt("h")
                if (w <= 0 || h <= 0 || px.size < w * h) continue
                val cw = c.getInt("cw").coerceAtLeast(1).toFloat()
                val ch = c.getInt("ch").coerceAtLeast(1).toFloat()
                val bmp = Bitmap.createBitmap(px, w, h, Bitmap.Config.ARGB_8888)
                out += Cue.Builder()
                    .setBitmap(bmp)
                    .setPosition(c.getInt("x") / cw)
                    .setPositionAnchor(Cue.ANCHOR_TYPE_START)
                    .setLine(c.getInt("y") / ch, Cue.LINE_TYPE_FRACTION)
                    .setLineAnchor(Cue.ANCHOR_TYPE_START)
                    .setSize(w / cw)
                    .setBitmapHeight(h / ch)
                    .build()
            }
        }
        return CueGroup(out, 0)
    }

    /** "<i>a</i> b" → "a b" with "a" in italics. No other markup reaches here. */
    private fun styled(s: String): CharSequence {
        if (!s.contains("<i>")) return s
        val sb = SpannableStringBuilder()
        var at = 0
        var italicFrom = -1
        while (at < s.length) {
            when {
                s.startsWith("<i>", at) -> { if (italicFrom < 0) italicFrom = sb.length; at += 3 }
                s.startsWith("</i>", at) -> {
                    if (italicFrom >= 0 && sb.length > italicFrom) {
                        sb.setSpan(StyleSpan(Typeface.ITALIC), italicFrom, sb.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
                    }
                    italicFrom = -1
                    at += 4
                }
                else -> { sb.append(s[at]); at++ }
            }
        }
        if (italicFrom >= 0 && sb.length > italicFrom) {
            sb.setSpan(StyleSpan(Typeface.ITALIC), italicFrom, sb.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        }
        return sb
    }
}
