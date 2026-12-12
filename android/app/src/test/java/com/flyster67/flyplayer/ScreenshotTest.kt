package com.flyster67.flyplayer

import android.Manifest
import android.app.Application
import android.content.ComponentName
import android.graphics.Bitmap
import androidx.activity.ComponentActivity
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.getOrNull
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.performClick
import androidx.core.view.drawToBitmap
import androidx.media3.common.MediaMetadata
import androidx.test.core.app.ApplicationProvider
import com.flyster67.flyplayer.data.Playlist
import com.flyster67.flyplayer.playback.PlaybackService
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.ui.FlyApp
import com.flyster67.flyplayer.ui.FlyTheme
import com.flyster67.flyplayer.ui.PlayerViewModel
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import java.io.File

/**
 * Renders the real UI on the JVM so the look can be checked without a device.
 * Writes PNGs to app/build/screenshots/. Not an assertion test: it's for eyes.
 */
@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [34], qualifiers = "w393dp-h852dp-xhdpi")
class ScreenshotTest {
    @get:Rule
    val compose = createAndroidComposeRule<ComponentActivity>()

    private val tracks = listOf(
        Track("a", "Midnight City", "M83", "https://soundcloud.com/m83/midnight-city", "", 244, Track.SOURCE_SOUNDCLOUD),
        Track("b", "Blinding Lights", "The Weeknd", "https://youtube.com/watch?v=4NRXx6U8ABQ", "", 200, Track.SOURCE_YOUTUBE),
        Track("c", "Redbone", "Childish Gambino", "https://youtube.com/watch?v=Kp7eSUU9oy8", "", 327, Track.SOURCE_YOUTUBE),
        Track("d", "Nights", "Frank Ocean", "https://soundcloud.com/frank/nights", "", 307, Track.SOURCE_SOUNDCLOUD),
        Track("e", "Electric Feel", "MGMT", "https://soundcloud.com/mgmt/electric-feel", "", 229, Track.SOURCE_SOUNDCLOUD),
    )

    private fun clickLabel(label: String) = SemanticsMatcher("click label $label") {
        it.config.getOrNull(SemanticsActions.OnClick)?.label == label
    }

    private fun setPrivate(vm: PlayerViewModel, name: String, value: Any?) {
        val setter = PlayerViewModel::class.java.declaredMethods.first { it.name == "set" + name.replaceFirstChar(Char::uppercase) }
        setter.isAccessible = true
        setter.invoke(vm, value)
    }

    private fun shot(name: String) {
        compose.waitForIdle()
        val dir = File("build/screenshots").apply { mkdirs() }
        File(dir, "$name.png").outputStream().use {
            compose.activity.window.decorView.drawToBitmap().compress(Bitmap.CompressFormat.PNG, 100, it)
        }
    }

    @Test
    fun render() {
        val app = ApplicationProvider.getApplicationContext<Application>()
        shadowOf(app).grantPermissions(Manifest.permission.READ_MEDIA_AUDIO, Manifest.permission.POST_NOTIFICATIONS)
        // No real session on the JVM: the controller connect fails and the UI shows idle state.
        shadowOf(app).declareComponentUnbindable(ComponentName(app, PlaybackService::class.java))
        val vm = PlayerViewModel(app)
        vm.favorites.addAll(tracks)
        vm.playlists.add(Playlist("p1", "Late night", tracks.take(3)))
        vm.playlists.add(Playlist("p2", "Road trip", tracks.drop(2)))
        setPrivate(vm, "currentId", "a")
        setPrivate(vm, "metadata", MediaMetadata.Builder().setTitle("Midnight City").setArtist("M83").build())
        setPrivate(vm, "durationMs", 244_000L)

        compose.setContent {
            // Stand-in for the home-screen wallpaper the window shows through the glass.
            Box(Modifier.fillMaxSize().background(Brush.linearGradient(listOf(Color(0xFF3B2A6B), Color(0xFF0F4C5C), Color(0xFF1A1A2E))))) {
                FlyTheme { FlyApp(vm) }
            }
        }
        shot("1_youtube")
        compose.onNode(clickLabel("Favorites")).performClick()
        shot("2_favorites")
        compose.onNode(clickLabel("Playlists")).performClick()
        shot("3_playlists")
        compose.onNode(clickLabel("Open player")).performClick()
        compose.mainClock.advanceTimeBy(1000)
        shot("4_now_playing")
    }
}
