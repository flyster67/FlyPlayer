package com.flyster67.flyplayer

import com.flyster67.flyplayer.data.ImportText
import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.OnlineSource
import com.flyster67.flyplayer.data.Playlist
import com.flyster67.flyplayer.data.PlaylistSortMode
import com.flyster67.flyplayer.data.ShareCode
import com.flyster67.flyplayer.data.SpotifyPort
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.ui.computeSliderFraction
import com.flyster67.flyplayer.ui.resolvePlaylist
import com.flyster67.flyplayer.ui.searchPageKey
import com.flyster67.flyplayer.ui.visiblePlaylistTracks
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class ParityV161UnitTest {

    @Test
    fun sliderFractionMapsLeftToRightMonotonicallyAndClamps() {
        assertEquals(0f, computeSliderFraction(0f, 300), 0.0001f)
        assertEquals(0.25f, computeSliderFraction(75f, 300), 0.0001f)
        assertEquals(0.5f, computeSliderFraction(150f, 300), 0.0001f)
        assertEquals(1f, computeSliderFraction(300f, 300), 0.0001f)
        assertEquals(0f, computeSliderFraction(-42f, 300), 0.0001f)
        assertEquals(1f, computeSliderFraction(420f, 300), 0.0001f)
        assertEquals(0f, computeSliderFraction(0f, 0), 0.0001f)
        assertEquals(1f, computeSliderFraction(10f, 0), 0.0001f)
    }

    @Test
    fun playlistReactiveLookupMatchesCountAfterCreateAndAdd() {
        val t1 = Track("id-1", "Beta Song", "Artist B", "https://youtu.be/1", "", 210, Track.SOURCE_YOUTUBE)
        val t2 = Track("id-2", "Alpha Song", "Artist A", "https://youtu.be/2", "", 120, Track.SOURCE_YOUTUBE)

        val created = Playlist("pl-1", "Gym Mix", emptyList())
        var playlists = listOf(created)
        assertEquals(0, visiblePlaylistTracks(playlists, created.id).size)

        // Emit updated immutable playlist list as PlayerViewModel.addToPlaylist does
        playlists = playlists.map { if (it.id == created.id) it.copy(tracks = it.tracks + t1) else it }
        playlists = playlists.map { if (it.id == created.id) it.copy(tracks = it.tracks + t2) else it }

        val live = resolvePlaylist(playlists, created.id)
        assertNotNull(live)
        assertEquals(2, live!!.tracks.size)

        val openOrder = visiblePlaylistTracks(playlists, created.id, PlaylistSortMode.Order)
        assertEquals(live.tracks.size, openOrder.size)
        assertEquals(listOf("id-1", "id-2"), openOrder.map { it.id })

        val openByTitle = visiblePlaylistTracks(playlists, created.id, PlaylistSortMode.Title)
        assertEquals(live.tracks.size, openByTitle.size)
        assertEquals(listOf("id-2", "id-1"), openByTitle.map { it.id })

        val openByDuration = visiblePlaylistTracks(playlists, created.id, PlaylistSortMode.Duration)
        assertEquals(listOf("id-2", "id-1"), openByDuration.map { it.id })

        // Missing/deleted playlist safely resolves to null / empty list
        assertNull(resolvePlaylist(playlists, "deleted-id"))
        assertTrue(visiblePlaylistTracks(playlists, "deleted-id").isEmpty())
    }

    @Test
    fun youtubeContinuationParsesWrappedItemSectionAndDeduplicates() {
        val page2Json = """
            {
              "onResponseReceivedCommands": [
                {
                  "appendContinuationItemsAction": {
                    "continuationItems": [
                      {
                        "itemSectionRenderer": {
                          "contents": [
                            {
                              "videoRenderer": {
                                "videoId": "vidPage2A",
                                "title": {"runs": [{"text": "Second Page Track A"}]},
                                "ownerText": {"runs": [{"text": "Artist A"}]},
                                "lengthText": {"simpleText": "3:15"}
                              }
                            },
                            {
                              "videoRenderer": {
                                "videoId": "vidPage2A",
                                "title": {"runs": [{"text": "Duplicate Of Track A"}]},
                                "ownerText": {"runs": [{"text": "Artist A"}]},
                                "lengthText": {"simpleText": "3:15"}
                              }
                            },
                            {
                              "videoRenderer": {
                                "videoId": "vidPage2B",
                                "title": {"simpleText": "Second Page Track B"},
                                "ownerText": {"simpleText": "Artist B"},
                                "lengthText": {"simpleText": "4:05"}
                              }
                            }
                          ]
                        }
                      },
                      {
                        "continuationItemRenderer": {
                          "continuationEndpoint": {
                            "continuationCommand": {
                              "token": "NEXT_CONT_TOKEN_PAGE_3"
                            }
                          }
                        }
                      }
                    ]
                  }
                }
              ]
            }
        """.trimIndent()

        val parsed = Online.parseInnertubeSearchJson(page2Json, maxTracks = 20)
        assertNotNull(parsed)
        val (tracks, nextToken) = parsed!!
        assertEquals(listOf("vidPage2A", "vidPage2B"), tracks.map { it.id })
        assertEquals("NEXT_CONT_TOKEN_PAGE_3", nextToken)

        // Appending against existing results deduplicates overlap and reports exact added count
        val existing = listOf(
            Track("vidPage1", "P1", "A", "https://www.youtube.com/watch?v=vidPage1", "", 180, Track.SOURCE_YOUTUBE),
            tracks.first(),
        )
        val (merged, addedCount) = Online.appendUniqueTracks(existing, tracks)
        assertEquals(1, addedCount)
        assertEquals(listOf("vidPage1", "vidPage2A", "vidPage2B"), merged.map { it.id })

        val (unchanged, dupCount) = Online.appendUniqueTracks(merged, tracks)
        assertEquals(0, dupCount)
        assertEquals(merged, unchanged)
    }

    @Test
    fun soundCloudPaginationUsesLinkedPartitioningAndNextHref() {
        val json = """
            {
              "collection": [
                {
                  "kind": "track",
                  "permalink_url": "https://soundcloud.com/artist/track-1",
                  "title": "SC Track 1",
                  "user": {"id": 123, "username": "Artist One", "permalink_url": "https://soundcloud.com/artist"},
                  "duration": 180000
                }
              ],
              "next_href": "https://api-v2.soundcloud.com/search/tracks?query_urn=soundcloud%3Asearch%3Aabc&limit=20&offset=20&q=lofi&client_id=OLD_ID"
            }
        """.trimIndent()
        val page = Online.parseSoundCloudTracksPage(json, maxTracks = 20)
        assertEquals(1, page.tracks.size)
        assertTrue(page.hasMore)
        assertNotNull(page.nextHref)

        val nextUrl = Online.searchSoundCloudUrl(
            query = "lofi",
            clientId = "NEW_CLIENT_ID_1234567890",
            offset = 20,
            nextHref = page.nextHref,
        )
        assertTrue(nextUrl.contains("offset=20"))
        assertTrue(nextUrl.contains("query_urn="))
        assertTrue(nextUrl.contains("client_id=NEW_CLIENT_ID_1234567890"))
        assertFalse(nextUrl.contains("OLD_ID"))

        val page1Url = Online.searchSoundCloudUrl("lofi hip hop", "CID_12345678901234567890", offset = 0, nextHref = null)
        assertTrue(page1Url.contains("linked_partitioning=1"))
        assertTrue(page1Url.contains("offset=0"))
        assertTrue(page1Url.contains("limit=20"))

        val noMorePage = Online.parseSoundCloudTracksPage("""{"collection":[],"next_href":null}""", maxTracks = 20)
        assertTrue(noMorePage.tracks.isEmpty())
        assertFalse(noMorePage.hasMore)
        assertNull(noMorePage.nextHref)
    }

    @Test
    fun searchPageCacheKeysSeparatePagesAndNormalizeQueries() {
        val k1 = searchPageKey(OnlineSource.YouTube, "  Lofi Hip Hop  ", page = 1)
        val k1Same = searchPageKey(OnlineSource.YouTube, "lofi hip hop", page = 1)
        val k2 = searchPageKey(OnlineSource.YouTube, "lofi hip hop", page = 2)
        val kSc = searchPageKey(OnlineSource.SoundCloud, "lofi hip hop", page = 1)

        assertEquals(k1, k1Same)
        assertNotEquals(k1, k2)
        assertNotEquals(k1, kSc)
    }

    @Test
    fun importClassifiesUrlListsAndSpotifyAlbumsAndExportsPlainUrls() {
        val urlListRaw = """
            # My mixed playlist
            https://www.youtube.com/watch?v=dQw4w9WgXcQ

            https://soundcloud.com/artist/song
            https://www.youtube.com/watch?v=dQw4w9WgXcQ
            https://open.spotify.com/album/4LH4d3cOWNNsVw41Gqt2kv
        """.trimIndent()
        val classified = ImportText.classify(urlListRaw)
        assertTrue(classified is ImportText.UrlList)
        val urls = (classified as ImportText.UrlList).urls
        assertEquals(
            listOf(
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "https://soundcloud.com/artist/song",
                "https://open.spotify.com/album/4LH4d3cOWNNsVw41Gqt2kv",
            ),
            urls,
        )

        // Single Spotify album URL (with optional comment) -> Spotify
        val albumWithComment = "# Dark Side\nhttps://open.spotify.com/album/4LH4d3cOWNNsVw41Gqt2kv"
        assertTrue(ImportText.classify(albumWithComment) is ImportText.Spotify)
        assertEquals(
            SpotifyPort.EntityRef("album", "4LH4d3cOWNNsVw41Gqt2kv"),
            SpotifyPort.entityRef("https://open.spotify.com/intl-he/album/4LH4d3cOWNNsVw41Gqt2kv"),
        )
        assertEquals(
            SpotifyPort.EntityRef("album", "4LH4d3cOWNNsVw41Gqt2kv"),
            SpotifyPort.entityRef("spotify:album:4LH4d3cOWNNsVw41Gqt2kv"),
        )
        assertEquals(
            SpotifyPort.EntityRef("playlist", "37i9dQZF1DXcBWIGoYBM5M"),
            SpotifyPort.entityRef("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M"),
        )
        assertEquals("37i9dQZF1DXcBWIGoYBM5M", SpotifyPort.playlistId("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M"))
        assertNull(SpotifyPort.playlistId("https://open.spotify.com/album/4LH4d3cOWNNsVw41Gqt2kv"))

        // Enforces line limit
        val tooMany = (1..501).joinToString("\n") { "https://youtu.be/vid$it" }
        var threw = false
        try {
            ImportText.classify(tooMany)
        } catch (_: IllegalArgumentException) {
            threw = true
        }
        assertTrue("Expected IllegalArgumentException for >500 links", threw)

        // Plain URL export skips local tracks and deduplicates online URLs
        val playlist = Playlist(
            id = "p1",
            name = "Export Test",
            tracks = listOf(
                Track("yt1", "Song 1", "A", "https://www.youtube.com/watch?v=1", "", 100, Track.SOURCE_YOUTUBE),
                Track("loc1", "Local", "L", "content://media/1", "", 100, Track.SOURCE_LOCAL),
                Track("sc1", "Song 2", "B", "https://soundcloud.com/b/2", "", 120, Track.SOURCE_SOUNDCLOUD),
                Track("yt1dup", "Song 1 dup", "A", "https://www.youtube.com/watch?v=1", "", 100, Track.SOURCE_YOUTUBE),
            ),
        )
        assertEquals(
            "https://www.youtube.com/watch?v=1\nhttps://soundcloud.com/b/2",
            ShareCode.exportPlainUrls(playlist),
        )
    }

    @Test
    fun spotifyEmbedNormalizesNbspAndParsesAlbumTrackList() {
        val html = """
            <html><head>
            <script id="__NEXT_DATA__" type="application/json">
            {"props":{"pageProps":{"state":{"data":{"entity":{
              "name":"Test Album",
              "trackList":[
                {"title":"Track\u00a0One","subtitle":"Artist\u00a0A,\u00a0Artist\u00a0B","duration":215000}
              ]
            }}}}}}
            </script>
            </head></html>
        """.trimIndent()
        val (name, tracks, truncated) = SpotifyPort.parseEmbed(html)
        assertEquals("Test Album", name)
        assertFalse(truncated)
        assertEquals(1, tracks.size)
        assertEquals("Track One", tracks[0].title)
        assertEquals("Artist A, Artist B", tracks[0].artist)
        assertEquals(215_000L, tracks[0].durationMs)
    }
}
