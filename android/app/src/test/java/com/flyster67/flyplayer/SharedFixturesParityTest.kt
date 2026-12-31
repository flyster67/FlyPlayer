package com.flyster67.flyplayer

import android.net.Uri
import com.flyster67.flyplayer.data.ImportText
import com.flyster67.flyplayer.data.Jam
import com.flyster67.flyplayer.data.JamEvent
import com.flyster67.flyplayer.data.JamInbox
import com.flyster67.flyplayer.data.JamPayload
import com.flyster67.flyplayer.data.Lyrics
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.Playlist
import com.flyster67.flyplayer.data.ShareCode
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.isRtlText
import com.flyster67.flyplayer.data.isRtlTrack
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.io.File
import java.util.Base64

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class SharedFixturesParityTest {
    private val fixtures = listOf(File("../test_fixtures"), File("../../test_fixtures"), File("test_fixtures"))
        .first { it.isDirectory }

    private fun fixture(name: String): JSONObject =
        JSONObject(File(fixtures, "$name.json").readText(Charsets.UTF_8))

    private fun JSONArray.objects(): List<JSONObject> = (0 until length()).map { getJSONObject(it) }

    private fun JSONArray.strings(): List<String> = (0 until length()).map { getString(it) }

    private fun payload(json: JSONObject): JamPayload {
        val parsed = JamPayload.fromJson(json.toString())
        assertNotNull(parsed)
        return requireNotNull(parsed)
    }

    @Test
    fun gp1ShareCodes() {
        val data = fixture("gp1_share_codes")
        val matched = data.getJSONObject("matched_local")
        val unmatched = data.getJSONObject("unmatched_local")
        val directory = File(System.getProperty("java.io.tmpdir"))
        val file = File.createTempFile("fixture-parity-gp1-", ".mp3", directory)
        try {
            file.writeText(matched.getString("content"), Charsets.UTF_8)
            val context = RuntimeEnvironment.getApplication()
            fun fingerprint(track: Track): Pair<Long, String> = ShareCode.fingerprint(context, Uri.parse(track.url))
            val local = Track(
                matched.getString("id"), matched.getString("title"), "", Uri.fromFile(file).toString(),
                "", 0, Track.SOURCE_LOCAL, matched.getLong("byte_size"),
            )
            assertEquals(matched.getLong("byte_size"), file.length())
            assertEquals(matched.getLong("byte_size") to matched.getString("expected_fingerprint"), fingerprint(local))
            val remote = data.getJSONArray("remote_tracks").objects().map { track ->
                Track(
                    track.getString("id"), track.getString("title"), track.getString("artist"),
                    track.getString("url"), track.getString("art_url"), track.getInt("duration"),
                    track.getString("source"),
                )
            }
            val missing = local.copy(
                id = "missing", title = unmatched.getString("title"),
                url = data.getString("forbidden_path_fragment"), sizeBytes = unmatched.getLong("byte_size"),
            )
            val code = ShareCode.encodeWithFingerprints(
                Playlist("fixture", data.getString("playlist_name"), remote + local + missing),
            ) { track ->
                if (track == missing) unmatched.getLong("byte_size") to unmatched.getString("fingerprint")
                else fingerprint(track)
            }
            assertTrue(code.startsWith("GP1:"))
            val json = String(Base64.getUrlDecoder().decode(code.removePrefix("GP1:")), Charsets.UTF_8)
            assertFalse(json.contains(data.getString("forbidden_path_fragment")))
            assertFalse(json.contains(file.absolutePath))
            assertFalse(json.contains(local.url))
            val entries = JSONArray(json).getJSONArray(1)
            assertEquals(remote.size + 2, entries.length())
            assertEquals(matched.getLong("byte_size"), entries.getJSONArray(2).getLong(7))
            assertEquals(matched.getString("expected_fingerprint"), entries.getJSONArray(2).getString(8))
            val decoded = ShareCode.decodeWithFingerprints(code, listOf(local)) { fingerprint(it).second }
            assertEquals(data.getString("playlist_name"), decoded.name)
            assertEquals(remote + local, decoded.tracks)
            assertEquals(listOf(unmatched.getString("expected_sanitized_name")), decoded.skipped)
        } finally {
            assertTrue(file.delete())
        }
    }

    @Test
    fun urlListImport() {
        val data = fixture("url_list_import")
        val valid = data.getJSONObject("valid_list_case")
        val urls = valid.getJSONArray("url_list").strings()
        assertEquals(urls, ImportText.parseUrlLines(valid.getString("raw")))
        assertEquals(ImportText.UrlList(urls), ImportText.classify(valid.getString("raw")))
        val duplicate = data.getJSONObject("duplicate_pair_case")
        val single = duplicate.getString("single_url")
        assertEquals(listOf(single), ImportText.parseUrlLines(duplicate.getString("raw")))
        assertEquals(ImportText.Url(single), ImportText.classify(duplicate.getString("raw")))
        data.getJSONArray("rejected_cases").objects().forEach { rejected ->
            val raw = rejected.getString("raw")
            assertNull(raw, ImportText.parseUrlLines(raw))
            assertFalse(raw, ImportText.classify(raw) is ImportText.UrlList)
        }
        val maximum = data.getInt("max_urls")
        val capped = (0 until maximum).map { data.getString("cap_template_prefix") + it }
        assertEquals(capped, ImportText.parseUrlLines(capped.joinToString("\n")))
        assertEquals(ImportText.UrlList(capped), ImportText.classify(capped.joinToString("\n")))
        val oversized = (capped + (data.getString("cap_template_prefix") + maximum)).joinToString("\n")
        val parseError = assertThrows(IllegalArgumentException::class.java) { ImportText.parseUrlLines(oversized) }
        val classifyError = assertThrows(IllegalArgumentException::class.java) { ImportText.classify(oversized) }
        assertTrue(parseError.message.orEmpty().contains(maximum.toString()))
        assertTrue(classifyError.message.orEmpty().contains(maximum.toString()))
    }

    @Test
    fun jamFrames() {
        val data = fixture("jam_frames")
        val code = data.getString("room_code")
        assertEquals(code, Jam.parseJamCode(code))
        assertEquals(code, Jam.parseJamCode("flyplayer://jam/$code"))
        assertEquals(data.getString("expected_topic"), Jam.jamTopic(code))
        val local = payload(data.getJSONObject("local_track_payload"))
        val wire = JSONObject(local.toCompactJson())
        val expectedWire = data.getJSONObject("expected_local_wire")
        assertEquals(expectedWire.keys().asSequence().toSet(), wire.keys().asSequence().toSet())
        expectedWire.keys().forEach { key ->
            val expected = expectedWire.get(key)
            val actual = wire.get(key)
            if (expected is Double && actual is Number) {
                assertEquals(key, expected, actual.toDouble(), 0.0)
            } else {
                assertEquals(key, expected, actual)
            }
        }
        assertEquals(payload(expectedWire), payload(wire))
        data.getJSONArray("drift_cases").objects().forEach { case ->
            val host = data.getJSONObject(case.getString("host"))
            val frame = payload(host)
            assertEquals(host.getString("track_url"), frame.trackUrl)
            assertEquals(host.getString("title"), frame.title)
            assertEquals(host.getString("artist"), frame.artist)
            assertEquals(host.getString("source"), frame.source)
            assertEquals(host.getBoolean("paused"), frame.paused)
            assertEquals(host.getDouble("pos_secs"), frame.posSecs, 0.0)
            assertEquals(host.getLong("updated_at_ms"), frame.updatedAtMs)
            assertEquals(host.getString("host_name"), frame.hostName)
            val target = Jam.computeTargetPosition(frame, case.getLong("now_ms"))
            assertEquals(case.getDouble("expected_target_pos"), target, 0.000001)
            assertEquals(case.getBoolean("expected_should_nudge"), Jam.shouldNudgeSeek(case.getDouble("current_pos"), target))
        }
        val ordering = data.getJSONObject("timestamp_ordering")
        val queued = mutableListOf<() -> Unit>()
        val delivered = mutableListOf<JamEvent>()
        val inbox = JamInbox(dispatch = { queued.add(it) }, deliver = { _, event -> delivered.add(event) })
        val frames = ordering.getJSONArray("frames").objects().map(::payload)
        frames.forEach { inbox(JamEvent.State(it)) }
        assertEquals(1, queued.size)
        queued.single().invoke()
        assertEquals(1, delivered.size)
        val winner = (delivered.single() as JamEvent.State).payload
        assertEquals(ordering.getLong("expected_winner_updated_at_ms"), winner.updatedAtMs)
        assertEquals(frames.single { it.updatedAtMs == winner.updatedAtMs }, winner)
    }

    @Test
    fun soundcloudEdgeCases() {
        val data = fixture("soundcloud_edge_cases")
        listOf("full_progressive_over_preview", "full_hls_over_preview").forEach { key ->
            val case = data.getJSONObject(key)
            assertEquals(case.getString("expected_url"), Online.selectSoundCloudTranscoding(case.getJSONObject("resolve_json").toString())?.url)
        }
        val collection = data.getJSONObject("blocked_and_stub_collection")
        val page = Online.parseSoundCloudTracksPage(collection.getJSONObject("collection_json").toString())
        assertEquals(collection.getJSONArray("expected_urls").strings(), page.tracks.map { it.url })
        val set = Online.parseSoundCloudSetJson(collection.getJSONObject("set_json").toString())
        assertEquals(collection.getString("expected_set_title"), set.title)
        assertEquals(collection.getJSONArray("expected_set_urls").strings(), set.tracks.map { it.url })
        assertEquals(collection.getInt("expected_set_skipped"), set.skippedCount)
        val classification = data.getJSONObject("set_url_classification")
        classification.getJSONArray("valid_set_urls").strings().forEach { url ->
            assertEquals(ImportText.SoundCloudSet(url), ImportText.classify(url))
        }
        classification.getJSONArray("non_set_urls").strings().forEach { url ->
            assertFalse(url, ImportText.classify(url) is ImportText.SoundCloudSet)
        }
    }

    @Test
    fun youtubeContinuations() {
        val data = fixture("youtube_continuations")
        val page1 = data.getJSONObject("page1_json").toString()
        val page2 = data.getJSONObject("page2_json").toString()
        val parsed = Online.parseInnertubePlaylistPage(page1)
        assertEquals(data.getString("expected_title"), parsed.title)
        assertEquals(data.getInt("expected_page1_skipped"), parsed.skippedCount)
        assertEquals(data.getString("expected_page1_token"), parsed.continuationToken)
        val tokens = mutableListOf<String?>()
        val collected = Online.collectInnertubePlaylist("fixture") { token ->
            tokens.add(token)
            when (token) {
                null -> page1
                data.getString("expected_page1_token") -> page2
                else -> error("Unexpected continuation: $token")
            }
        }
        assertEquals(listOf(null, data.getString("expected_page1_token")), tokens)
        assertEquals(data.getString("expected_title"), collected.title)
        assertEquals(data.getJSONArray("expected_deduped_ids").strings(), collected.tracks.map { it.id })
        val cap = data.getJSONObject("cap_case")
        fun capPage(start: Int, continuation: String?): String {
            val items = JSONArray()
            repeat(cap.getInt("page_size")) { offset ->
                val id = cap.getString("id_prefix") + (start + offset).toString().padStart(7, '0')
                items.put(JSONObject().put("playlistVideoRenderer", JSONObject()
                    .put("videoId", id).put("title", JSONObject().put("simpleText", id))))
            }
            if (continuation != null) {
                items.put(JSONObject().put("continuationItemRenderer", JSONObject()
                    .put("continuationEndpoint", JSONObject().put("continuationCommand", JSONObject().put("token", continuation)))))
            }
            return JSONObject().put("contents", items).toString()
        }
        val capTokens = mutableListOf<String?>()
        val capped = Online.collectInnertubePlaylist("fixture") { token ->
            capTokens.add(token)
            when (token) {
                null -> capPage(0, data.getString("expected_page1_token"))
                data.getString("expected_page1_token") -> capPage(cap.getInt("second_page_start"), null)
                else -> error("Unexpected continuation: $token")
            }
        }
        assertEquals(listOf(null, data.getString("expected_page1_token")), capTokens)
        assertEquals(cap.getInt("expected_count"), capped.tracks.size)
        assertEquals(cap.getInt("expected_count"), capped.tracks.map { it.id }.toSet().size)
        assertEquals(cap.getString("expected_last_id"), capped.tracks.last().id)
    }

    @Test
    fun lyricsAndRtl() {
        val data = fixture("lyrics_and_rtl")
        data.getJSONArray("clean_metadata_cases").objects().forEach { case ->
            assertEquals(
                case.getString("expected_title") to case.getString("expected_artist"),
                Lyrics.cleanTrackMetadata(case.getString("title"), case.getString("artist")),
            )
        }
        val lines = Lyrics.parseLrc(data.getString("lrc_sample"))
        val expectedLines = data.getJSONArray("expected_lines").objects()
        assertEquals(expectedLines.size, lines.size)
        expectedLines.zip(lines).forEach { (expected, line) ->
            assertEquals(expected.getDouble("time_secs"), line.timeSec, 0.000001)
            assertEquals(expected.getString("text"), line.text)
            assertEquals(expected.getBoolean("is_rtl"), line.isRtl)
        }
        data.getJSONArray("active_index_cases").objects().forEach { case ->
            assertEquals(case.getInt("expected_index"), Lyrics.activeLineIndex(lines, case.getDouble("position_secs")))
        }
        data.getJSONArray("rtl_text_cases").objects().forEach { case ->
            assertEquals(case.getBoolean("expected"), isRtlText(case.getString("text")))
        }
        data.getJSONArray("rtl_track_cases").objects().forEach { case ->
            assertEquals(case.getBoolean("expected"), isRtlTrack(case.getString("title"), case.getString("artist")))
        }
    }
}
