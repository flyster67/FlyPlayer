package com.flyster67.flyplayer

import com.flyster67.flyplayer.data.Online
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.ui.SEARCH_SUGGESTION_LIMIT
import com.flyster67.flyplayer.ui.SPECULATIVE_PREWARM_LIMIT
import com.flyster67.flyplayer.ui.collectLocalSuggestions
import com.flyster67.flyplayer.ui.mergeSearchSuggestions
import com.flyster67.flyplayer.ui.selectSpeculativePrewarmUrls
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class ParityV150UnitTest {

    @Test
    fun trackJsonBackwardCompatibilityAndPersistence() {
        val legacyJson = JSONObject(
            """
            {
              "id": "abc123XYZ01",
              "title": "Legacy Song",
              "artist": "Legacy Artist",
              "url": "https://www.youtube.com/watch?v=abc123XYZ01",
              "art_url": "https://i.ytimg.com/vi/abc123XYZ01/hqdefault.jpg",
              "duration": 185,
              "source": "YouTube"
            }
            """.trimIndent(),
        )
        val legacy = Track.fromJson(legacyJson)
        assertNull(legacy.channelId)
        assertNull(legacy.channelUrl)
        val serializedLegacy = legacy.toJson()
        assertFalse(serializedLegacy.has("channel_id"))
        assertFalse(serializedLegacy.has("channel_url"))

        val withBlankChannel = legacy.copy(channelId = "   ", channelUrl = "")
        assertFalse(withBlankChannel.toJson().has("channel_id"))
        assertFalse(withBlankChannel.toJson().has("channel_url"))

        val withChannel = legacy.copy(
            channelId = "UC1234567890",
            channelUrl = "https://www.youtube.com/@legacyartist",
        )
        val serialized = withChannel.toJson()
        assertEquals("UC1234567890", serialized.getString("channel_id"))
        assertEquals("https://www.youtube.com/@legacyartist", serialized.getString("channel_url"))

        val roundTripped = Track.fromJson(serialized)
        assertEquals("UC1234567890", roundTripped.channelId)
        assertEquals("https://www.youtube.com/@legacyartist", roundTripped.channelUrl)
    }

    @Test
    fun innertubeVideoRendererChannelExtraction() {
        val searchJson = """
            {
              "contents": {
                "twoColumnSearchResultsRenderer": {
                  "primaryContents": {
                    "sectionListRenderer": {
                      "contents": [
                        {
                          "itemSectionRenderer": {
                            "contents": [
                              {
                                "videoRenderer": {
                                  "videoId": "vidOne00001",
                                  "title": { "runs": [{ "text": "Song One" }] },
                                  "ownerText": {
                                    "runs": [
                                      {
                                        "text": "Handle Artist",
                                        "navigationEndpoint": {
                                          "browseEndpoint": {
                                            "browseId": "UC_HANDLE_123",
                                            "canonicalBaseUrl": "/@handleartist"
                                          }
                                        }
                                      }
                                    ]
                                  },
                                  "lengthText": { "simpleText": "2:45" }
                                }
                              },
                              {
                                "videoRenderer": {
                                  "videoId": "vidTwo00002",
                                  "title": { "simpleText": "Song Two" },
                                  "shortBylineText": {
                                    "runs": [
                                      {
                                        "text": "Channel ID Only",
                                        "navigationEndpoint": {
                                          "browseEndpoint": {
                                            "browseId": "UC_ID_ONLY_456"
                                          }
                                        }
                                      }
                                    ]
                                  },
                                  "lengthText": { "simpleText": "4:00" }
                                }
                              }
                            ]
                          }
                        }
                      ]
                    }
                  }
                }
              }
            }
        """.trimIndent()

        val parsed = Online.parseInnertubeSearchJson(searchJson)
        assertNotNull(parsed)
        val tracks = parsed!!.first
        assertEquals(2, tracks.size)

        assertEquals("UC_HANDLE_123", tracks[0].channelId)
        assertEquals("https://www.youtube.com/@handleartist", tracks[0].channelUrl)

        assertEquals("UC_ID_ONLY_456", tracks[1].channelId)
        assertEquals("https://www.youtube.com/channel/UC_ID_ONLY_456", tracks[1].channelUrl)

        val directEndpointJson = """
            {
              "contents": {
                "twoColumnSearchResultsRenderer": {
                  "primaryContents": {
                    "sectionListRenderer": {
                      "contents": [
                        {
                          "itemSectionRenderer": {
                            "contents": [
                              {
                                "videoRenderer": {
                                  "videoId": "vidThree003",
                                  "title": { "simpleText": "Song Three" },
                                  "ownerText": {
                                    "simpleText": "Direct Artist",
                                    "navigationEndpoint": {
                                      "commandMetadata": {
                                        "webCommandMetadata": { "url": "/@directartist" }
                                      },
                                      "browseEndpoint": { "browseId": "UC_DIRECT_789" }
                                    }
                                  },
                                  "lengthText": { "simpleText": "2:00" }
                                }
                              }
                            ]
                          }
                        }
                      ]
                    }
                  }
                }
              }
            }
        """.trimIndent()
        val directTracks = Online.parseInnertubeSearchJson(directEndpointJson)!!.first
        assertEquals("UC_DIRECT_789", directTracks[0].channelId)
        assertEquals("https://www.youtube.com/@directartist", directTracks[0].channelUrl)
    }

    @Test
    fun innertubeBrowseLockupViewModelParsing() {
        val browseJson = """
            {
              "contents": {
                "twoColumnBrowseResultsRenderer": {
                  "tabs": [
                    {
                      "tabRenderer": {
                        "content": {
                          "richGridRenderer": {
                            "contents": [
                              {
                                "richItemRenderer": {
                                  "content": {
                                    "lockupViewModel": {
                                      "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                                      "contentId": "lockupVid01",
                                      "metadata": {
                                        "lockupMetadataViewModel": {
                                          "title": { "content": "Lockup Video One" }
                                        }
                                      },
                                      "contentImage": {
                                        "thumbnailViewModel": {
                                          "image": {
                                            "sources": [
                                              { "url": "https://i.ytimg.com/vi/lockupVid01/hqdefault.jpg", "height": 360 }
                                            ]
                                          },
                                          "overlays": [
                                            {
                                              "thumbnailBottomOverlayViewModel": {
                                                "badges": [
                                                  { "thumbnailBadgeViewModel": { "text": "2:34" } }
                                                ]
                                              }
                                            }
                                          ]
                                        }
                                      }
                                    }
                                  }
                                }
                              },
                              {
                                "richItemRenderer": {
                                  "content": {
                                    "lockupViewModel": {
                                      "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST",
                                      "contentId": "PL_IGNORED",
                                      "metadata": {
                                        "lockupMetadataViewModel": {
                                          "title": { "content": "Ignored Playlist" }
                                        }
                                      }
                                    }
                                  }
                                }
                              }
                            ]
                          }
                        }
                      }
                    },
                    {
                      "tabRenderer": {
                        "content": {
                          "horizontalListRenderer": {
                            "items": [
                              {
                                "lockupViewModel": {
                                  "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                                  "metadata": {
                                    "lockupMetadataViewModel": {
                                      "title": { "content": "Fallback WatchId Video" }
                                    }
                                  },
                                  "rendererContext": {
                                    "commandContext": {
                                      "onTap": {
                                        "innertubeCommand": {
                                          "watchEndpoint": { "videoId": "lockupVid02" }
                                        }
                                      }
                                    }
                                  }
                                }
                              },
                              {
                                "lockupViewModel": {
                                  "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                                  "contentId": "lockupVid01",
                                  "metadata": {
                                    "lockupMetadataViewModel": {
                                      "title": { "content": "Duplicate Lockup" }
                                    }
                                  }
                                }
                              }
                            ]
                          }
                        }
                      }
                    }
                  ]
                }
              }
            }
        """.trimIndent()

        val tracks = Online.parseInnertubeBrowseJson(
            json = browseJson,
            fallbackArtist = "otuka",
            fallbackChannelId = "UCOsWiNp00nogLqQ0x0mwdhg",
        )
        assertEquals(2, tracks.size)
        assertEquals(listOf("lockupVid01", "lockupVid02"), tracks.map { it.id })
        assertEquals("Lockup Video One", tracks[0].title)
        assertEquals("https://i.ytimg.com/vi/lockupVid01/hqdefault.jpg", tracks[0].artUrl)
        assertEquals(154, tracks[0].durationSec)
        assertEquals("otuka", tracks[0].artist)
        assertEquals("UCOsWiNp00nogLqQ0x0mwdhg", tracks[0].channelId)
        assertEquals("https://www.youtube.com/channel/UCOsWiNp00nogLqQ0x0mwdhg", tracks[0].channelUrl)
        assertEquals("Fallback WatchId Video", tracks[1].title)
    }

    @Test
    fun innertubeBrowseArtistParsingHandlesAllRenderersAndFallback() {
        val browseJson = """
            {
              "contents": {
                "twoColumnBrowseResultsRenderer": {
                  "tabs": [
                    {
                      "tabRenderer": {
                        "content": {
                          "richGridRenderer": {
                            "contents": [
                              {
                                "richItemRenderer": {
                                  "content": {
                                    "videoRenderer": {
                                      "videoId": "browseVid01",
                                      "title": { "runs": [{ "text": "Rich Track" }] },
                                      "lengthText": { "simpleText": "3:10" }
                                    }
                                  }
                                }
                              },
                              {
                                "gridVideoRenderer": {
                                  "videoId": "browseVid02",
                                  "title": { "simpleText": "Grid Track" },
                                  "lengthText": { "simpleText": "1:55" }
                                }
                              },
                              {
                                "playlistVideoRenderer": {
                                  "videoId": "browseVid03",
                                  "title": { "runs": [{ "text": "Playlist Track" }] },
                                  "lengthSeconds": "205"
                                }
                              },
                              {
                                "gridVideoRenderer": {
                                  "videoId": "browseVid01",
                                  "title": { "simpleText": "Duplicate Track" },
                                  "lengthText": { "simpleText": "3:10" }
                                }
                              }
                            ]
                          }
                        }
                      }
                    }
                  ]
                }
              }
            }
        """.trimIndent()

        val tracks = Online.parseInnertubeBrowseJson(
            json = browseJson,
            fallbackArtist = "Channel Owner",
            fallbackChannelId = "UC_OWNER",
            fallbackChannelUrl = "https://www.youtube.com/@owner",
        )
        assertEquals(3, tracks.size)
        assertEquals(listOf("browseVid01", "browseVid02", "browseVid03"), tracks.map { it.id })
        assertEquals(listOf(190, 115, 205), tracks.map { it.durationSec })
        assertTrue(tracks.all { it.artist == "Channel Owner" })
        assertTrue(tracks.all { it.channelId == "UC_OWNER" })
        assertTrue(tracks.all { it.channelUrl == "https://www.youtube.com/@owner" })

        assertTrue(Online.parseInnertubeBrowseJson("not-json").isEmpty())
    }

    @Test
    fun soundCloudDirectSearchAndUserTracksParsing() {
        val searchJson = """
            {
              "collection": [
                {
                  "kind": "track",
                  "title": "Cloud Anthem",
                  "permalink_url": "https://soundcloud.com/dj/cloud-anthem",
                  "artwork_url": "https://i1.sndcdn.com/artworks-1-large.jpg",
                  "duration": 182400,
                  "user": {
                    "id": 987654,
                    "username": "DJ Cloud",
                    "permalink_url": "https://soundcloud.com/dj",
                    "avatar_url": "https://i1.sndcdn.com/avatars-1.jpg"
                  }
                },
                {
                  "kind": "track",
                  "title": "Avatar Fallback",
                  "permalink_url": "https://soundcloud.com/dj/avatar-fallback",
                  "artwork_url": null,
                  "full_duration": 90000,
                  "user": {
                    "id": 112233,
                    "username": "Artist Two",
                    "permalink_url": "https://soundcloud.com/artist-two",
                    "avatar_url": "https://i1.sndcdn.com/avatars-2.jpg"
                  }
                },
                {
                  "kind": "track",
                  "title": "Cloud Anthem Duplicate",
                  "permalink_url": "https://soundcloud.com/dj/cloud-anthem",
                  "duration": 182400,
                  "user": { "id": 987654, "username": "DJ Cloud", "permalink_url": "https://soundcloud.com/dj" }
                },
                {
                  "kind": "playlist",
                  "title": "Ignored Set",
                  "permalink_url": "https://soundcloud.com/dj/sets/mix"
                },
                {
                  "kind": "track",
                  "title": "Missing Url"
                }
              ],
              "next_href": "https://api-v2.soundcloud.com/search/tracks?offset=20"
            }
        """.trimIndent()

        val (tracks, hasMore) = Online.parseSoundCloudTracksJson(searchJson, maxTracks = 20)
        assertTrue(hasMore)
        assertEquals(2, tracks.size)
        assertEquals("https://soundcloud.com/dj/cloud-anthem", tracks[0].id)
        assertEquals("Cloud Anthem", tracks[0].title)
        assertEquals("DJ Cloud", tracks[0].artist)
        assertEquals("https://i1.sndcdn.com/artworks-1-large.jpg", tracks[0].artUrl)
        assertEquals(182, tracks[0].durationSec)
        assertEquals(Track.SOURCE_SOUNDCLOUD, tracks[0].source)
        assertEquals("987654", tracks[0].channelId)
        assertEquals("https://soundcloud.com/dj", tracks[0].channelUrl)

        assertEquals("https://i1.sndcdn.com/avatars-2.jpg", tracks[1].artUrl)
        assertEquals(90, tracks[1].durationSec)
        assertEquals("112233", tracks[1].channelId)

        val userArrayJson = """
            [
              {
                "kind": "track",
                "title": "User Track",
                "permalink_url": "https://soundcloud.com/dj/user-track",
                "duration": 60000,
                "user": { "id": 42, "username": "DJ", "permalink_url": "https://soundcloud.com/dj" }
              }
            ]
        """.trimIndent()
        val (userTracks, userHasMore) = Online.parseSoundCloudTracksJson(userArrayJson, maxTracks = 25)
        assertFalse(userHasMore)
        assertEquals(1, userTracks.size)
        assertEquals("42", userTracks[0].channelId)
    }

    @Test
    fun suggestQueriesParsingAndMerging() {
        val raw = """["lofi", ["Lofi Girl", "lofi girl", "  ", "Lofi Hip Hop", "Lofi Beats", "Lofi Study", "Lofi Jazz", "Lofi Sleep", "Extra"]]"""
        val parsed = Online.parseSearchSuggestionsJson(raw, max = 6)
        assertEquals(
            listOf("Lofi Girl", "Lofi Hip Hop", "Lofi Beats", "Lofi Study", "Lofi Jazz", "Lofi Sleep"),
            parsed,
        )
        assertTrue(Online.parseSearchSuggestionsJson("broken").isEmpty())
        assertTrue(Online.parseSearchSuggestionsJson("""{"not":"array"}""").isEmpty())
        assertEquals(6, SEARCH_SUGGESTION_LIMIT)

        val tracks = listOf(
            Track.local("local://1", "My Lofi Mix", "Alpha", 120, 1L),
            Track.local("local://2", "Lofi Rain", "Beta", 120, 1L),
        )
        val local = collectLocalSuggestions("lofi", tracks)
        assertEquals(listOf("Lofi Rain", "My Lofi Mix"), local)
        val merged = mergeSearchSuggestions(local, parsed, max = 6)
        assertEquals(6, merged.size)
        assertEquals("Lofi Rain", merged[0])
        assertEquals("My Lofi Mix", merged[1])
        assertEquals("Lofi Girl", merged[2])
    }

    @Test
    fun artistBrowserUrlAndPrewarmTopFive() {
        assertNull(Online.artistBrowserUrl("Local Artist", null, null, Track.SOURCE_LOCAL))
        assertTrue(Online.fetchArtistTracks("Local Artist", null, null, Track.SOURCE_LOCAL).isEmpty())
        assertEquals(
            "https://www.youtube.com/@artist",
            Online.artistBrowserUrl("Artist", "UC123", "https://www.youtube.com/@artist", Track.SOURCE_YOUTUBE),
        )
        assertEquals(
            "https://www.youtube.com/channel/UC123",
            Online.artistBrowserUrl("Artist", "UC123", null, Track.SOURCE_YOUTUBE),
        )
        assertEquals(
            "https://www.youtube.com/results?search_query=Test+Artist",
            Online.artistBrowserUrl("Test Artist", null, null, Track.SOURCE_YOUTUBE),
        )
        assertEquals(
            "https://soundcloud.com/dj",
            Online.artistBrowserUrl("DJ", "42", "https://soundcloud.com/dj", Track.SOURCE_SOUNDCLOUD),
        )
        assertEquals(
            "https://soundcloud.com/search/sounds?q=DJ+Cloud",
            Online.artistBrowserUrl("DJ Cloud", null, null, Track.SOURCE_SOUNDCLOUD),
        )

        assertEquals(5, SPECULATIVE_PREWARM_LIMIT)
        val candidates = (1..7).map { i ->
            Track("$i", "T$i", "A", "https://www.youtube.com/watch?v=vid0000000$i", "", 100, Track.SOURCE_YOUTUBE)
        }
        assertEquals(5, selectSpeculativePrewarmUrls(candidates).size)
    }
}
