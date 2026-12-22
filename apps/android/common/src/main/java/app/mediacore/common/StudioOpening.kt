package app.mediacore.common

import android.animation.ValueAnimator
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.nativeCanvas
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.platform.LocalContext
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.min
import kotlin.math.pow

/** The destination is live underneath the lens, including pairing and profile selection. */
@Composable
fun StudioOpening(enabled: Boolean, content: @Composable () -> Unit) {
    var showing by remember { mutableStateOf(enabled && ValueAnimator.areAnimatorsEnabled()) }
    Box(Modifier.fillMaxSize().onPreviewKeyEvent { event ->
        if (showing && event.type == KeyEventType.KeyDown) {
            showing = false
            true
        } else false
    }) {
        content()
        if (showing) OpeningFilm { showing = false }
    }
}

/** Milliseconds from launch. One schedule for Android, Mac and the manager (brand/README.md). */
private object Studio {
    const val INK = 200f
    const val PUSH_IN = 360f
    const val PUSH_OUT = 980f
    const val LETTERS_IN = 400f
    const val LETTERS_OUT = 780f
    const val FILM_IN = 760f
    const val FILM_OUT = 1340f
    const val THROUGH_IN = 1160f
    const val HOLE_IN = 1240f
    const val END = 1700
}

private fun ease(t: Float, start: Float, end: Float): Float {
    val u = ((t - start) / (end - start)).coerceIn(0f, 1f)
    return u * u * (3f - 2f * u)
}

@Composable
private fun OpeningFilm(done: () -> Unit) {
    val resources = LocalContext.current.resources
    val accent = remember { Brand.accent }
    // the wordmark and lens are a few MB each: decoded off the UI thread, so the first frame isn't held up.
    // Until then the screen is the plain dark fill; empty means they couldn't be read, and the film is skipped.
    val art by produceState<List<Bitmap>?>(null, accent) {
        value = withContext(Dispatchers.Default) {
            runCatching {
                listOf(accent.logo, accent.lens).map { id -> BitmapFactory.decodeResource(resources, id).apply { prepareToDraw() } }
            }.getOrNull() ?: emptyList()
        }
    }
    val paint = remember { Paint(Paint.ANTI_ALIAS_FLAG or Paint.FILTER_BITMAP_FLAG) }
    val path = remember { Path() }
    val rect = remember { RectF() }
    val clock = remember { Animatable(0f) }
    LaunchedEffect(art) {
        val pics = art ?: return@LaunchedEffect // still decoding: the clock waits, so no part of the film is lost
        if (pics.size == 2) clock.animateTo(Studio.END.toFloat(), tween(Studio.END, easing = LinearEasing))
        done()
    }
    // Its own layer: each frame re-records only this canvas, never the live screen underneath.
    // The clock is read in the draw phase, so frames skip composition and layout.
    Canvas(Modifier.fillMaxSize().graphicsLayer().pointerInput(Unit) { detectTapGestures { done() } }) {
        if (size.minDimension <= 0f) return@Canvas
        val pics = art
        if (pics == null || pics.size < 2) {
            drawContext.canvas.nativeCanvas.drawColor(0xff0c0d10.toInt())
            return@Canvas
        }
        val word = pics[0]
        val lens = pics[1]
        val t = clock.value
        val push = ease(t, Studio.PUSH_IN, Studio.PUSH_OUT)
        val through = ease(t, Studio.THROUGH_IN, Studio.END.toFloat())
        val width = min(size.width * .69f, size.height * 1.04f)
        val start = width * 47f / 998f
        val stop = size.minDimension * .318f
        val end = hypot(center.x, center.y)
        val radius = start * (stop / start).pow(push) * (end * 1.4f / stop).pow(through)
        val x = center.x + width * (727f - 499f) / 998f * (1 - push)
        val y = center.y
        val canvas = drawContext.canvas.nativeCanvas
        canvas.save()
        // Cut through the image without clearing the Activity's framebuffer.
        if (t > Studio.HOLE_IN) {
            path.rewind()
            path.addCircle(x, y, end * ease(t, Studio.HOLE_IN, Studio.END.toFloat()), Path.Direction.CW)
            canvas.clipOutPath(path)
        }
        canvas.drawColor(0xff0c0d10.toInt())
        canvas.translate(x, y)
        val ink = ease(t, 0f, Studio.INK)
        val letters = ink * (1 - ease(t, Studio.LETTERS_IN, Studio.LETTERS_OUT))
        if (letters > 0f) {
            val u = radius / 47f
            paint.alpha = (letters * 255).toInt()
            rect.set(-727*u, -59*u, 271*u, 59*u)
            canvas.drawBitmap(word, null, rect, paint)
        }
        // Horizon's artboard is 210 units. The glass ends at 100 and the film at 90.
        val r = radius * 1.05f
        rect.set(-r, -r, r, r)
        paint.alpha = (ink * 255).toInt()
        canvas.drawBitmap(lens, null, rect, paint)
        canvas.scale(radius * .009f, radius * .009f)
        // Four 26-unit pitches in one glide, so the holes never stop between steps.
        val travel = 104 * ease(t, Studio.FILM_IN, Studio.FILM_OUT)
        paint.color = accent.film
        for (i in -3..7) {
            val dx = i * 26f - travel
            val fade = 1 - ease(abs(dx), 52f, 70f)
            if (fade <= 0f) continue
            paint.alpha = (255 * ink * fade * (.49f - .07f * abs(dx) / 52f)).toInt()
            for (j in -1..1 step 2) {
                val dy = 64f * j
                canvas.drawRoundRect(dx - 5.7f, dy - 3.6f, dx + 5.7f, dy + 3.6f, 1.8f, 1.8f, paint)
            }
        }
        canvas.restore()
    }
}
