package com.flyster67.flyplayer.playback

import com.flyster67.flyplayer.data.Track
import java.util.Random

object FisherYatesShuffle {
    fun shuffledOrder(size: Int, anchorIndex: Int = -1, random: Random = Random()): IntArray {
        if (size <= 0) return IntArray(0)
        val order = IntArray(size) { it }
        for (index in order.lastIndex downTo 1) {
            val other = random.nextInt(index + 1)
            val item = order[index]
            order[index] = order[other]
            order[other] = item
        }
        if (anchorIndex in order.indices) {
            val anchorPosition = order.indexOf(anchorIndex)
            order[anchorPosition] = order[0]
            order[0] = anchorIndex
        }
        return order
    }
}

class UpNextQueue {
    private val queue = mutableListOf<Track>()
    val items: List<Track> get() = queue.toList()

    fun enqueueNext(track: Track) { queue.add(0, track) }
    fun enqueueEnd(track: Track) { queue.add(track) }
    fun popNext(): Track? = if (queue.isEmpty()) null else queue.removeAt(0)

    fun move(from: Int, to: Int) {
        if (from in queue.indices && to in queue.indices && from != to) {
            val item = queue.removeAt(from)
            queue.add(to, item)
        }
    }

    fun removeAt(index: Int) { if (index in queue.indices) queue.removeAt(index) }
    fun clear() { queue.clear() }
    fun isEmpty(): Boolean = queue.isEmpty()
}
