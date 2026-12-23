package app.mediacore.common

/** What one press of Play lines up: the [items] in order, the one to start on, and the show's logo if it has one. */
class Lineup private constructor(val items: List<Item>, val index: Int, val logo: String?) {
    companion object {
        /** Just [item]: a film, or a copy on this phone, which mustn't wait for the server. */
        fun only(item: Item) = Lineup(listOf(item), 0, null)

        /**
         * [item], and for an episode the rest of its show in viewing order (the server puts specials last). [show] is
         * its show when it's already on screen, else the server is asked; without it, the episode plays alone.
         */
        suspend fun of(item: Item, show: Item? = null): Lineup {
            if (!item.isEpisode) return only(item)
            val whole = show ?: runCatching { Item.parse(Api.get("/api/v1/item/${item.showId}").getJSONObject("item")) }.getOrNull()
            val episodes = whole?.seasons.orEmpty().flatMap { it.episodes }
            val i = episodes.indexOfFirst { it.id == item.id }
            return if (i < 0) Lineup(listOf(item), 0, whole?.logo) else Lineup(episodes, i, whole?.logo)
        }
    }
}
