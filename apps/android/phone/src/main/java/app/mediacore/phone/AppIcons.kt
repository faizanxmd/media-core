package app.mediacore.phone

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.PathFillType
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.addPathNodes
import androidx.compose.ui.unit.dp

/** Contour controls alongside the remaining Fluent System Icons. */
object AppIcons {
    val Menu: ImageVector by lazy { contour("Menu", 24f, L("M3 5.75H21M3 12H21M3 18.25H15", fill = false, w = 2.05f)) }
    val Sort: ImageVector by lazy { contour("Sort", 24f, L("M3.25 5H13M3.25 11H10M3.25 17H7M17 5V20M12.75 16L17 20.25L21.25 16", fill = false, w = 2.05f)) }
    val Play: ImageVector by lazy { contour("Play", 20f, L("M4.35 8.1C4.35 3.6 4.85 2.26 7.1 3.2Q12.28 5.45 16.1 8.48Q18 10 16.1 11.52Q12.28 14.55 7.1 16.8C4.85 17.74 4.35 16.4 4.35 11.9", fill = false, w = 1.85f)) }
    val Check: ImageVector by lazy { icon("Check", 24f, "m8.5 16.59-3.8-3.8a1 1 0 0 0-1.4 1.42l4.5 4.5a1 1 0 0 0 1.4 0l11-11a1 1 0 0 0-1.4-1.42L8.5 16.6Z") }
    val Quality: ImageVector by lazy { contour("Quality", 24f, L("M2.5 7H5M14 7H21.5M2.5 17H10M19 17H21.5M10.7 7A2.85 2.85 0 1 1 5 7A2.85 2.85 0 1 1 10.7 7ZM19 17A2.85 2.85 0 1 1 13.3 17A2.85 2.85 0 1 1 19 17Z", fill = false, w = 2.05f)) }
    val Audio: ImageVector by lazy { contour("Audio", 20f, L("M1.5 10H3C5.5 10 5 4 6.65 4S8.85 16 10.65 16S12.1 7 13.7 7S15.05 10 16.75 10H18.5", fill = false, w = 1.8f)) }
    val Subtitles: ImageVector by lazy { contour("Subtitles", 20f, L("M2 10C2 4.3 2.88 3.75 10 3.75S18 4.3 18 10S17.12 16.25 10 16.25S2 15.7 2 10ZM5.5 8.9H14.5M5.5 12.4H7.25M10.5 12.4H14.5", fill = false, w = 1.65f)) }
    val AspectFill: ImageVector by lazy { icon("AspectFill", 24f, "M4 9V5a1 1 0 0 1 1-1h4a1 1 0 1 1 0 2H6v3a1 1 0 1 1-2 0Zm16 0V5a1 1 0 0 0-1-1h-4a1 1 0 1 0 0 2h3v3a1 1 0 1 0 2 0ZM4 15v4a1 1 0 0 0 1 1h4a1 1 0 1 0 0-2H6v-3a1 1 0 1 0-2 0Zm16 0v4a1 1 0 0 1-1 1h-4a1 1 0 1 1 0-2h3v-3a1 1 0 1 1 2 0Z") }
    val AspectFit: ImageVector by lazy { icon("AspectFit", 24f, "M9 4a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1H5a1 1 0 1 1 0-2h3V5a1 1 0 0 1 1-1Zm6 0a1 1 0 0 0-1 1v4a1 1 0 0 0 1 1h4a1 1 0 1 0 0-2h-3V5a1 1 0 0 0-1-1ZM9 20a1 1 0 0 0 1-1v-4a1 1 0 0 0-1-1H5a1 1 0 1 0 0 2h3v3a1 1 0 0 0 1 1Zm6 0a1 1 0 0 1-1-1v-4a1 1 0 0 1 1-1h4a1 1 0 1 1 0 2h-3v3a1 1 0 0 1-1 1Z") }
    val Episodes: ImageVector by lazy { contour("Episodes", 24f, L("M3 10C3 4 4 3.3 11 3.3S19 4 19 10S18 16.7 11 16.7S3 16 3 10ZM7.2 20.2H16Q22 20.2 22 14.25V8.5", fill = false, w = 2.05f), L("M9.25 7.45Q9.25 6.45 10.3 7.1L14 9.4Q14.95 10 14 10.6L10.3 12.9Q9.25 13.55 9.25 12.55Z", fill = false, w = 1.8f)) }
    val Refresh: ImageVector by lazy { icon("Refresh", 24f, "M5 12a7 7 0 0 1 10.6-6H15a1 1 0 1 0 0 2h3a1 1 0 0 0 1-1V4a1 1 0 1 0-2 0v.52a9 9 0 1 0 3.93 6.36 1 1 0 1 0-1.98.24A7 7 0 1 1 5 12Z") }
    val Close: ImageVector by lazy { icon("Close", 24f, "M4.2097 4.3871L4.29289 4.29289C4.65338 3.93241 5.22061 3.90468 5.6129 4.2097L5.70711 4.29289L12 10.585L18.2929 4.29289C18.6834 3.90237 19.3166 3.90237 19.7071 4.29289C20.0976 4.68342 20.0976 5.31658 19.7071 5.70711L13.415 12L19.7071 18.2929C20.0676 18.6534 20.0953 19.2206 19.7903 19.6129L19.7071 19.7071C19.3466 20.0676 18.7794 20.0953 18.3871 19.7903L18.2929 19.7071L12 13.415L5.70711 19.7071C5.31658 20.0976 4.68342 20.0976 4.29289 19.7071C3.90237 19.3166 3.90237 18.6834 4.29289 18.2929L10.585 12L4.29289 5.70711C3.93241 5.34662 3.90468 4.77939 4.2097 4.3871L4.29289 4.29289L4.2097 4.3871Z") }

    // ---------- the v4 line set (notes/phone-mockups.html): 24-unit strokes, filled twins for the active tab ----------
    private const val HOME = "M4 10.4 12 4l8 6.4V19a1 1 0 0 1-1 1h-4.25v-5.5h-5.5V20H5a1 1 0 0 1-1-1z"
    val NavHome: ImageVector by lazy { line("NavHome", L(HOME)) }
    val NavHomeOn: ImageVector by lazy { line("NavHomeOn", L(HOME, fill = true)) }
    val NavDownloads: ImageVector by lazy { line("NavDownloads", L("M12 4v11m0 0-4.5-4.5M12 15l4.5-4.5M5 19.5h14")) }
    val NavDownloadsOn: ImageVector by lazy {
        line("NavDownloadsOn", L("M12 4v8.5", w = 2.4f), L("M7 10.6h10L12 16z", fill = true, w = 1.4f), L("M5.9 18.3h12.2a1.3 1.3 0 0 1 0 2.6H5.9a1.3 1.3 0 0 1 0-2.6z", fill = true, w = 0f))
    }
    val NavManage: ImageVector by lazy { line("NavManage", L("M4.5 7h9.5M18.5 7h1M4.5 17h1.5M10.5 17h9"), L(circle(16.2f, 7f, 2.2f)), L(circle(8.2f, 17f, 2.2f))) }
    val NavManageOn: ImageVector by lazy {
        line("NavManageOn", L("M4.5 7h9M19 7h.5M4.5 17h1M11 17h8.5", w = 2.2f), L(circle(16.2f, 7f, 2.7f), fill = true), L(circle(8.2f, 17f, 2.7f), fill = true))
    }
    val PlayFill: ImageVector by lazy { line("PlayFill", L("M7.5 5.2v13.6a.6.6 0 0 0 .9.5l11-6.8a.6.6 0 0 0 0-1L8.4 4.7a.6.6 0 0 0-.9.5z", fill = true, w = 0f)) }
    val PauseLine: ImageVector by lazy { line("PauseLine", L("M8.5 5.5v13M15.5 5.5v13")) }
    val X: ImageVector by lazy { line("X", L("M6.5 6.5l11 11M17.5 6.5l-11 11")) }
    val Plus: ImageVector by lazy { line("Plus", L("M12 5v14M5 12h14", w = 2.2f)) }
    val CheckLine: ImageVector by lazy { line("CheckLine", L("m5 12.5 4.5 4.5L19 7.5", w = 2.1f)) }
    val ReplayLine: ImageVector by lazy { line("ReplayLine", L("M4.5 12a7.5 7.5 0 1 0 2.2-5.3M4.5 4.5v4h4")) }
    val Watched: ImageVector by lazy { line("Watched", L(circle(12f, 12f, 8.2f)), L("m8.3 12.2 2.5 2.5 4.9-5")) }
    val InfoLine: ImageVector by lazy { line("InfoLine", L(circle(12f, 12f, 8.2f)), L("M12 11v5.2M12 7.9v.1")) }
    val More: ImageVector by lazy { line("More", L(circle(12f, 5.5f, 1.7f), fill = true, w = 0f), L(circle(12f, 12f, 1.7f), fill = true, w = 0f), L(circle(12f, 18.5f, 1.7f), fill = true, w = 0f)) }
    val BackLine: ImageVector by lazy { contour("BackLine", 24f, L("M10 4.75L3.9 10.85Q2.75 12 3.9 13.15L10 19.25M3.65 12H20.8", fill = false, w = 2.05f)) }
    val SearchLine: ImageVector by lazy { contour("SearchLine", 24f, L("M18 10.4A7.6 7.6 0 1 1 2.8 10.4A7.6 7.6 0 1 1 18 10.4ZM18.4 18.4L21.35 21.35", fill = false, w = 2.05f)) }
    val Chevron: ImageVector by lazy { line("Chevron", L("m9.5 6 6 6-6 6")) }
    val DownloadLine: ImageVector by lazy { contour("DownloadLine", 24f, L("M12 2.75V14.9M7 10.6L10.8 14.4Q12 15.6 13.2 14.4L17 10.6M3.45 16.25C3.45 20 4.7 20.65 12 20.65S20.55 20 20.55 16.25", fill = false, w = 2.05f)) }

    /** One part of a line icon: stroked (width [w]) and/or filled. */
    private class L(val d: String, val fill: Boolean = false, val w: Float = 1.7f)

    private fun circle(cx: Float, cy: Float, r: Float) = "M${cx - r} ${cy}a$r $r 0 1 0 ${2 * r} 0a$r $r 0 1 0 ${-2 * r} 0z"

    private fun line(name: String, vararg parts: L) = contour(name, 24f, *parts)

    private fun contour(name: String, box: Float, vararg parts: L): ImageVector =
        ImageVector.Builder(name, 24.dp, 24.dp, box, box).apply {
            parts.forEach { p ->
                addPath(
                    addPathNodes(p.d),
                    fill = if (p.fill) SolidColor(Color.Black) else null,
                    stroke = if (p.w > 0f) SolidColor(Color.Black) else null,
                    strokeLineWidth = p.w,
                    strokeLineCap = StrokeCap.Round,
                    strokeLineJoin = StrokeJoin.Round,
                )
            }
        }.build()

    /** A path starting with "!" fills even-odd. */
    private fun icon(name: String, box: Float, vararg paths: String): ImageVector =
        ImageVector.Builder(name, 24.dp, 24.dp, box, box).apply {
            paths.forEach { p ->
                val odd = p.startsWith("!")
                addPath(addPathNodes(p.removePrefix("!")), fill = SolidColor(Color.Black), pathFillType = if (odd) PathFillType.EvenOdd else PathFillType.NonZero)
            }
        }.build()
}
