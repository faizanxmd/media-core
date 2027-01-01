package app.mediacore.common

import java.io.File

/** What a crash or a freeze left behind, as text: Android's own records, cut down to what tells the reason. */
internal object CrashText {
    /** The first cause of it, in a line. */
    fun line(e: Throwable): String {
        var root = e
        repeat(20) { root = root.cause?.takeIf { it !== root } ?: return@repeat }
        return root.toString().lineSequence().first()
    }

    /**
     * Of a freeze's trace, which lists hundreds of threads: what Android says about it, the main thread, and the
     * thread that holds the lock it waits for.
     */
    fun frozen(trace: String): String {
        val blocks = trace.replace("\r\n", "\n").split(Regex("\n\\s*\n")).map { it.trim('\n') }
        val main = blocks.firstOrNull { it.startsWith("\"main\"") } ?: return trace
        val subject = trace.lineSequence().firstOrNull { it.startsWith("Subject:") }
        val holder = Regex("held by thread (\\d+)").find(main)?.groupValues?.get(1)
        val other = holder?.let { n -> blocks.firstOrNull { it.startsWith("\"") && " tid=$n " in it.substringBefore('\n') } }
        return listOfNotNull(subject, main, other).joinToString("\n\n")
    }

    class Native(val message: String, val detail: String)

    /** Of a native crash's tombstone (AOSP, debuggerd/proto/tombstone.proto): the signal, and the stack that got it. */
    fun tombstone(bytes: ByteArray): Native? = runCatching {
        val all = Fields(bytes)
        val signal = all.part(10)
        val address = if (signal?.number(8) == 1L) " at 0x" + java.lang.Long.toHexString(signal.number(9)) else ""
        val code = signal?.text(4).orEmpty()
        val what = signal?.text(2).orEmpty().ifEmpty { "native crash" } + (if (code.isEmpty()) "" else " ($code)") + address
        val said = all.text(14)
        val thread = all.parts(16).firstOrNull { it.number(1) == all.number(6) }?.part(2)
        val frames = thread?.parts(4).orEmpty().take(64).mapIndexed { n, f ->
            val function = f.text(4).let { if (it.isEmpty()) "" else " ($it+${f.number(5)})" }
            val build = f.text(8).let { if (it.isEmpty()) "" else " (BuildId: $it)" }
            "#%02d pc %08x %s%s%s".format(n, f.number(1), File(f.text(6)).name, function, build)
        }
        if (signal == null && frames.isEmpty()) return null
        Native(
            listOf(what, said).filter { it.isNotEmpty() }.joinToString(": "),
            (listOf("Thread ${thread?.text(2).orEmpty()}") + frames).joinToString("\n"),
        )
    }.getOrNull()

    /** The fields of one protobuf message. */
    private class Fields(bytes: ByteArray, private var at: Int = 0, private val end: Int = bytes.size) {
        private val numbers = HashMap<Int, Long>()
        private val lists = HashMap<Int, MutableList<IntRange>>()
        private val bytes = bytes

        init {
            while (at < end) {
                val key = varint()
                val field = (key ushr 3).toInt()
                when ((key and 7).toInt()) {
                    0 -> numbers[field] = varint()
                    1 -> at += 8
                    2 -> {
                        val size = varint()
                        require(size in 0..(end - at).toLong())
                        lists.getOrPut(field) { mutableListOf() } += at until at + size.toInt()
                        at += size.toInt()
                    }
                    5 -> at += 4
                    else -> error("not a protobuf message")
                }
            }
        }

        private fun varint(): Long {
            var v = 0L
            for (shift in 0..63 step 7) {
                require(at < end)
                val b = bytes[at++].toLong()
                v = v or ((b and 0x7f) shl shift)
                if (b >= 0) return v
            }
            error("not a protobuf message")
        }

        fun number(field: Int) = numbers[field] ?: 0L
        fun text(field: Int) = lists[field]?.last()?.let { String(bytes, it.first, it.last + 1 - it.first) }.orEmpty()
        fun parts(field: Int) = lists[field].orEmpty().map { Fields(bytes, it.first, it.last + 1) }
        fun part(field: Int) = lists[field]?.last()?.let { Fields(bytes, it.first, it.last + 1) }
    }
}
