package app.mediacore.common

import org.json.JSONObject

data class Info(
    val res: String, val hdr: String, val mbps: Double, val audio: String, val vcodec: String,
    val tracks: List<String>, val subs: List<String>, val dur: Double, val fps: Double,
)

data class Person(val name: String, val role: String, val photo: String)

data class Meta(
    val title: String, val year: Int, val overview: String, val tagline: String,
    val poster: String, val backdrop: String, val logo: String, val still: String,
    val rating: Double, val genres: List<String>, val cast: List<Person>, val runtime: Int,
    val cert: String, val date: String, val studio: String,
    val director: List<String> = emptyList(), val music: List<String> = emptyList(), val creator: List<String> = emptyList(),
)

data class Watch(val pos: Long, val dur: Long, val watched: Boolean)

data class Item(
    val id: String, val type: String, val title: String, val year: Int,
    val showId: String, val show: String, val season: Int, val episode: Int,
    val added: Long, val size: Long, val count: Int, val unseen: Int,
    val info: Info?, val meta: Meta?, val watch: Watch?,
    val seasons: List<Item>, val episodes: List<Item>,
    val raw: JSONObject, // handed to the player as-is
) {
    val isEpisode get() = type == "episode"
    val isShow get() = type == "show"
    val displayTitle get() = meta?.title?.takeIf { it.isNotEmpty() && !isEpisode } ?: title
    val showTitle get() = show.ifEmpty { displayTitle }
    val displayYear get() = if (year > 0) year else meta?.year ?: 0
    val pos get() = watch?.pos ?: 0L
    val watched get() = watch?.watched == true
    val durMs: Long get() = watch?.dur?.takeIf { it > 0 } ?: ((info?.dur ?: 0.0) * 1000).toLong()
    /** What's left to watch, in ms, once it's been started; null when there's nothing to resume. */
    val left: Long? get() = (durMs - pos).takeIf { pos > 0 && !watched && it > 0 }
    val progress: Float get() = if (pos > 0 && durMs > 0) (pos.toFloat() / durMs).coerceIn(0f, 1f) else 0f
    val code get() = "S$season · E$episode"

    val poster get() = Api.img(meta?.poster, "w342")
    val backdrop get() = Api.img(meta?.backdrop, "w1280")
    /** The picture across a whole title page: 1280 px stretched over the screen goes soft, the 4K original is 3x the bytes. */
    val banner get() = Api.img(meta?.backdrop, "w1920")
    val logo get() = Api.img(meta?.logo, "w500")
    /** 16:9 picture for wide cards: an episode's still, else the backdrop. */
    val wide get() = Api.img(meta?.still?.ifEmpty { null }, "w780") ?: Api.img(meta?.backdrop, "w780")
    /** The same at a TV card's size: less to fetch and decode. */
    val wideSmall get() = Api.img(meta?.still?.ifEmpty { null }, "w500") ?: Api.img(meta?.backdrop, "w500")

    companion object {
        fun parse(j: JSONObject): Item = Item(
            id = j.optString("id"), type = j.optString("type"), title = j.optString("title"),
            year = j.optInt("year"), showId = j.optString("show_id"), show = j.optString("show"),
            season = j.optInt("season"), episode = j.optInt("episode"), added = j.optLong("added"),
            size = j.optLong("size"), count = j.optInt("count"), unseen = j.optInt("unseen"),
            info = j.optJSONObject("info")?.let {
                Info(
                    it.optString("res"), it.optString("hdr"), it.optDouble("mbps", 0.0), it.optString("audio"),
                    it.optString("vcodec"), it.optJSONArray("tracks").strings(), it.optJSONArray("subs").strings(),
                    it.optDouble("dur", 0.0), it.optDouble("fps", 0.0),
                )
            },
            meta = j.optJSONObject("meta")?.let { m ->
                Meta(
                    m.optString("title"), m.optInt("year"), m.optString("overview"), m.optString("tagline"),
                    m.optString("poster"), m.optString("backdrop"), m.optString("logo"), m.optString("still"),
                    m.optDouble("rating", 0.0), m.optJSONArray("genres").strings(),
                    m.optJSONArray("cast").objects().map { Person(it.optString("name"), it.optString("role"), it.optString("photo")) },
                    m.optInt("runtime"), m.optString("cert"), m.optString("date"), m.optString("studio"),
                    m.optJSONArray("director").strings(), m.optJSONArray("music").strings(), m.optJSONArray("creator").strings(),
                )
            },
            watch = j.optJSONObject("watch")?.let { Watch(it.optLong("pos"), it.optLong("dur"), it.optBoolean("watched")) },
            seasons = j.optJSONArray("seasons").objects().map(::parse),
            episodes = j.optJSONArray("episodes").objects().map(::parse),
            raw = j,
        )
    }
}

data class Download(val title: String, val state: String, val progress: Int, val speed: String, val eta: String)

data class Home(
    val cont: List<Item>, val recent: List<Item>, val movies: List<Item>, val shows: List<Item>,
    val downloads: List<Download>,
) {
    companion object {
        fun parse(j: JSONObject) = Home(
            j.optJSONArray("continue").objects().map(Item::parse),
            j.optJSONArray("recent").objects().map(Item::parse),
            j.optJSONArray("movies").objects().map(Item::parse),
            j.optJSONArray("shows").objects().map(Item::parse),
            j.optJSONArray("downloading").objects().map {
                Download(it.optString("title"), it.optString("state"), it.optInt("progress"), it.optString("speed"), it.optString("eta"))
            },
        )
    }
}

// ---------- formatting ----------

fun hm(ms: Long): String {
    val m = (ms / 60000).toInt()
    return if (m >= 60) "${m / 60}h ${m % 60}m" else "${m}m"
}

fun clock(ms: Long): String {
    val s = ms / 1000
    return if (s >= 3600) "%d:%02d:%02d".format(s / 3600, s / 60 % 60, s % 60) else "%d:%02d".format(s / 60, s % 60)
}

/** "2 h 17 min", "58 min" */
fun mins(ms: Long): String {
    val m = ((ms + 30_000) / 60000).toInt()
    return if (m >= 60) "${m / 60} h ${m % 60} min" else "$m min"
}

/** "2.1 GB", "640 MB". */
fun gb(bytes: Long): String = if (bytes >= 1e9) "%.1f GB".format(bytes / 1e9) else "%d MB".format((bytes / 1e6).toInt())
