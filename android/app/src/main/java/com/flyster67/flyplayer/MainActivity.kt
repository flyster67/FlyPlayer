package com.flyster67.flyplayer

import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.core.splashscreen.SplashScreen.Companion.installSplashScreen
import com.flyster67.flyplayer.data.Jam
import com.flyster67.flyplayer.ui.FlyApp
import com.flyster67.flyplayer.ui.FlyTheme
import com.flyster67.flyplayer.ui.PlayerViewModel
import com.flyster67.flyplayer.ui.trimArtCache

class MainActivity : ComponentActivity() {
    private val vm by viewModels<PlayerViewModel>()

    override fun onCreate(savedInstanceState: Bundle?) {
        installSplashScreen()
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) handleIntent(intent)
        setContent {
            FlyTheme {
                FlyApp(vm)
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleIntent(intent)
    }

    private fun handleIntent(intent: Intent?) {
        val data = intent?.dataString ?: return
        val code = Jam.parseJamCode(data) ?: return
        vm.handleJamDeepLink(code)
    }

    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        trimArtCache(level)
    }
}
