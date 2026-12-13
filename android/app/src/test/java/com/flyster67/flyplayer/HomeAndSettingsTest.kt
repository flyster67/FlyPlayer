package com.flyster67.flyplayer

import com.flyster67.flyplayer.data.FontChoice
import com.flyster67.flyplayer.data.FontScale
import com.flyster67.flyplayer.data.GlassThemePreset
import com.flyster67.flyplayer.data.Playlist
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.UiDensity
import com.flyster67.flyplayer.data.UiSettings
import com.flyster67.flyplayer.data.UiSettingsStore
import com.flyster67.flyplayer.data.WrappedSummary
import com.flyster67.flyplayer.data.WrappedTrack
import com.flyster67.flyplayer.data.buildHomeSummary
import com.flyster67.flyplayer.data.normalizeHexColor
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.io.File

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28], manifest = Config.NONE)
class HomeAndSettingsTest {
    @get:Rule
    val folder = TemporaryFolder()

    private val emptyStats = WrappedSummary(0L, 0L, "0m", emptyList(), emptyList())

    @Test
    fun uiSettingsHaveExpectedDefaults() {
        val settings = UiSettings()
        assertEquals(FontChoice.System, settings.fontChoice)
        assertEquals(FontScale.Normal, settings.fontScale)
        assertEquals(UiDensity.Normal, settings.uiDensity)
        assertEquals(GlassThemePreset.Ice, settings.themePreset)
        assertEquals("", settings.customAccentHex)
        assertTrue(settings.startOnHome)
    }

    @Test
    fun allSixPresetsUseNormalizedRgbColors() {
        val presets = GlassThemePreset.values()
        assertEquals(
            setOf("Ice", "Violet", "Emerald", "Amber", "Rose", "Crimson"),
            presets.map { it.name }.toSet(),
        )
        val rgb = Regex("#[0-9A-F]{6}")
        for (preset in presets) {
            with(preset) {
                for (color in listOf(accentHex, bgHex, cardHex, borderHex)) {
                    assertTrue("Invalid color $color in $preset", rgb.matches(color))
                }
            }
        }
    }

    @Test
    fun normalizeHexColorTrimsExpandsAndUppercases() {
        assertEquals("#FF00AA", normalizeHexColor("f0a", ""))
        assertEquals("#FF00AA", normalizeHexColor("  #f0a  ", ""))
        assertEquals("#38BDF8", normalizeHexColor("#38bdf8", ""))
        assertEquals("#A78BFA", normalizeHexColor("a78bfa", ""))
    }

    @Test
    fun normalizeHexColorReturnsFallbackForInvalidInput() {
        val fallback = "#123ABC"
        for (input in listOf("bogus", "#12345", "#GGGGGG", "", "12z", "1234567")) {
            assertEquals("Input '$input'", fallback, normalizeHexColor(input, fallback))
        }
    }

    @Test
    fun settingsSurviveSavingAndReplacingTheFile() {
        val file = File(folder.root, "settings.json")
        for (scale in listOf(FontScale.Large, FontScale.Compact)) {
            val settings = UiSettings(
                fontChoice = FontChoice.Mono,
                fontScale = scale,
                uiDensity = UiDensity.Compact,
                themePreset = GlassThemePreset.Emerald,
                customAccentHex = "#FF5500",
                startOnHome = false,
            )
            UiSettingsStore(file).save(settings)
            assertEquals(settings, UiSettingsStore(file).load())
        }
    }

    @Test
    fun missingSettingsFileReturnsDefaults() {
        assertEquals(UiSettings(), UiSettingsStore(File(folder.root, "missing.json")).load())
    }

    @Test
    fun corruptSettingsJsonReturnsDefaults() {
        val file = folder.newFile("settings.json")
        file.writeText("""{"fontChoice":"Mono",""")
        assertEquals(UiSettings(), UiSettingsStore(file).load())
    }

    @Test
    fun unknownEnumNamesResetAllSettingsToDefaults() {
        val file = folder.newFile("settings.json")
        for (key in listOf("fontChoice", "fontScale", "uiDensity", "themePreset")) {
            file.writeText("""{"$key":"Unknown","startOnHome":false}""")
            assertEquals(key, UiSettings(), UiSettingsStore(file).load())
        }
    }

    @Test
    fun welcomeNamePersistsAndFormatsGreeting() {
        val file = folder.newFile("settings.json")
        file.writeText("{}")
        assertEquals("", UiSettingsStore(file).load().displayName)
        UiSettingsStore(file).save(UiSettings(displayName = "Ada Lovelace"))
        val name = UiSettingsStore(file).load().displayName
        assertEquals("Ada Lovelace", name)
        assertEquals("Good afternoon, Ada Lovelace", home(displayName = " $name ").greeting)
        assertEquals("Good afternoon", home(displayName = "   ").greeting)
    }

    @Test
    fun greetingCoversEveryHourOfTheDay() {
        val greetings = listOf(
            0..11 to "Good morning",
            12..17 to "Good afternoon",
            18..23 to "Good evening",
        )
        for ((hours, greeting) in greetings) {
            for (hour in hours) {
                assertEquals("Hour $hour", greeting, home(hour = hour).greeting)
            }
        }
    }

    @Test
    fun statsPillShowsEmptyStateOrPlayCountAndFormattedTime() {
        assertEquals("No plays yet", home().statsPill)
        val stats = emptyStats.copy(totalPlays = 12L, totalMinutes = 83L, formattedTime = "1h 23m")
        assertEquals("12 plays · 1h 23m", home(wrapped = stats).statsPill)
    }

    @Test
    fun topSongsMatchTitleAndArtistIgnoringCaseAcrossAllSources() {
        val recent = track("Recent")
        val favorite = track("Favorite")
        val local = track("Library")
        val queued = track("Playlist")
        val songs = listOf("playlist", "RECENT", "library", "FAVORITE").map { song(it) }
        val summary = buildHomeSummary(
            hourOfDay = 12,
            wrapped = emptyStats.copy(topTracks = songs),
            recents = listOf(queued.copy(artist = "Other"), recent),
            library = listOf(local),
            favorites = listOf(favorite),
            playlists = listOf(Playlist("p", "Mix", listOf(queued))),
        )
        assertEquals(songs, summary.topSongs.map { it.wrapped })
        assertEquals(listOf(queued, recent, local, favorite), summary.topSongs.map { it.track })
    }

    @Test
    fun topSongsKeepFirstSixIncludingUnmatchedSongsAndDetectRtlTitles() {
        val songs = listOf(
            song("One"), song("שלום"), song("مرحبا"), song("Four"),
            song("Five").copy(isRtl = true), song("Six"), song("Seven"),
        )
        val top = home(wrapped = emptyStats.copy(topTracks = songs)).topSongs
        assertEquals(songs.take(6), top.map { it.wrapped })
        assertTrue(top.all { it.track == null })
        assertEquals(listOf(false, true, true, false, true, false), top.map { it.isRtl })
    }

    @Test
    fun jumpBackInKeepsFirstFourDistinctRecentsUsingUrlForMissingIds() {
        val first = track("First")
        val second = track("Second").copy(id = "")
        val third = track("Third").copy(id = "")
        val fourth = track("Fourth")
        val recents = listOf(
            first, first.copy(url = "other-url"),
            second, second.copy(title = "Renamed"),
            third, fourth, track("Fifth"),
        )
        assertEquals(listOf(first, second, third, fourth), home(recents = recents).jumpBackIn)
    }

    private fun home(hour: Int = 12, wrapped: WrappedSummary = emptyStats, recents: List<Track> = emptyList(), displayName: String = "") =
        buildHomeSummary(hour, wrapped, recents, emptyList(), emptyList(), emptyList(), displayName)

    private fun track(title: String) = Track.local("file:///$title", title, "Artist", 120, 0L)

    private fun song(title: String) = WrappedTrack(title, "ARTIST", Track.SOURCE_LOCAL, 1L, 120L, false)
}
