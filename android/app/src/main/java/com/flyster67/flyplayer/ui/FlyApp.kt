package com.flyster67.flyplayer.ui

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.PointerEventType
import androidx.compose.ui.input.pointer.pointerInput
import com.flyster67.flyplayer.playback.wheelVolume
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleResumeEffect
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import androidx.media3.common.Player
import com.flyster67.flyplayer.data.DEFAULT_JAM_RELAY_URL
import com.flyster67.flyplayer.data.Jam
import com.flyster67.flyplayer.data.JamRole
import com.flyster67.flyplayer.data.Playlist
import com.flyster67.flyplayer.data.FontChoice
import com.flyster67.flyplayer.data.FontScale
import com.flyster67.flyplayer.data.GlassThemePreset
import com.flyster67.flyplayer.data.UiDensity
import com.flyster67.flyplayer.data.UiSettings
import com.flyster67.flyplayer.data.normalizeHexColor
import com.flyster67.flyplayer.data.PlaylistSortMode
import com.flyster67.flyplayer.data.Lyrics
import com.flyster67.flyplayer.data.QrCodec
import com.flyster67.flyplayer.data.ShareCode
import com.flyster67.flyplayer.data.StatsStore
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.isRtlText
import com.flyster67.flyplayer.data.isRtlTrack
import com.flyster67.flyplayer.data.matchesFilter
import com.flyster67.flyplayer.data.sortTracks
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlin.math.abs
import kotlin.math.roundToInt
import java.util.Locale
import com.flyster67.flyplayer.playback.EqConfig
import com.flyster67.flyplayer.playback.EqPreset

private const val SWIPE_THRESHOLD_PX = 120f

@Composable
fun FlyTheme(content: @Composable () -> Unit) {
    FlyTheme(UiSettings(), content)
}

@Composable
fun FlyTheme(settings: UiSettings, content: @Composable () -> Unit) {
    val theme = remember(settings) { settings.toFlyThemeData() }
    CompositionLocalProvider(LocalFlyTheme provides theme) {
        MaterialTheme(
            colorScheme = darkColorScheme(primary = theme.accent, background = theme.bg, surface = theme.card),
            content = content,
        )
    }
}

private fun Context.has(permission: String) =
    ContextCompat.checkSelfPermission(this, permission) == PackageManager.PERMISSION_GRANTED

private val audioPermission =
    if (Build.VERSION.SDK_INT >= 33) Manifest.permission.READ_MEDIA_AUDIO else Manifest.permission.READ_EXTERNAL_STORAGE

/** What the shared glass modal is showing; null = none. */
private sealed interface Modal {
    data class Picker(val track: Track) : Modal
    data object NewPlaylist : Modal
    data class Rename(val playlistId: String) : Modal
    data class Delete(val playlistId: String) : Modal
    data class Share(val playlistId: String) : Modal
    data object Import : Modal
    data object Queue : Modal
    data class Lyrics(val track: Track) : Modal
    data object Stats : Modal
    data object Settings : Modal
    data object Jam : Modal
    data object SleepTimer : Modal
    data object Equalizer : Modal
    data class TagEditor(val track: Track) : Modal
}

@Composable
fun FlyApp(vm: PlayerViewModel) {
    val context = LocalContext.current
    vm.saveError?.let { message ->
        LaunchedEffect(message) {
            android.widget.Toast.makeText(context, message, android.widget.Toast.LENGTH_LONG).show()
            vm.dismissSaveError()
        }
    }
    var hasAudio by remember { mutableStateOf(context.has(audioPermission)) }
    var permanentlyDenied by rememberSaveable { mutableStateOf(false) }
    var askedOnce by rememberSaveable { mutableStateOf(false) }
    var denials by rememberSaveable { mutableIntStateOf(0) }

    val permissionLauncher = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { result ->
        hasAudio = result[audioPermission] == true || context.has(audioPermission)
        if (!hasAudio) {
            denials++
            // Android stops showing the dialog after the second denial; a single dismiss isn't permanent.
            permanentlyDenied = denials >= 2 && !(context as Activity).shouldShowRequestPermissionRationale(audioPermission)
        }
        vm.refreshLibrary()
    }
    val folderPicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) {
            vm.addFolder(uri)
        }
    }
    val requestPermissions = {
        val wanted = buildList {
            add(audioPermission)
            if (Build.VERSION.SDK_INT >= 33) {
                add(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
        permissionLauncher.launch(wanted.toTypedArray())
    }

    LaunchedEffect(Unit) {
        if (!askedOnce && !context.has(audioPermission)) {
            askedOnce = true
            requestPermissions()
        } else if (!vm.libraryLoaded) {
            vm.refreshLibrary()
        }
    }
    // Returning from system Settings after granting access.
    LifecycleResumeEffect(Unit) {
        if (!hasAudio && context.has(audioPermission)) {
            hasAudio = true
            vm.refreshLibrary()
        }
        onPauseOrDispose { }
    }

    var previewSettings by remember { mutableStateOf<UiSettings?>(null) }
    val settings = previewSettings ?: vm.uiSettings
    var sourceIndex by rememberSaveable {
        mutableIntStateOf(if (vm.uiSettings.startOnHome) Source.Home.ordinal else Source.YouTube.ordinal)
    }
    val hideSelectedHome = !settings.startOnHome && Source.entries[sourceIndex] == Source.Home
    val source = if (hideSelectedHome) Source.YouTube else Source.entries[sourceIndex]
    var query by rememberSaveable { mutableStateOf("") }
    var playlistQuery by rememberSaveable { mutableStateOf("") }
    // Keep the saved selection intact until the preview is committed.
    LaunchedEffect(hideSelectedHome, previewSettings == null) {
        if (hideSelectedHome && previewSettings == null) {
            sourceIndex = Source.YouTube.ordinal
            vm.onSourceSelected(Source.YouTube, query)
        }
    }
    var expanded by rememberSaveable { mutableStateOf(false) }
    var modal by remember { mutableStateOf<Modal?>(null) }

    LaunchedEffect(vm.jamOpenRequested) {
        if (vm.jamOpenRequested) {
            modal = Modal.Jam
            vm.consumeJamOpenRequest()
        }
    }

    BackHandler(enabled = expanded && modal == null) {
        expanded = false
    }

    // Now-playing art: embedded bytes for local files, artwork URL for YouTube/SoundCloud.
    val artBytes = vm.metadata.artworkData
    val artKey = remember(artBytes) { artBytes?.let { it.size to it.contentHashCode() } }
    var embeddedArt by remember { mutableStateOf<ImageBitmap?>(null) }
    LaunchedEffect(artKey) {
        val bytes = artBytes
        embeddedArt = if (bytes == null) {
            null
        } else {
            withContext(Dispatchers.Default) { decodeArt(bytes)?.asImageBitmap() }
        }
    }
    val remoteArt = rememberArt(vm.metadata.artworkUri?.toString())
    val art = embeddedArt ?: remoteArt
    val openStats = { vm.loadStats(); modal = Modal.Stats }

    val actions = LibraryActions(
        onPick = { modal = Modal.Picker(it) },
        onEdit = { modal = Modal.TagEditor(it) },
        onNewPlaylist = { modal = Modal.NewPlaylist },
        onRename = { modal = Modal.Rename(it) },
        onDelete = { modal = Modal.Delete(it) },
        onShare = { modal = Modal.Share(it) },
        onImport = { modal = Modal.Import },
        onStats = openStats,
        onChooseFolder = { folderPicker.launch(null) },
        onGrant = { requestPermissions() },
        onOpenSettings = {
            context.startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", context.packageName, null)))
        },
    )

    FlyTheme(settings) {
        val theme = LocalFlyTheme.current
        val targetAmbient = remember(art, theme.accent) { if (art == null) theme.accent else ambientColor(art) }
        val ambient by animateColorAsState(targetAmbient, label = "ambient")
        val dense = theme.uiDensity == UiDensity.Compact
        Box(
            Modifier
                .fillMaxSize()
                // Glass tint over the phone wallpaper (desktop "Transparent" background mode).
                .background(theme.bg.a(theme.opacity))
                .drawBehind {
                    drawRect(
                        Brush.radialGradient(
                            listOf(ambient.a(0.16f * maxOf(theme.opacity, 0.25f)), Color.Transparent),
                            radius = size.maxDimension * 0.68f,
                        )
                    )
                }
        ) {
            BoxWithConstraints(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
                // Landscape, foldables and tablets get the desktop's side-by-side cards.
                val wide = maxWidth >= 720.dp
                val hideMain by animateFloatAsState(if (expanded && !wide) 0f else 1f, label = "main")
                Column(
                    Modifier.fillMaxSize().graphicsLayer { alpha = hideMain }.padding(if (dense) 8.dp else if (wide) 16.dp else 12.dp),
                    verticalArrangement = Arrangement.spacedBy(if (dense) 6.dp else 12.dp),
                ) {
                    CardBar("FlyPlayer") {
                        GlassButton(
                            onClick = { modal = Modal.Jam },
                            active = vm.jamRole != JamRole.Idle,
                            modifier = Modifier.height(32.dp),
                            contentDescription = "Jam",
                        ) {
                            Row(Modifier.padding(horizontal = 8.dp), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                                if (vm.jamRole != JamRole.Idle) {
                                    Box(Modifier.size(7.dp).clip(CircleShape).background(theme.accent))
                                }
                                Text(
                                    if (vm.jamRole == JamRole.Host) "Host" else if (vm.jamRole == JamRole.Guest) "Live" else "Jam",
                                    color = if (vm.jamRole != JamRole.Idle) theme.accent else Color.White,
                                    fontFamily = theme.fontFamily,
                                    fontSize = 12.sp.scaled(theme.fontScale),
                                )
                            }
                        }
                        GlassButton(onClick = { modal = Modal.Queue }, modifier = Modifier.height(32.dp), contentDescription = "Queue") {
                            Row(Modifier.padding(horizontal = 10.dp), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(5.dp)) {
                                Icon(QueueIcon, contentDescription = null, tint = theme.accent, modifier = Modifier.size(15.dp))
                                Text("Queue", color = Color.White, fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
                                if (vm.upNextItems.isNotEmpty()) {
                                    Box(Modifier.clip(CircleShape).background(theme.accent).padding(horizontal = 5.dp, vertical = 1.dp)) {
                                        Text("${vm.upNextItems.size}", color = theme.playIcon, fontFamily = theme.fontFamily, fontSize = 10.sp.scaled(theme.fontScale))
                                    }
                                }
                            }
                        }
                        GlassButton(onClick = openStats, modifier = Modifier.height(32.dp), contentDescription = "Stats") {
                            Row(Modifier.padding(horizontal = 10.dp), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(5.dp)) {
                                Icon(StatsIcon, contentDescription = null, tint = theme.accent, modifier = Modifier.size(15.dp))
                                Text("Stats", color = Color.White, fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
                            }
                        }
                        GlassButton(onClick = { modal = Modal.Settings }, modifier = Modifier.size(32.dp), contentDescription = "Settings") {
                            Icon(SettingsIcon, contentDescription = null, tint = theme.accent, modifier = Modifier.size(17.dp))
                        }
                    }
                    SourceTabs(source, compact = !wide, showHome = settings.startOnHome) { selected ->
                        if (selected == Source.Playlists && source != Source.Playlists) {
                            playlistQuery = ""
                        }
                        sourceIndex = selected.ordinal
                        vm.onSourceSelected(selected, query)
                    }
                    if (wide) {
                        Row(Modifier.weight(1f), horizontalArrangement = Arrangement.spacedBy(14.dp)) {
                            LibraryCard(vm, source, settings.displayName, query, { query = it }, playlistQuery, { playlistQuery = it }, hasAudio, permanentlyDenied, actions, Modifier.weight(5f).fillMaxSize())
                            Box(Modifier.weight(4f).fillMaxSize().glassCard(fillAlpha = maxOf(theme.opacity * 0.50f, 0.12f))) {
                                NowPlaying(vm, art, ambient, onAddToPlaylist = actions.onPick,
                                    onLyrics = { vm.openLyrics(it); modal = Modal.Lyrics(it) }, onQueue = { modal = Modal.Queue }, onSleepTimer = { modal = Modal.SleepTimer }, onEqualizer = { modal = Modal.Equalizer }, onCollapse = null)
                            }
                        }
                    } else {
                        LibraryCard(vm, source, settings.displayName, query, { query = it }, playlistQuery, { playlistQuery = it }, hasAudio, permanentlyDenied, actions, Modifier.weight(1f).fillMaxWidth())
                        if (vm.currentId != null) {
                            MiniPlayer(vm, art, onExpand = { expanded = true })
                        }
                    }
                }

                if (!wide) {
                    AnimatedVisibility(
                        visible = expanded && vm.currentId != null,
                        enter = slideInVertically { it },
                        exit = slideOutVertically { it },
                    ) {
                        Box(Modifier.fillMaxSize().padding(12.dp).glassCard(fillAlpha = maxOf(theme.opacity * 0.50f, 0.12f))) {
                            NowPlaying(vm, art, ambient, onAddToPlaylist = actions.onPick,
                                onLyrics = { vm.openLyrics(it); modal = Modal.Lyrics(it) }, onQueue = { modal = Modal.Queue }, onSleepTimer = { modal = Modal.SleepTimer }, onEqualizer = { modal = Modal.Equalizer }, onCollapse = { expanded = false })
                        }
                    }
                }
            }

            if (vm.artistSheetOpen) {
                ArtistSheet(vm, onPick = actions.onPick, onEdit = actions.onEdit)
            }
            modal?.let { current ->
                ModalHost(vm, current, settings, onPreview = { previewSettings = it }, onClearPlaylistFilter = { playlistQuery = "" }, onClose = {
                    previewSettings = null
                    modal = null
                })
            }
            vm.portSummary?.let { summary ->
                PortDoneModal(summary, onClose = { vm.portSummary = null })
            }
        }
    }
}

private class LibraryActions(
    val onPick: (Track) -> Unit,
    val onEdit: (Track) -> Unit,
    val onNewPlaylist: () -> Unit,
    val onRename: (String) -> Unit,
    val onDelete: (String) -> Unit,
    val onShare: (String) -> Unit,
    val onImport: () -> Unit,
    val onStats: () -> Unit,
    val onChooseFolder: () -> Unit,
    val onGrant: () -> Unit,
    val onOpenSettings: () -> Unit,
)

private data class TabSpec(val source: Source, val label: String, val icon: ImageVector)

// Icon paths copied from the desktop app.slint tab list.
private val tabs = listOf(
    TabSpec(Source.Home, "Home", HomeIcon),
    TabSpec(Source.YouTube, "YouTube", svgIcon("M10 15l5.19-3L10 9v6zm11.56-7.83c.13.47.22 1.1.28 1.9.07.8.1 1.49.1 2.09L22 12c0 2.19-.16 3.8-.44 4.83-.25.9-.83 1.48-1.73 1.73-.47.13-1.33.22-2.65.28-1.3.07-2.49.1-3.59.1L12 19c-4.19 0-6.8-.16-7.83-.44-.9-.25-1.48-.83-1.73-1.73-.13-.47-.22-1.1-.28-1.9-.07-.8-.1-1.49-.1-2.09L2 12c0-2.19.16-3.8.44-4.83.25-.9.83-1.48 1.73-1.73.47-.13 1.33-.22 2.65-.28 1.3-.07 2.49-.1 3.59-.1L12 5c4.19 0 6.8.16 7.83.44.9.25 1.48.83 1.73 1.73z")),
    TabSpec(Source.SoundCloud, "SoundCloud", svgIcon("M19.35 10.04C18.67 6.59 15.64 4 12 4 9.11 4 6.6 5.64 5.35 8.04 2.34 8.36 0 10.91 0 14c0 3.31 2.690 6 6 6h13c2.76 0 5-2.24 5-5 0-2.64-2.05-4.78-4.65-4.96z")),
    TabSpec(Source.Local, "Local", svgIcon("M10 4H4c-1.1 0-2 .9-2 2v12c0 1.1.9 2 2 2h16c1.1 0 2-.9 2-2V8c0-1.1-.9-2-2-2h-8l-2-2z")),
    TabSpec(Source.Favorites, "Favorites", svgIcon("M12 21.35l-1.45-1.32C5.4 15.36 2 12.28 2 8.5 2 5.42 4.42 3 7.5 3c1.74 0 3.41.81 4.5 2.09C13.09 3.81 14.76 3 16.5 3 19.58 3 22 5.42 22 8.5c0 3.78-3.4 6.86-8.55 11.54L12 21.35z")),
    TabSpec(Source.Playlists, "Playlists", svgIcon("M15 6H3v2h12V6zm0 4H3v2h12v-2zM3 16h8v-2H3v2zM17 6v8.18c-.31-.11-.65-.18-1-.18-1.66 0-3 1.34-3 3s1.34 3 3 3 3-1.34 3-3V8h3V6h-5z")),
)

/**
 * Desktop source-tabs capsule. Labelled tabs don't fit a phone's width, so in compact mode
 * the inactive tabs show only their icon and the active one adds its label.
 */
@Composable
private fun SourceTabs(selected: Source, compact: Boolean, showHome: Boolean, onSelect: (Source) -> Unit) {
    val theme = LocalFlyTheme.current
    val shape = RoundedCornerShape(13.dp)
    Row(
        Modifier
            .then(if (compact) Modifier.fillMaxWidth() else Modifier)
            .clip(shape)
            .background(theme.card.a(theme.opacity * 0.65f))
            .border(1.dp, theme.border.a(0.12f), shape)
            .padding(3.dp),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        tabs.filter { showHome || it.source != Source.Home }.forEach { tab ->
            val active = tab.source == selected
            val showLabel = active || !compact
            val tabShape = RoundedCornerShape(10.dp)
            Row(
                Modifier
                    .then(if (compact) Modifier.weight(if (active) 2.4f else 1f) else Modifier.widthIn(min = 88.dp))
                    .heightIn(min = if (theme.uiDensity == UiDensity.Compact) 34.dp else 40.dp)
                    .clip(tabShape)
                    .background(if (active) theme.border.a(0.16f) else Color.Transparent)
                    .border(1.dp, if (active) theme.border.a(0.28f) else Color.Transparent, tabShape)
                    .clickable(onClickLabel = tab.label) { onSelect(tab.source) }
                    .semantics { contentDescription = tab.label }
                    .padding(horizontal = if (compact) 3.dp else 10.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp, Alignment.CenterHorizontally),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Icon(tab.icon, contentDescription = null, tint = if (active) theme.accent else theme.border.a(0.65f), modifier = Modifier.size(if (compact) 16.dp else 13.dp))
                if (showLabel) {
                    Text(
                        tab.label,
                        color = if (active) Color.White else theme.border.a(0.72f),
                        fontFamily = theme.fontFamily, fontSize = 12.5.sp.scaled(theme.fontScale),
                        fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                        maxLines = 1,
                    )
                }
            }
        }
    }
}

/** Desktop left glass card: search row, optional bar, list, status footer. */
@Composable
private fun LibraryCard(
    vm: PlayerViewModel,
    source: Source,
    displayName: String,
    query: String,
    onQuery: (String) -> Unit,
    playlistQuery: String,
    onPlaylistQuery: (String) -> Unit,
    hasAudio: Boolean,
    permanentlyDenied: Boolean,
    actions: LibraryActions,
    modifier: Modifier,
) {
    val theme = LocalFlyTheme.current
    val matches = { track: Track -> matchesFilter(track, query) }
    val isOnline = source.online != null
    val isPlaylists = source == Source.Playlists
    val dense = source == Source.Home || theme.uiDensity == UiDensity.Compact
    Column(modifier.glassCard().padding(if (dense) 8.dp else 14.dp), verticalArrangement = Arrangement.spacedBy(if (dense) 4.dp else 10.dp)) {
        if (source != Source.Home) SearchRow(
            query = if (isPlaylists) playlistQuery else query,
            loading = isOnline && vm.onlineLoading && !vm.loadingMore,
            online = isOnline,
            placeholder = when {
                isOnline -> "Search songs, artists, or paste URL..."
                isPlaylists -> "Filter playlists..."
                else -> "Filter songs or artists..."
            },
            onQuery = { text ->
                if (isPlaylists) {
                    onPlaylistQuery(text)
                } else {
                    onQuery(text)
                    if (isOnline) vm.updateSearchSuggestions(text, source.online)
                    if (text.isEmpty() && isOnline) {
                        vm.search("")
                    }
                }
            },
            onSubmit = {
                vm.clearSearchSuggestions()
                if (isOnline) {
                    vm.search(query)
                }
            },
        )
        if (isOnline && vm.searchSuggestions.isNotEmpty()) {
            SearchSuggestionsDropdown(vm.searchSuggestions) { suggestion ->
                onQuery(suggestion)
                vm.clearSearchSuggestions()
                vm.search(suggestion)
            }
        }
        when (source) {
            Source.Playlists -> {
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    CardBar(if (vm.playlists.isEmpty()) "Playlists" else "Playlists (${vm.playlists.size})") {
                        GlassButton(onClick = actions.onNewPlaylist, modifier = Modifier.height(32.dp)) {
                            GlassText("+ New")
                        }
                        GlassButton(onClick = actions.onImport, modifier = Modifier.height(32.dp), active = true) {
                            GlassText("Import", color = theme.accent)
                        }
                    }
                    Text(
                        "Import Spotify playlists/albums, GP1: codes, or track links",
                        color = theme.border.a(0.52f),
                        fontFamily = theme.fontFamily,
                        fontSize = 10.5.sp.scaled(theme.fontScale),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            Source.Local -> {
                CardBar("Local") {
                    GlassButton(onClick = actions.onChooseFolder, modifier = Modifier.height(32.dp)) {
                        GlassText("Choose Folder", size = 12.sp)
                    }
                }
            }
            Source.Favorites -> {
                CardBar("Favorites (${vm.favorites.size})") {
                    GlassButton(onClick = { vm.shuffleFavorites() }, enabled = vm.favorites.isNotEmpty(), modifier = Modifier.height(32.dp)) {
                        GlassText("Shuffle", color = theme.accent)
                    }
                }
            }
            else -> {
                // No bar, as on desktop.
            }
        }

        Box(Modifier.weight(1f).fillMaxWidth()) {
            when (source) {
                Source.Home -> HomePanel(vm, displayName, actions.onStats, onAddToPlaylist = actions.onPick)
                Source.YouTube, Source.SoundCloud -> {
                    TrackList(
                        vm, vm.onlineTracks, actions,
                        empty = if (vm.onlineLoading) null else if (query.isBlank()) "No recent tracks yet. Search to discover music." else "No tracks found.",
                    )
                }
                Source.Local -> {
                    if (!hasAudio && vm.library.isEmpty()) {
                        PermissionNeeded(permanentlyDenied, actions)
                    } else {
                        TrackList(vm, vm.library.filter(matches), actions, empty = if (!vm.libraryLoaded) null else if (query.isNotBlank()) "No matching tracks." else "No local audio files found. Choose a folder to scan.")
                    }
                }
                Source.Favorites -> {
                    TrackList(vm, vm.favorites.filter(matches), actions, empty = if (query.isBlank()) "No favourites chosen yet." else "No matching tracks.")
                }
                Source.Playlists -> {
                    PlaylistCards(vm, playlistQuery, actions)
                }
            }
        }

        Row(Modifier.fillMaxWidth().heightIn(min = 26.dp), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(
                vm.status,
                color = if (vm.statusIsError) theme.danger else theme.border.a(0.62f),
                fontFamily = theme.fontFamily, fontSize = 11.5.sp.scaled(theme.fontScale),
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            if (isOnline && (vm.canLoadMore || vm.loadingMore)) {
                GlassButton(
                    onClick = { vm.loadMore() },
                    enabled = !vm.loadingMore && !vm.onlineLoading,
                    modifier = Modifier.height(28.dp),
                    shape = RoundedCornerShape(7.dp),
                ) {
                    GlassText(if (vm.loadingMore) "Loading..." else "Load more", size = 11.sp)
                }
            }
            if (isOnline && vm.showRetry) {
                GlassButton(onClick = { vm.retrySearch() }, modifier = Modifier.height(28.dp), shape = RoundedCornerShape(7.dp)) {
                    GlassText("Retry", color = theme.danger, size = 11.sp)
                }
            }
        }
    }
}

@Composable
private fun HomePanel(vm: PlayerViewModel, displayName: String, onStats: () -> Unit, onAddToPlaylist: (Track) -> Unit) {
    LaunchedEffect(Unit) { vm.loadStats() }
    val theme = LocalFlyTheme.current
    val summary = vm.homeSummary(displayName = displayName)
    val muted = theme.border.a(0.65f)
    LazyColumn(Modifier.fillMaxSize(), verticalArrangement = Arrangement.spacedBy(3.dp)) {
        item {
            Row(Modifier.fillMaxWidth().glassCard(10.dp).horizontalScroll(rememberScrollState()).padding(4.dp),
                horizontalArrangement = Arrangement.spacedBy(4.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(summary.greeting, color = theme.accent, fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale), fontWeight = FontWeight.Bold)
                Text(summary.statsPill, color = theme.border, fontFamily = theme.fontFamily, fontSize = 10.sp.scaled(theme.fontScale),
                    modifier = Modifier.background(theme.accent.a(0.14f), CircleShape).padding(horizontal = 6.dp, vertical = 2.dp))
                GlassButton(vm::resumeRecent, Modifier.height(28.dp), enabled = summary.jumpBackIn.isNotEmpty()) { GlassText("Resume", size = 10.sp) }
                GlassButton(vm::shuffleFavorites, Modifier.height(28.dp), enabled = vm.favorites.isNotEmpty()) { GlassText("Shuffle Favs", size = 10.sp) }
                GlassButton(onStats, Modifier.height(28.dp)) { GlassText("Wrapped", size = 10.sp) }
            }
        }
        vm.savedSession?.let { session ->
            item {
                Row(
                    Modifier.fillMaxWidth().glassCard(10.dp).padding(horizontal = 10.dp, vertical = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Column(Modifier.weight(1f)) {
                        Text(
                            "Resume session",
                            color = theme.accent,
                            fontFamily = theme.fontFamily,
                            fontSize = 10.sp.scaled(theme.fontScale),
                            fontWeight = FontWeight.SemiBold,
                        )
                        Text(
                            "${session.track.title} • ${formatSessionPosition(session.positionSec)}",
                            color = Color.White,
                            fontFamily = theme.fontFamily,
                            fontSize = 12.sp.scaled(theme.fontScale),
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    GlassButton(onClick = vm::resumeSavedSession, modifier = Modifier.height(28.dp), contentDescription = "Resume session") {
                        GlassText("Resume", theme.accent, 11.sp)
                    }
                }
            }
        }
        item { CardBar("Top Songs") {} }
        if (summary.topSongs.isEmpty()) item { Text("Play music to see your top songs.", color = muted, fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale)) }
        itemsIndexed(summary.topSongs, key = { index, song -> "top-${index}-${song.track?.id ?: song.wrapped.title}" }) { index, song ->
            HomeSong(
                title = song.wrapped.title,
                artist = song.wrapped.artist,
                rank = "${index + 1}",
                detail = "${song.wrapped.plays} plays",
                enabled = song.track != null,
                rtl = song.isRtl,
                onArtistClick = if (song.wrapped.artist.isNotBlank()) {
                    {
                        val t = song.track
                        vm.openArtistByName(
                            name = song.wrapped.artist,
                            channelId = t?.channelId,
                            channelUrl = t?.channelUrl,
                            source = t?.source ?: song.wrapped.source,
                        )
                    }
                } else null,
                onAddToPlaylist = song.track?.let { track -> { vm.prewarmTrack(track); onAddToPlaylist(track) } },
            ) {
                song.track?.let { vm.play(listOf(it), 0) }
            }
        }
        item {
            CardBar("Playlists") {}
            if (vm.playlists.isEmpty()) Text("Create a playlist in Playlists.", color = muted, fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale))
            LazyRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                items(vm.playlists, key = { it.id }) { playlist ->
                    val enabled = playlist.tracks.isNotEmpty()
                    Column(Modifier.width(152.dp).glassCard(10.dp).padding(6.dp), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                        Text(playlist.name, color = theme.border, fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale), maxLines = 1, overflow = TextOverflow.Ellipsis)
                        Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                            GlassButton({ vm.playPlaylist(playlist) }, Modifier.weight(1f).height(28.dp), enabled = enabled) {
                                GlassText("Play", theme.accent, 11.sp)
                            }
                            GlassButton({ vm.shufflePlaylist(playlist) }, Modifier.weight(1.4f).height(28.dp), enabled = enabled) {
                                GlassText("Shuffle", size = 11.sp)
                            }
                        }
                    }
                }
            }
        }
        item { CardBar("Jump Back In") {} }
        if (summary.jumpBackIn.isEmpty()) item { Text("No recent tracks yet.", color = muted, fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale)) }
        itemsIndexed(summary.jumpBackIn, key = { index, track -> "recent-${index}-${track.id}" }) { index, track ->
            HomeSong(
                title = track.title,
                artist = track.artist,
                rank = "",
                detail = track.source,
                onArtistClick = if (track.artist.isNotBlank()) { { vm.openArtist(track) } } else null,
                onAddToPlaylist = { vm.prewarmTrack(track); onAddToPlaylist(track) },
            ) { vm.play(summary.jumpBackIn, index) }
        }
    }
}

@Composable
private fun HomeSong(title: String, artist: String, rank: String, detail: String, enabled: Boolean = true,
    rtl: Boolean = isRtlText(title), onArtistClick: (() -> Unit)? = null, onAddToPlaylist: (() -> Unit)? = null, onPlay: () -> Unit) {
    val theme = LocalFlyTheme.current
    Row(Modifier.fillMaxWidth().glassCard(8.dp).clickable(enabled = enabled, onClickLabel = "Play", onClick = onPlay)
        .heightIn(min = if (theme.uiDensity == UiDensity.Compact) 28.dp else 32.dp).padding(horizontal = 7.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
        if (rank.isNotEmpty()) Text(rank, color = theme.accent, fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale))
        if (artist.isBlank() || onArtistClick == null) {
            Text(if (artist.isBlank()) title else "$title · $artist", modifier = Modifier.weight(1f),
                color = theme.border.a(if (enabled) 1f else 0.55f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale), maxLines = 1, overflow = TextOverflow.Ellipsis,
                textAlign = if (rtl) TextAlign.Right else TextAlign.Left,
                style = TextStyle(textDirection = if (rtl) TextDirection.Rtl else TextDirection.Ltr))
        } else {
            val artistRtl = isRtlText(artist)
            Row(Modifier.weight(1f), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(title, color = theme.border.a(if (enabled) 1f else 0.55f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale), maxLines = 1, overflow = TextOverflow.Ellipsis,
                    textAlign = if (rtl) TextAlign.Right else TextAlign.Left,
                    style = TextStyle(textDirection = if (rtl) TextDirection.Rtl else TextDirection.Ltr),
                    modifier = Modifier.weight(1f, fill = false))
                Text("·", color = theme.border.a(0.45f), fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale))
                Text(artist, color = theme.border.a(if (enabled) 0.78f else 0.5f), fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale), maxLines = 1, overflow = TextOverflow.Ellipsis,
                    textAlign = if (artistRtl) TextAlign.Right else TextAlign.Left,
                    style = TextStyle(textDirection = if (artistRtl) TextDirection.Rtl else TextDirection.Ltr, textDecoration = TextDecoration.Underline),
                    modifier = Modifier.clickable(role = Role.Button, onClickLabel = "Open artist", onClick = onArtistClick))
            }
        }
        Text(detail, color = theme.border.a(0.65f), fontFamily = theme.fontFamily, fontSize = 10.sp.scaled(theme.fontScale), maxLines = 1)
        if (onAddToPlaylist != null) {
            Box(
                Modifier.size(28.dp).clickable(role = Role.Button, onClickLabel = "Add to playlist", onClick = onAddToPlaylist),
                contentAlignment = Alignment.Center,
            ) {
                Icon(PlaylistAddIcon, contentDescription = "Add to playlist", tint = theme.accent.a(0.85f), modifier = Modifier.size(14.dp))
            }
        }
        if (enabled) Icon(PlayIcon, contentDescription = null, tint = theme.accent, modifier = Modifier.size(12.dp))
    }
}

@Composable
private fun SearchSuggestionsDropdown(suggestions: List<String>, onSelect: (String) -> Unit) {
    val theme = LocalFlyTheme.current
    Column(
        Modifier
            .fillMaxWidth()
            .glassCard(radius = 11.dp, fillAlpha = maxOf(theme.opacity * 0.85f, 0.30f))
            .padding(4.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        suggestions.take(SEARCH_SUGGESTION_LIMIT).forEach { suggestion ->
            val rtl = isRtlText(suggestion)
            Row(
                Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(8.dp))
                    .clickable(role = Role.Button, onClickLabel = "Search suggestion") { onSelect(suggestion) }
                    .padding(horizontal = 10.dp, vertical = 7.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Icon(SearchIcon, contentDescription = null, tint = theme.accent.a(0.75f), modifier = Modifier.size(13.dp))
                Text(
                    suggestion,
                    color = Color.White,
                    fontFamily = theme.fontFamily,
                    fontSize = 12.5.sp.scaled(theme.fontScale),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    textAlign = if (rtl) TextAlign.Right else TextAlign.Left,
                    style = TextStyle(textDirection = if (rtl) TextDirection.Rtl else TextDirection.Ltr),
                    modifier = Modifier.weight(1f),
                )
            }
        }
    }
}

@Composable
private fun CardBar(title: String, buttons: @Composable () -> Unit) {
    val theme = LocalFlyTheme.current
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        Text(title, color = theme.border.a(0.75f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale), fontWeight = FontWeight.SemiBold, modifier = Modifier.weight(1f))
        buttons()
    }
}

@Composable
private fun SearchRow(query: String, loading: Boolean, online: Boolean, placeholder: String, onQuery: (String) -> Unit, onSubmit: () -> Unit) {
    val theme = LocalFlyTheme.current
    val focusManager = LocalFocusManager.current
    var focused by remember { mutableStateOf(false) }
    val submit = {
        onSubmit()
        focusManager.clearFocus()
    }
    Row(Modifier.fillMaxWidth().height(40.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        val shape = RoundedCornerShape(11.dp)
        Row(
            Modifier
                .weight(1f)
                .fillMaxSize()
                .clip(shape)
                .background(theme.border.a(if (focused) 0.09f else 0.06f))
                .border(1.dp, if (focused) theme.accent.a(0.70f) else theme.border.a(0.13f), shape)
                .padding(start = 12.dp, end = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Icon(SearchIcon, contentDescription = null, tint = theme.border.a(0.5f), modifier = Modifier.size(14.dp))
            Box(Modifier.weight(1f), contentAlignment = Alignment.CenterStart) {
                if (query.isEmpty()) {
                    Text(placeholder, color = theme.border.a(0.42f), fontFamily = theme.fontFamily, fontSize = 13.sp.scaled(theme.fontScale), maxLines = 1, overflow = TextOverflow.Ellipsis)
                }
                BasicTextField(
                    value = query,
                    onValueChange = onQuery,
                    singleLine = true,
                    textStyle = TextStyle(color = Color.White, fontFamily = theme.fontFamily, fontSize = 13.sp.scaled(theme.fontScale),
                        textAlign = if (isRtlText(query)) TextAlign.Right else TextAlign.Left,
                        textDirection = if (isRtlText(query)) TextDirection.Rtl else TextDirection.Ltr),
                    cursorBrush = SolidColor(theme.accent),
                    keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                    keyboardActions = KeyboardActions(onSearch = { submit() }),
                    modifier = Modifier.fillMaxWidth().onFocusChanged { focused = it.isFocused },
                )
            }
            if (query.isNotEmpty()) {
                GlassButton(onClick = { onQuery("") }, modifier = Modifier.size(22.dp), shape = CircleShape, contentDescription = "Clear search") {
                    Icon(CloseIcon, contentDescription = null, tint = theme.border.a(0.75f), modifier = Modifier.size(11.dp))
                }
            }
        }
        if (online) {
            GlassButton(onClick = submit, modifier = Modifier.width(78.dp).fillMaxSize(), active = true) {
                Text(if (loading) "..." else "Search", color = theme.accent, fontFamily = theme.fontFamily, fontSize = 12.5.sp.scaled(theme.fontScale), fontWeight = FontWeight.SemiBold)
            }
        }
    }
}

@Composable
private fun EmptyText(text: String) {
    val theme = LocalFlyTheme.current
    Box(Modifier.fillMaxSize().padding(horizontal = 20.dp), contentAlignment = Alignment.Center) {
        Text(text, color = theme.border.a(0.45f), fontFamily = theme.fontFamily, fontSize = 13.sp.scaled(theme.fontScale), textAlign = TextAlign.Center)
    }
}

@Composable
private fun TrackList(vm: PlayerViewModel, tracks: List<Track>, actions: LibraryActions, empty: String?) {
    if (tracks.isEmpty()) {
        if (empty != null) {
            EmptyText(empty)
        }
        return
    }
    LazyColumn(Modifier.fillMaxSize()) {
        itemsIndexed(tracks, key = { _, track -> track.id }) { index, track ->
            TrackRow(
                track = track,
                isPlaying = vm.currentId == track.id,
                isFavorite = vm.isFavorite(track),
                onPlay = { vm.play(tracks, index) },
                onLongPress = { vm.prewarmTrack(track); actions.onPick(track) },
                onFavorite = { vm.toggleFavorite(track) },
                onAddToPlaylist = { vm.prewarmTrack(track); actions.onPick(track) },
                onQueue = { vm.prewarmTrack(track); vm.queueNext(track) },
                onEdit = if (track.isLocal) { { actions.onEdit(track) } } else null,
                onArtistClick = if (track.artist.isNotBlank()) { { vm.openArtist(track) } } else null,
            )
        }
    }
}

@Composable
private fun PermissionNeeded(permanentlyDenied: Boolean, actions: LibraryActions) {
    val theme = LocalFlyTheme.current
    Column(Modifier.fillMaxSize().padding(20.dp), verticalArrangement = Arrangement.Center, horizontalAlignment = Alignment.CenterHorizontally) {
        Text("FlyPlayer needs access to your audio files to scan local music.", color = theme.border.a(0.62f), fontFamily = theme.fontFamily, fontSize = 13.sp.scaled(theme.fontScale), textAlign = TextAlign.Center)
        VSpace(14.dp)
        GlassButton(onClick = if (permanentlyDenied) actions.onOpenSettings else actions.onGrant, modifier = Modifier.height(34.dp), active = true) {
            GlassText(if (permanentlyDenied) "Open app settings" else "Allow access", color = theme.accent, size = 12.sp)
        }
        VSpace(8.dp)
        GlassButton(onClick = actions.onChooseFolder, modifier = Modifier.height(34.dp)) {
            GlassText("Choose Folder", size = 12.sp)
        }
    }
}

/** Desktop stacked collapsible playlist cards; open tracks derive live from `vm.playlists` with no hidden query filter. */
@Composable
private fun PlaylistCards(vm: PlayerViewModel, playlistFilter: String, actions: LibraryActions) {
    val theme = LocalFlyTheme.current
    if (vm.playlists.isEmpty()) {
        EmptyText("No playlists created yet.")
        return
    }
    val trimmedFilter = playlistFilter.trim()
    val visiblePlaylists = if (trimmedFilter.isEmpty()) {
        vm.playlists
    } else {
        vm.playlists.filter { it.name.contains(trimmedFilter, ignoreCase = true) }
    }
    if (visiblePlaylists.isEmpty()) {
        EmptyText("No matching playlists.")
        return
    }
    var openIds by rememberSaveable { mutableStateOf(setOf<String>()) }
    LazyColumn(Modifier.fillMaxSize(), verticalArrangement = Arrangement.spacedBy(10.dp)) {
        items(visiblePlaylists, key = { it.id }) { playlist ->
            val open = playlist.id in openIds
            val sort = vm.playlistSortModes[playlist.id] ?: PlaylistSortMode.Order
            val shown = remember(playlist.tracks, sort) { sortTracks(playlist.tracks, sort) }
            Column(
                Modifier.fillMaxWidth().glassCard(radius = 12.dp, fillAlpha = maxOf(theme.opacity * 0.65f, 0.18f)).padding(8.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                    Row(
                        Modifier
                            .weight(1f)
                            .heightIn(min = 44.dp)
                            .clip(RoundedCornerShape(8.dp))
                            .clickable(onClickLabel = if (open) "Collapse" else "Expand") {
                                openIds = if (open) openIds - playlist.id else openIds + playlist.id
                            }
                            .padding(horizontal = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(if (open) "v" else ">", color = theme.accent, fontFamily = theme.fontFamily, fontSize = 13.sp.scaled(theme.fontScale), fontWeight = FontWeight.Bold)
                        Text(playlist.name, color = Color.White, fontFamily = theme.fontFamily, fontSize = 13.sp.scaled(theme.fontScale), fontWeight = FontWeight.SemiBold, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f))
                        Box(Modifier.width(34.dp).height(20.dp).clip(RoundedCornerShape(6.dp)).background(theme.border.a(0.08f)), contentAlignment = Alignment.Center) {
                            Text("${playlist.tracks.size}", color = theme.border.a(0.75f), fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale))
                        }
                    }
                    val small = RoundedCornerShape(7.dp)
                    GlassButton(onClick = { actions.onShare(playlist.id) }, modifier = Modifier.height(26.dp), shape = small) {
                        Text("Share", color = theme.accent, fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale), modifier = Modifier.padding(horizontal = 7.dp))
                    }
                    GlassButton(onClick = { actions.onRename(playlist.id) }, modifier = Modifier.height(26.dp), shape = small) {
                        Text("Rename", color = Color.White, fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale), modifier = Modifier.padding(horizontal = 7.dp))
                    }
                    GlassButton(onClick = { actions.onDelete(playlist.id) }, modifier = Modifier.height(26.dp), shape = small) {
                        Text("Delete", color = theme.danger, fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale), modifier = Modifier.padding(horizontal = 7.dp))
                    }
                }
                Row(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    GlassButton(onClick = { vm.shufflePlaylist(playlist) }, enabled = playlist.tracks.isNotEmpty(), modifier = Modifier.height(28.dp)) {
                        GlassText("Shuffle", color = theme.accent)
                    }
                    GlassButton(onClick = { vm.cyclePlaylistSort(playlist) }, modifier = Modifier.height(28.dp)) {
                        GlassText("Sort: ${sort.label}")
                    }
                    GlassButton(onClick = { vm.dedupPlaylist(playlist) }, modifier = Modifier.height(28.dp)) {
                        GlassText("Dedup")
                    }
                }
                val offline = vm.playlistOfflineStats(playlist)
                val download = vm.offlineDownloadState
                val downloading = download.isDownloading && download.activePlaylistId == playlist.id
                Row(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                    GlassButton(onClick = {
                        if (offline.cached > 0) vm.removePlaylistOffline(playlist.id)
                        else vm.downloadPlaylistOffline(playlist.id)
                    }, enabled = !downloading && offline.total > 0, modifier = Modifier.height(28.dp)) {
                        GlassText(if (offline.cached > 0) "Remove Offline" else "Download Offline")
                    }
                    if (offline.isPartiallyOffline && !downloading) {
                        GlassButton(onClick = { vm.downloadPlaylistOffline(playlist.id) }, modifier = Modifier.height(28.dp)) {
                            GlassText("Resume Download")
                        }
                    }
                    GlassText(if (downloading) "Downloading ${download.completed}/${download.total}..." else "Offline ${offline.cached}/${offline.total}", color = theme.accent)
                    if (downloading) {
                        GlassButton(onClick = vm::cancelOfflineDownload, modifier = Modifier.height(28.dp)) { GlassText("Cancel") }
                    }
                }
                if (download.activePlaylistId == playlist.id && download.lastMessage.isNotBlank()) {
                    GlassText(download.lastMessage, color = theme.border)
                }
                if (open && shown.isEmpty()) {
                    Box(Modifier.fillMaxWidth().height(44.dp), contentAlignment = Alignment.Center) {
                        Text("No songs in this playlist yet.", color = theme.border.a(0.45f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
                    }
                }
                if (open) {
                    shown.forEachIndexed { index, track ->
                        if (sort == PlaylistSortMode.Order) {
                            val originalIndex = playlist.tracks.indexOfFirst { it.id == track.id }
                            if (originalIndex >= 0) {
                                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End) {
                                    ReorderButtons(originalIndex, playlist.tracks.size) { to -> vm.movePlaylistTrack(playlist, originalIndex, to) }
                                }
                            }
                        }
                        TrackRow(
                            track = track,
                            isPlaying = vm.currentId == track.id,
                            isFavorite = vm.isFavorite(track),
                            onPlay = { vm.play(shown, index) },
                            onLongPress = { vm.prewarmTrack(track); actions.onPick(track) },
                            onFavorite = { vm.toggleFavorite(track) },
                            onRemove = { vm.removeFromPlaylist(playlist, track) },
                            height = 54.dp,
                            onAddToPlaylist = { vm.prewarmTrack(track); actions.onPick(track) },
                            onQueue = { vm.prewarmTrack(track); vm.queueNext(track) },
                            onEdit = if (track.isLocal) { { actions.onEdit(track) } } else null,
                            onArtistClick = if (track.artist.isNotBlank()) { { vm.openArtist(track) } } else null,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun rememberPositionMs(vm: PlayerViewModel): Long {
    var position by remember { mutableLongStateOf(0L) }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(vm.controller, lifecycle) {
        // Only poll while visible; no wasted wakeups with the screen off.
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                position = vm.controller?.currentPosition ?: 0L
                delay(500)
            }
        }
    }
    return position
}

/** One detector per element so horizontal skip and vertical expand/collapse don't fight. */
private fun Modifier.swipe(
    key: Any,
    onLeft: () -> Unit,
    onRight: () -> Unit,
    onUp: () -> Unit = {},
    onDown: () -> Unit = {},
) = pointerInput(key) {
    var dx = 0f
    var dy = 0f
    detectDragGestures(
        onDragStart = {
            dx = 0f
            dy = 0f
        },
        onDragEnd = {
            if (abs(dx) > abs(dy)) {
                if (dx < -SWIPE_THRESHOLD_PX) {
                    onLeft()
                } else if (dx > SWIPE_THRESHOLD_PX) {
                    onRight()
                }
            } else {
                if (dy < -SWIPE_THRESHOLD_PX) {
                    onUp()
                } else if (dy > SWIPE_THRESHOLD_PX) {
                    onDown()
                }
            }
        },
        onDrag = { change, amount ->
            change.consume()
            dx += amount.x
            dy += amount.y
        },
    )
}

/** Phone-only compact bar in the desktop glass style; tap or swipe up opens the full now-playing card. */
@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun MiniPlayer(vm: PlayerViewModel, art: ImageBitmap?, onExpand: () -> Unit) {
    val theme = LocalFlyTheme.current
    val position = rememberPositionMs(vm)
    Column(Modifier.fillMaxWidth().glassCard(fillAlpha = maxOf(theme.opacity * 0.50f, 0.12f))) {
        Row(
            Modifier
                .fillMaxWidth()
                .heightIn(min = if (theme.uiDensity == UiDensity.Compact) 52.dp else 62.dp)
                .combinedClickable(onClickLabel = "Open player", onClick = onExpand)
                // Swipe left/right to skip, up to open the full player.
                .swipe(vm, onLeft = { vm.next() }, onRight = { vm.previous() }, onUp = onExpand)
                .padding(horizontal = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            ArtBox(art, 42.dp, 8.dp, 16.dp, 0.38f)
            Column(Modifier.weight(1f).padding(start = 2.dp)) {
                Text(vm.metadata.title?.toString().orEmpty(), color = Color.White, fontFamily = theme.fontFamily, fontSize = 13.sp.scaled(theme.fontScale), fontWeight = FontWeight.SemiBold, maxLines = 1, overflow = TextOverflow.Ellipsis)
                val miniArtist = vm.metadata.artist?.toString().orEmpty()
                val miniTrack = vm.currentTrack()
                Text(
                    miniArtist,
                    color = theme.border.a(if (miniTrack != null && miniArtist.isNotBlank()) 0.78f else 0.66f),
                    fontFamily = theme.fontFamily,
                    fontSize = 11.5.sp.scaled(theme.fontScale),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    style = if (miniTrack != null && miniArtist.isNotBlank()) TextStyle(textDecoration = TextDecoration.Underline) else TextStyle.Default,
                    modifier = if (miniTrack != null && miniArtist.isNotBlank()) {
                        Modifier.clickable(role = Role.Button, onClickLabel = "Open artist") { vm.openArtist(miniTrack) }
                    } else Modifier,
                )
                if (vm.isBuffering) {
                    Text("Buffering...", color = theme.accent.a(0.85f), fontFamily = theme.fontFamily, fontSize = 10.sp.scaled(theme.fontScale), maxLines = 1)
                }
            }
            PlayButton(vm, size = 42)
            GlassButton(onClick = { vm.next() }, modifier = Modifier.size(38.dp), shape = CircleShape, contentDescription = "Next") {
                Icon(NextIcon, contentDescription = null, tint = Color.White, modifier = Modifier.size(18.dp))
            }
        }
        // Hairline progress along the card's bottom edge (locked LTR for RTL locales).
        CompositionLocalProvider(LocalLayoutDirection provides LayoutDirection.Ltr) {
            Box(Modifier.fillMaxWidth().height(2.dp).background(theme.border.a(0.10f))) {
                Box(Modifier.fillMaxWidth(if (vm.durationMs > 0) (position.toFloat() / vm.durationMs).coerceIn(0f, 1f) else 0f).height(2.dp).background(theme.accent))
            }
        }
    }
}

/** Desktop "Frosted luminous" play button: white disc, dark glyph. */
@Composable
private fun PlayButton(vm: PlayerViewModel, size: Int) {
    val theme = LocalFlyTheme.current
    Box(
        Modifier
            .size(size.dp)
            .clip(CircleShape)
            .background(theme.border.a(0.92f))
            .border(1.dp, Color.White, CircleShape)
            .clickable(onClickLabel = if (vm.showPause) "Pause" else "Play") { vm.togglePlay() },
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            if (vm.showPause) PauseIcon else PlayIcon,
            contentDescription = if (vm.showPause) "Pause" else "Play",
            tint = theme.playIcon,
            modifier = Modifier.size((size * 0.41f).dp),
        )
    }
}

/** Desktop right glass card. [onCollapse] is null in the wide side-by-side layout. */
@Composable
private fun NowPlaying(vm: PlayerViewModel, art: ImageBitmap?, ambient: Color, onAddToPlaylist: (Track) -> Unit,
    onLyrics: (Track) -> Unit, onQueue: () -> Unit, onSleepTimer: () -> Unit, onEqualizer: () -> Unit, onCollapse: (() -> Unit)?) {
    val theme = LocalFlyTheme.current
    val position = rememberPositionMs(vm)
    var dragFraction by remember { mutableFloatStateOf(-1f) }
    var volumeDrag by remember { mutableFloatStateOf(-1f) }
    val duration = vm.durationMs
    val hasTrack = vm.currentId != null
    val current = vm.currentTrack()
    val title = if (hasTrack) vm.metadata.title?.toString().orEmpty() else "Nothing playing"
    val artist = if (hasTrack) vm.metadata.artist?.toString().orEmpty() else "Pick a track from the list"
    val rtl = isRtlTrack(title, artist)

    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(start = 30.dp, end = 30.dp, top = 22.dp, bottom = 20.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(if (theme.uiDensity == UiDensity.Compact) 7.dp else 12.dp, Alignment.CenterVertically),
    ) {
        if (onCollapse != null) {
            Box(Modifier.fillMaxWidth()) {
                GlassButton(onClick = onCollapse, modifier = Modifier.size(32.dp), shape = RoundedCornerShape(9.dp), contentDescription = "Collapse player") {
                    Icon(CollapseIcon, contentDescription = null, tint = theme.border.a(0.8f), modifier = Modifier.size(18.dp))
                }
            }
        }

        // Album art stage with the ambient glow behind it.
        Box(
            Modifier
                .size(240.dp)
                .drawBehind {
                    drawCircle(Brush.radialGradient(listOf(ambient.a(0.32f), Color.Transparent), radius = size.minDimension * 0.72f))
                }
                .then(
                    if (onCollapse != null) {
                        // Swipe the art left/right to skip, down to collapse to the mini player.
                        Modifier.swipe(vm, onLeft = { vm.next() }, onRight = { vm.previous() }, onDown = onCollapse)
                    } else {
                        Modifier.swipe(vm, onLeft = { vm.next() }, onRight = { vm.previous() })
                    }
                ),
            contentAlignment = Alignment.Center,
        ) {
            ArtBox(art, 216.dp, 20.dp, 54.dp, 0.28f)
        }

        Column(Modifier.fillMaxWidth(), horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(3.dp)) {
            Text(
                title, color = Color.White, fontFamily = theme.fontFamily, fontSize = 18.sp.scaled(theme.fontScale), fontWeight = FontWeight.Bold, maxLines = 1, overflow = TextOverflow.Ellipsis,
                textAlign = if (rtl) TextAlign.Right else TextAlign.Center, style = TextStyle(textDirection = if (rtl) TextDirection.Rtl else TextDirection.Ltr),
                modifier = Modifier.fillMaxWidth(),
            )
            val artistClickable = current != null && artist.isNotBlank()
            val artistRtl = isRtlText(artist)
            Box(
                Modifier.fillMaxWidth(),
                contentAlignment = if (artistRtl) Alignment.CenterEnd else Alignment.Center,
            ) {
                Text(
                    artist,
                    color = theme.border.a(if (artistClickable) 0.80f else 0.68f),
                    fontFamily = theme.fontFamily,
                    fontSize = 13.sp.scaled(theme.fontScale),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    textAlign = if (artistRtl) TextAlign.Right else TextAlign.Center,
                    style = TextStyle(
                        textDirection = if (artistRtl) TextDirection.Rtl else TextDirection.Ltr,
                        textDecoration = if (artistClickable) TextDecoration.Underline else TextDecoration.None,
                    ),
                    modifier = if (artistClickable) {
                        Modifier.clickable(role = Role.Button, onClickLabel = "Open artist") { vm.openArtist(current!!) }
                    } else Modifier,
                )
            }
            if (vm.isBuffering) {
                Text("Buffering...", color = theme.accent.a(0.85f), fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale), maxLines = 1)
            }
        }

        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            GlassButton(onClick = { vm.toggleShuffle() }, active = vm.shuffleEnabled, modifier = Modifier.size(38.dp), contentDescription = "Shuffle") {
                Icon(ShuffleIcon, contentDescription = null, tint = if (vm.shuffleEnabled) theme.accent else theme.border.a(0.75f), modifier = Modifier.size(18.dp))
            }
            GlassButton(onClick = { current?.let(onLyrics) }, enabled = current != null, modifier = Modifier.height(32.dp), contentDescription = "Lyrics") {
                GlassText("Lyrics")
            }
            GlassButton(onClick = onQueue, modifier = Modifier.height(32.dp), contentDescription = "Queue") {
                GlassText("Queue")
            }
            GlassButton(onClick = onEqualizer, active = vm.uiSettings.toEqConfig().isActive(), modifier = Modifier.height(32.dp), contentDescription = "Equalizer") {
                GlassText("EQ")
            }
            val sleepActive = vm.sleepTimerOption != SleepTimerOption.Off
            val sleepLabel = when {
                vm.sleepTimerOption == SleepTimerOption.EndOfTrack -> "End"
                vm.sleepTimerRemainingSec > 0 -> formatSleepRemaining(vm.sleepTimerRemainingSec)
                else -> "Sleep"
            }
            GlassButton(onClick = onSleepTimer, active = sleepActive, modifier = Modifier.height(32.dp), contentDescription = "Sleep Timer") {
                GlassText(sleepLabel, if (sleepActive) theme.accent else theme.border)
            }
        }

        CompositionLocalProvider(LocalLayoutDirection provides LayoutDirection.Ltr) {
            Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                val shownFraction = if (dragFraction >= 0f) dragFraction else if (duration > 0) position.toFloat() / duration else 0f
                HairlineSlider(
                    value = shownFraction,
                    onMove = { dragFraction = it },
                    // Seek on release, like desktop, so dragging doesn't spam the player.
                    onRelease = { fraction ->
                        if (duration > 0) {
                            vm.seekTo((fraction * duration).toLong())
                        }
                        dragFraction = -1f
                    },
                    modifier = Modifier.fillMaxWidth(),
                    label = "Seek",
                )
                Row(Modifier.fillMaxWidth()) {
                    Text(formatDuration((shownFraction * duration).toLong()), color = theme.border.a(0.55f), fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale))
                    Spacer(Modifier.weight(1f))
                    Text(formatDuration(duration), color = theme.border.a(0.55f), fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale))
                }
            }
        }

        Row(Modifier.height(56.dp), horizontalArrangement = Arrangement.spacedBy(14.dp), verticalAlignment = Alignment.CenterVertically) {
            val repeatOn = vm.repeatMode != Player.REPEAT_MODE_OFF
            val repeatLabel = when (vm.repeatMode) {
                Player.REPEAT_MODE_ONE -> {
                    "Repeat one"
                }
                Player.REPEAT_MODE_ALL -> {
                    "Repeat all"
                }
                else -> {
                    "Repeat off"
                }
            }
            GlassButton(onClick = { vm.cycleRepeat() }, modifier = Modifier.size(38.dp), active = repeatOn, shape = CircleShape, contentDescription = repeatLabel) {
                Icon(RepeatIcon, contentDescription = null, tint = if (repeatOn) theme.accent else theme.border.a(0.75f), modifier = Modifier.size(16.dp))
                if (vm.repeatMode == Player.REPEAT_MODE_ONE) {
                    // Desktop "1" badge on the repeat button.
                    Box(
                        Modifier.align(Alignment.BottomEnd).padding(end = 4.dp, bottom = 4.dp).size(11.dp).clip(CircleShape)
                            .background(theme.bg.a(0.92f)).border(1.dp, theme.accent, CircleShape),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text("1", color = theme.accent, fontFamily = theme.fontFamily, fontSize = 7.5.sp.scaled(theme.fontScale), fontWeight = FontWeight.ExtraBold)
                    }
                }
            }
            GlassButton(onClick = { vm.previous() }, modifier = Modifier.size(42.dp), shape = CircleShape, contentDescription = "Previous") {
                Icon(PrevIcon, contentDescription = null, tint = Color.White, modifier = Modifier.size(18.dp))
            }
            PlayButton(vm, size = 54)
            GlassButton(onClick = { vm.next() }, modifier = Modifier.size(42.dp), shape = CircleShape, contentDescription = "Next") {
                Icon(NextIcon, contentDescription = null, tint = Color.White, modifier = Modifier.size(18.dp))
            }
            val favorite = current != null && vm.isFavorite(current)
            GlassButton(
                onClick = { current?.let { vm.toggleFavorite(it) } },
                modifier = Modifier.size(38.dp),
                active = favorite,
                enabled = current != null,
                shape = CircleShape,
            ) {
                HeartIcon(favorite, 16.dp, 0.75f)
            }
        }

        CompositionLocalProvider(LocalLayoutDirection provides LayoutDirection.Ltr) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                Icon(VolumeIcon, contentDescription = null, tint = theme.border.a(0.68f), modifier = Modifier.size(15.dp))
                val displayVol = (if (volumeDrag >= 0f) volumeDrag else vm.volume).coerceIn(0f, 1f)
                HairlineSlider(
                    value = displayVol,
                    onMove = { value ->
                        volumeDrag = value
                        vm.changeVolume(value)
                    },
                    onRelease = { value ->
                        vm.changeVolume(value)
                        volumeDrag = -1f
                    },
                    modifier = Modifier.width(128.dp).pointerInput(vm) {
                        awaitPointerEventScope {
                            while (true) {
                                val event = awaitPointerEvent()
                                if (event.type != PointerEventType.Scroll) continue
                                val change = event.changes.firstOrNull() ?: continue
                                if (!change.isConsumed && change.scrollDelta.y != 0f) {
                                    vm.changeVolume(wheelVolume(vm.volume, change.scrollDelta.y))
                                    change.consume()
                                }
                            }
                        }
                    },
                    label = "Volume",
                )
                Text("${(displayVol * 100f).roundToInt()}%", color = theme.border, fontSize = 11.sp.scaled(theme.fontScale), fontFamily = theme.fontFamily)
                GlassButton(
                    onClick = { current?.let(onAddToPlaylist) },
                    modifier = Modifier.widthIn(min = 96.dp).height(30.dp),
                    enabled = current != null,
                    shape = RoundedCornerShape(9.dp),
                    contentDescription = "Add to Playlist",
                ) {
                    Row(
                        Modifier.padding(horizontal = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Icon(PlaylistAddIcon, contentDescription = null, tint = theme.accent, modifier = Modifier.size(14.dp))
                        Text(
                            "Playlist",
                            color = Color.White,
                            fontSize = 11.5.sp.scaled(theme.fontScale),
                            fontFamily = theme.fontFamily,
                            fontWeight = FontWeight.Medium,
                            maxLines = 1,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun ArtistSheet(vm: PlayerViewModel, onPick: (Track) -> Unit, onEdit: (Track) -> Unit) {
    val theme = LocalFlyTheme.current
    val context = LocalContext.current
    val rtl = isRtlText(vm.artistName)
    val browserUrl = vm.artistBrowserUrl
    GlassModal(onDismiss = { vm.closeArtist() }, maxWidth = 440.dp) {
        Row(
            Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Text(
                vm.artistName,
                color = Color.White,
                fontFamily = theme.fontFamily,
                fontSize = 15.sp.scaled(theme.fontScale),
                fontWeight = FontWeight.Bold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                textAlign = if (rtl) TextAlign.Right else TextAlign.Left,
                style = TextStyle(textDirection = if (rtl) TextDirection.Rtl else TextDirection.Ltr),
                modifier = Modifier.weight(1f),
            )
            if (vm.artistSource.isNotBlank()) {
                Box(
                    Modifier
                        .clip(RoundedCornerShape(6.dp))
                        .background(theme.accent.a(0.16f))
                        .border(1.dp, theme.accent.a(0.45f), RoundedCornerShape(6.dp))
                        .padding(horizontal = 7.dp, vertical = 2.dp),
                ) {
                    Text(
                        vm.artistSource,
                        color = theme.accent,
                        fontFamily = theme.fontFamily,
                        fontSize = 10.5.sp.scaled(theme.fontScale),
                        fontWeight = FontWeight.SemiBold,
                    )
                }
            }
            GlassButton(onClick = { vm.closeArtist() }, modifier = Modifier.size(28.dp), shape = CircleShape, contentDescription = "Close artist view") {
                Icon(CloseIcon, contentDescription = null, tint = theme.border.a(0.8f), modifier = Modifier.size(13.dp))
            }
        }
        Row(
            Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            GlassButton(
                onClick = { vm.playArtistAll(shuffle = false) },
                enabled = vm.artistTracks.isNotEmpty(),
                active = true,
                modifier = Modifier.height(32.dp),
            ) {
                GlassText("Play All", color = theme.accent)
            }
            GlassButton(
                onClick = { vm.playArtistAll(shuffle = true) },
                enabled = vm.artistTracks.isNotEmpty(),
                modifier = Modifier.height(32.dp),
            ) {
                GlassText("Shuffle")
            }
            if (!browserUrl.isNullOrBlank()) {
                GlassButton(
                    onClick = {
                        runCatching {
                            context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(browserUrl)))
                        }
                    },
                    modifier = Modifier.height(32.dp),
                ) {
                    GlassText("Open in Browser")
                }
            }
        }
        when {
            vm.artistLoading -> RtlLabel("Loading tracks...", color = theme.border.a(0.65f))
            vm.artistError != null -> RtlLabel(vm.artistError.orEmpty(), color = theme.border.a(0.65f))
            vm.artistTracks.isEmpty() -> RtlLabel("No tracks found for this artist.", color = theme.border.a(0.65f))
            else -> {
                LazyColumn(
                    Modifier.fillMaxWidth().heightIn(max = 360.dp),
                    verticalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    itemsIndexed(vm.artistTracks, key = { _, track -> track.id }) { index, track ->
                        TrackRow(
                            track = track,
                            isPlaying = vm.currentId == track.id,
                            isFavorite = vm.isFavorite(track),
                            onPlay = { vm.play(vm.artistTracks, index) },
                            onLongPress = { vm.prewarmTrack(track); onPick(track) },
                            onFavorite = { vm.toggleFavorite(track) },
                            onAddToPlaylist = { vm.prewarmTrack(track); onPick(track) },
                            onQueue = { vm.prewarmTrack(track); vm.queueNext(track) },
                            onEdit = if (track.isLocal) { { onEdit(track) } } else null,
                            height = 54.dp,
                        )
                    }
                }
            }
        }
        GlassButton(onClick = { vm.closeArtist() }, modifier = Modifier.fillMaxWidth().height(30.dp)) {
            GlassText("Close")
        }
    }
}

@Composable
private fun ModalHost(vm: PlayerViewModel, modal: Modal, settings: UiSettings, onPreview: (UiSettings) -> Unit, onClearPlaylistFilter: () -> Unit, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    when (modal) {
        Modal.Settings -> SettingsModal(vm, settings, onPreview, onClose) { draft ->
            vm.updateUiSettings(draft, onClose)
        }
        is Modal.Picker -> {
            PlaylistPickerModal(vm, modal.track, onClearPlaylistFilter, onClose)
        }
        Modal.NewPlaylist -> {
            NameModal("New Playlist", "", onClose) { name ->
                onClearPlaylistFilter()
                vm.createPlaylist(name)
            }
        }
        is Modal.Rename -> {
            val target = resolvePlaylist(vm.playlists, modal.playlistId)
            if (target == null) {
                LaunchedEffect(modal.playlistId) { onClose() }
            } else {
                NameModal("Rename Playlist", target.name, onClose) { name -> vm.renamePlaylist(target, name) }
            }
        }
        is Modal.Delete -> {
            val target = resolvePlaylist(vm.playlists, modal.playlistId)
            if (target == null) {
                LaunchedEffect(modal.playlistId) { onClose() }
            } else {
                GlassModal(onDismiss = onClose) {
                    ModalTitle("Delete \"${target.name}\"?")
                    Text("The songs stay where they are; only the playlist is removed.", color = theme.border.a(0.6f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
                    ModalButtons("Cancel", onClose, "Delete", {
                        vm.deletePlaylist(target)
                        onClose()
                    }, confirmColor = theme.danger)
                }
            }
        }
        is Modal.Share -> {
            ShareModal(vm, modal.playlistId, onClose)
        }
        Modal.Import -> {
            ShareModal(vm, null, onClose)
        }
        Modal.Queue -> QueueModal(vm, onClose)
        is Modal.Lyrics -> LyricsModal(vm, modal.track, onClose)
        Modal.Stats -> StatsModal(vm, onClose)
        Modal.Jam -> JamModal(vm, onClose)
        Modal.SleepTimer -> SleepTimerModal(vm, onClose)
        Modal.Equalizer -> EqualizerModal(vm, onClose)
        is Modal.TagEditor -> TagEditorModal(vm, modal.track, onClose)
    }
}

@Composable
private fun SettingsModal(vm: PlayerViewModel, draft: UiSettings, onPreview: (UiSettings) -> Unit, onClose: () -> Unit, onSave: (UiSettings) -> Unit) {
    val theme = LocalFlyTheme.current
    var hex by remember { mutableStateOf(draft.customAccentHex) }
    val invalid = hex.isNotBlank() && normalizeHexColor(hex, "").isEmpty()
    GlassModal(onDismiss = onClose, maxWidth = 420.dp) {
        ModalTitle("Settings")
        Text("FlyPlayer — עברית 123", color = theme.accent, fontFamily = theme.fontFamily, fontSize = 16.sp.scaled(theme.fontScale), fontWeight = FontWeight.SemiBold,
            modifier = Modifier.fillMaxWidth().glassCard(12.dp).padding(if (theme.uiDensity == UiDensity.Compact) 8.dp else 14.dp))
        Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(7.dp)) {
            ModalTitle("Offline Cache")
            GlassText("${android.text.format.Formatter.formatFileSize(LocalContext.current, vm.offlineCacheBytes)} · ${vm.offlineTrackCount} cached tracks", color = theme.border)
            GlassButton(onClick = { vm.clearOfflineCache() }) { GlassText("Clear Offline Cache", color = theme.danger) }
            SettingChoices("Font Choice", FontChoice.entries, draft.fontChoice, { it.label }) { onPreview(draft.copy(fontChoice = it)) }
            SettingChoices("Font Scale", FontScale.entries, draft.fontScale, { it.label }) { onPreview(draft.copy(fontScale = it)) }
            ModalTitle("Glass Theme Preset")
            GlassThemePreset.entries.chunked(3).forEach { group ->
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                    group.forEach { preset ->
                        GlassButton(onClick = {
                            hex = ""
                            onPreview(draft.copy(themePreset = preset, customAccentHex = ""))
                        }, active = draft.themePreset == preset, modifier = Modifier.weight(1f).height(34.dp)) {
                            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                                Box(Modifier.size(12.dp).background(Color(android.graphics.Color.parseColor(preset.accentHex)), CircleShape))
                                Text(preset.label, color = theme.border, fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale), maxLines = 1)
                            }
                        }
                    }
                }
            }
            Text("Custom accent (#RGB or #RRGGBB)", color = if (invalid) theme.danger else theme.border, fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
            GlassInput(hex, { input ->
                hex = input
                val normalized = normalizeHexColor(input, "")
                if (input.isBlank() || normalized.isNotEmpty()) onPreview(draft.copy(customAccentHex = normalized))
            }, Modifier.semantics { contentDescription = "Custom accent" }, singleLine = true)
            SettingChoices("UI Density", UiDensity.entries, draft.uiDensity, { it.label }) { onPreview(draft.copy(uiDensity = it)) }
            ModalTitle("Welcome Name")
            GlassInput(draft.displayName, { onPreview(draft.copy(displayName = it)) },
                Modifier.semantics { contentDescription = "Welcome Name" }, singleLine = true)
            SettingChoices("Start Screen", listOf(true, false), draft.startOnHome, { if (it) "Home Screen" else "Keep Legacy Screen" }) {
                onPreview(draft.copy(startOnHome = it))
            }
            SettingChoices("Loudness Normalization", listOf(false, true), draft.loudnessNorm, { if (it) "On" else "Off" }) {
                onPreview(draft.copy(loudnessNorm = it))
            }
            SettingChoices("Auto Light Sleep", listOf(true, false), draft.autoSleep, { if (it) "On" else "Off" }) {
                onPreview(draft.copy(autoSleep = it))
            }
            SettingChoices("YouTube Radio Autoplay", listOf(false, true), draft.radioAutoplay, { if (it) "On" else "Off" }) {
                onPreview(draft.copy(radioAutoplay = it))
            }
            ModalTitle("Jam Relay URL")
            Text("Default: $DEFAULT_JAM_RELAY_URL", color = theme.border.a(0.6f), fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale))
            GlassInput(draft.jamRelayUrl, { onPreview(draft.copy(jamRelayUrl = it)) },
                Modifier.semantics { contentDescription = "Jam Relay URL" }, singleLine = true)
        }
        ModalButtons("Cancel", onClose, "Save", { onSave(draft) }, confirmEnabled = !invalid)
    }
}

@Composable
private fun <T> SettingChoices(title: String, choices: List<T>, selected: T, label: (T) -> String, onSelect: (T) -> Unit) {
    val theme = LocalFlyTheme.current
    ModalTitle(title)
    Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        choices.forEach { choice ->
            GlassButton({ onSelect(choice) }, Modifier.height(32.dp), active = choice == selected) {
                GlassText(label(choice), if (choice == selected) theme.accent else theme.border)
            }
        }
    }
}

@Composable
private fun EqualizerModal(vm: PlayerViewModel, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    val config = vm.uiSettings.toEqConfig()
    GlassModal(onDismiss = onClose, maxWidth = 420.dp) {
        ModalTitle("Equalizer")
        Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(7.dp)) {
            SettingChoices("Equalizer", listOf(true, false), config.enabled, { if (it) "On" else "Off" }) {
                vm.updateEq(config.copy(enabled = it))
            }
            SettingChoices("Preset", EqPreset.entries, EqPreset.entries.find { it.label == config.preset }, { it?.label ?: "Custom" }) { preset ->
                if (preset != null) vm.updateEq(config.select(preset))
            }
            listOf("60 Hz", "230 Hz", "910 Hz", "3.6 kHz", "14 kHz").forEachIndexed { index, label ->
                Text("$label: ${String.format(Locale.US, "%+.1f", config.bands[index])} dB", color = theme.border, fontFamily = theme.fontFamily)
                val update: (Float) -> Unit = { fraction ->
                    val latest = vm.uiSettings.toEqConfig()
                    vm.updateEq(latest.adjustBand(index, fraction))
                }
                HairlineSlider((config.bands[index] + 12f) / 24f, update, update, Modifier.fillMaxWidth(), "$label gain (-12 to +12 dB)")
            }
            SettingChoices("Bass Boost", listOf(true, false), config.bassBoostEnabled, { if (it) "On" else "Off" }) {
                vm.updateEq(config.copy(enabled = config.enabled || it, bassBoostEnabled = it))
            }
            Text("Bass Boost: ${config.bassBoostAmount}%", color = theme.border, fontFamily = theme.fontFamily)
            val updateBass: (Float) -> Unit = { fraction ->
                val latest = vm.uiSettings.toEqConfig()
                val amount = (fraction * 100f).roundToInt()
                vm.updateEq(latest.copy(
                    enabled = latest.enabled || amount > 0,
                    bassBoostEnabled = latest.bassBoostEnabled || amount > 0,
                    bassBoostAmount = amount,
                ))
            }
            HairlineSlider(config.bassBoostAmount / 100f, updateBass, updateBass, Modifier.fillMaxWidth(), "Bass Boost (0 to 100%)")
            Text("Pre-amp: ${String.format(Locale.US, "%.1f", config.preampHeadroomDb())} dB", color = theme.accent, fontFamily = theme.fontFamily)
        }
        ModalButtons("Reset", { vm.updateEq(EqConfig()) }, "Close", onClose)
    }
}

@Composable
private fun ReorderButtons(index: Int, count: Int, onMove: (Int) -> Unit) {
    val theme = LocalFlyTheme.current
    GlassButton(onClick = { onMove(index - 1) }, enabled = index > 0, modifier = Modifier.size(30.dp), contentDescription = "Move up") {
        Icon(ArrowUpIcon, contentDescription = null, tint = theme.accent, modifier = Modifier.size(14.dp))
    }
    GlassButton(onClick = { onMove(index + 1) }, enabled = index < count - 1, modifier = Modifier.size(30.dp), contentDescription = "Move down") {
        Icon(ArrowDownIcon, contentDescription = null, tint = theme.accent, modifier = Modifier.size(14.dp))
    }
}

@Composable
private fun RtlLabel(text: String, rtl: Boolean = isRtlText(text), color: Color = Color.White) {
    val theme = LocalFlyTheme.current
    Text(text, color = color, fontFamily = theme.fontFamily, fontSize = 13.sp.scaled(theme.fontScale),
        textAlign = if (rtl) TextAlign.Right else TextAlign.Left,
        style = TextStyle(textDirection = if (rtl) TextDirection.Rtl else TextDirection.Ltr),
        modifier = Modifier.fillMaxWidth())
}

@Composable
private fun QueueModal(vm: PlayerViewModel, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    GlassModal(onDismiss = onClose, maxWidth = 420.dp) {
        ModalTitle("Up Next (${vm.upNextItems.size})")
        if (vm.upNextItems.isEmpty()) RtlLabel("Queue is empty.", color = theme.border.a(0.6f))
        LazyColumn(Modifier.fillMaxWidth().heightIn(max = 340.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            itemsIndexed(vm.upNextItems) { index, track ->
                Column(Modifier.glassCard(radius = 10.dp).padding(8.dp)) {
                    Column(Modifier.fillMaxWidth().clickable(onClickLabel = "Play queued track") { vm.playUpNextAt(index) }.padding(vertical = 6.dp)) {
                        RtlLabel(track.title, isRtlTrack(track.title, track.artist))
                        RtlLabel(track.artist, color = theme.border.a(0.6f))
                    }
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End, verticalAlignment = Alignment.CenterVertically) {
                        ReorderButtons(index, vm.upNextItems.size) { vm.moveUpNext(index, it) }
                        GlassButton(onClick = { vm.removeUpNext(index) }, modifier = Modifier.size(30.dp), contentDescription = "Remove from queue") {
                            Icon(TrashIcon, contentDescription = null, tint = theme.danger, modifier = Modifier.size(14.dp))
                        }
                    }
                }
            }
        }
        ModalButtons("Close", onClose, "Clear", { vm.clearUpNext() }, confirmEnabled = vm.upNextItems.isNotEmpty())
    }
}

@Composable
private fun LyricsModal(vm: PlayerViewModel, track: Track, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    DisposableEffect(vm) { onDispose { vm.closeLyrics() } }
    // Fetch again only when the open modal follows playback to another track.
    var loadedId by remember(track.id) { mutableStateOf(track.id) }
    val current = vm.currentTrack() ?: track
    LaunchedEffect(current.id) {
        if (current.id != loadedId) {
            loadedId = current.id
            vm.openLyrics(current)
        }
    }
    val position = rememberPositionMs(vm)
    val result = vm.lyricsResult
    val active = result?.takeIf { it.synced }?.let { Lyrics.activeLineIndex(it.lines, position / 1000.0) } ?: -1
    val listState = rememberLazyListState()
    LaunchedEffect(result, active) {
        if (active >= 0) listState.animateScrollToItem(active)
    }
    GlassModal(onDismiss = onClose, maxWidth = 420.dp) {
        ModalTitle("Lyrics")
        RtlLabel(current.title, isRtlTrack(current.title, current.artist))
        RtlLabel(current.artist, color = theme.border.a(0.6f))
        when {
            vm.lyricsLoading -> RtlLabel("Loading lyrics...", color = theme.border.a(0.6f))
            vm.lyricsError != null -> RtlLabel(vm.lyricsError.orEmpty(), color = theme.border.a(0.6f))
            result != null -> {
                LazyColumn(Modifier.fillMaxWidth().heightIn(max = 360.dp), state = listState, verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    itemsIndexed(result.lines) { index, line ->
                        Box(Modifier.fillMaxWidth().clip(RoundedCornerShape(8.dp))
                            .background(if (index == active) theme.accent.a(0.14f) else Color.Transparent).padding(8.dp)) {
                            RtlLabel(line.text, line.isRtl, if (index == active) theme.accent else theme.border.a(0.75f))
                        }
                    }
                }
            }
        }
        GlassButton(onClick = onClose, modifier = Modifier.fillMaxWidth().height(30.dp)) { GlassText("Close") }
    }
}

@Composable
private fun JamModal(vm: PlayerViewModel, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    val context = LocalContext.current
    var joinInput by remember { mutableStateOf("") }
    var copiedNotice by remember { mutableStateOf("") }
    val copyText: (String, String) -> Unit = { label, text ->
        val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        clipboard.setPrimaryClip(ClipData.newPlainText(label, text))
        copiedNotice = "$label copied"
    }

    GlassModal(onDismiss = onClose, maxWidth = 360.dp) {
        ModalTitle("Jam")
        if (vm.jamRole != JamRole.Idle) {
            val code = vm.jamRoomCode.orEmpty()
            val roleLabel = if (vm.jamRole == JamRole.Host) "Hosting" else "Listening"
            Column(Modifier.fillMaxWidth().glassCard(10.dp).padding(10.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    Box(Modifier.size(8.dp).clip(CircleShape).background(theme.accent))
                    Text(
                        "$roleLabel • ${vm.jamStatus.ifBlank { "Live" }}",
                        color = theme.accent,
                        fontFamily = theme.fontFamily,
                        fontSize = 12.sp.scaled(theme.fontScale),
                        fontWeight = FontWeight.SemiBold,
                    )
                }
                Text(
                    code,
                    color = Color.White,
                    fontFamily = theme.fontFamily,
                    fontSize = 14.sp.scaled(theme.fontScale),
                    fontWeight = FontWeight.Bold,
                )
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    GlassButton(
                        onClick = { copyText("Invite link", Jam.jamInviteLink(code)) },
                        modifier = Modifier.weight(1f).height(32.dp),
                    ) { GlassText("Copy Invite Link", theme.accent, 11.sp) }
                    GlassButton(
                        onClick = { copyText("Code", code) },
                        modifier = Modifier.weight(1f).height(32.dp),
                    ) { GlassText("Copy Code", size = 11.sp) }
                }
                if (copiedNotice.isNotEmpty()) {
                    Text(copiedNotice, color = theme.border.a(0.75f), fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale))
                }
            }
            GlassButton(
                onClick = { vm.leaveJam() },
                modifier = Modifier.fillMaxWidth().height(34.dp),
            ) { GlassText("Leave Jam", theme.danger) }
        } else {
            Text(
                "Listen together over HTTPS. Share a room code or invite link so friends sync automatically.",
                color = theme.border.a(0.7f),
                fontFamily = theme.fontFamily,
                fontSize = 12.sp.scaled(theme.fontScale),
            )
            GlassButton(
                onClick = { vm.hostJam() },
                modifier = Modifier.fillMaxWidth().height(36.dp),
            ) { GlassText("Host a Jam", theme.accent) }
            Text("Join a Jam (code or link)", color = theme.border.a(0.8f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
            GlassInput(
                joinInput,
                { joinInput = it },
                Modifier.semantics { contentDescription = "Jam code or link" },
                singleLine = true,
                onDone = { vm.joinJam(joinInput) },
            )
            GlassButton(
                onClick = { vm.joinJam(joinInput) },
                enabled = joinInput.isNotBlank(),
                modifier = Modifier.fillMaxWidth().height(34.dp),
            ) { GlassText("Join") }
        }
        vm.jamError?.let { err ->
            Text(err, color = theme.danger, fontFamily = theme.fontFamily, fontSize = 11.sp.scaled(theme.fontScale))
        }
        GlassButton(onClick = onClose, modifier = Modifier.fillMaxWidth().height(30.dp)) {
            GlassText("Close", theme.border.a(0.8f))
        }
    }
}

@Composable
private fun SleepTimerModal(vm: PlayerViewModel, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    GlassModal(onDismiss = onClose, maxWidth = 300.dp) {
        ModalTitle("Sleep Timer")
        if (vm.sleepTimerOption != SleepTimerOption.Off && vm.sleepTimerRemainingSec > 0) {
            Text(
                "Remaining: ${formatSleepRemaining(vm.sleepTimerRemainingSec)}",
                color = theme.accent,
                fontFamily = theme.fontFamily,
                fontSize = 12.sp.scaled(theme.fontScale),
            )
        }
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            SleepTimerOption.entries.forEach { option ->
                val selected = vm.sleepTimerOption == option
                GlassButton(
                    onClick = {
                        vm.setSleepTimer(option)
                        onClose()
                    },
                    active = selected,
                    modifier = Modifier.fillMaxWidth().height(34.dp),
                ) {
                    GlassText(option.label, if (selected) theme.accent else Color.White)
                }
            }
        }
        GlassButton(onClick = onClose, modifier = Modifier.fillMaxWidth().height(30.dp)) {
            GlassText("Close", theme.border.a(0.8f))
        }
    }
}

@Composable
private fun StatsModal(vm: PlayerViewModel, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    var confirmReset by remember { mutableStateOf(false) }
    val summary = vm.wrappedSummary
    GlassModal(onDismiss = onClose, maxWidth = 420.dp) {
        ModalTitle("Mini-Wrapped")
        if (summary == null) {
            RtlLabel("Loading stats...", color = theme.border.a(0.6f))
        } else {
            Column(Modifier.fillMaxWidth().heightIn(max = 400.dp).verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                RtlLabel("Total Plays: ${summary.totalPlays}")
                RtlLabel("Total Time: ${summary.formattedTime}")
                ModalTitle("Top 10 Songs")
                summary.topTracks.forEachIndexed { index, song ->
                    Column {
                        RtlLabel("${index + 1}. ${song.title}", isRtlTrack(song.title, song.artist), theme.accent)
                        RtlLabel(song.artist, color = theme.border.a(0.7f))
                        RtlLabel("${song.plays} plays · ${StatsStore.formatListeningTime(song.totalSeconds)}", color = theme.border.a(0.6f))
                    }
                }
                ModalTitle("Top 10 Artists")
                summary.topArtists.forEachIndexed { index, artist ->
                    RtlLabel("${index + 1}. ${artist.name}", artist.isRtl, theme.accent)
                    RtlLabel("${artist.plays} plays · ${StatsStore.formatListeningTime(artist.totalSeconds)}", color = theme.border.a(0.6f))
                }
            }
        }
        ModalButtons("Close", onClose, if (confirmReset) "Confirm Reset" else "Reset", {
            if (confirmReset) {
                vm.resetStats()
                confirmReset = false
            } else confirmReset = true
        }, confirmColor = theme.danger, confirmEnabled = summary != null)
    }
}

@Composable
private fun TagEditorModal(vm: PlayerViewModel, track: Track, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    val scope = rememberCoroutineScope()
    var title by rememberSaveable(track.id) { mutableStateOf(track.title) }
    var artist by rememberSaveable(track.id) { mutableStateOf(track.artist) }
    var album by rememberSaveable(track.id) { mutableStateOf("") }
    var cover by rememberSaveable(track.id) { mutableStateOf<String?>(null) }
    var coverPath by remember(track.id) { mutableStateOf(track.artUrl) }
    var busy by remember { mutableStateOf(true) }
    var error by remember { mutableStateOf<String?>(null) }
    val coverPicker = rememberLauncherForActivityResult(ActivityResultContracts.GetContent()) { uri ->
        if (uri != null) cover = uri.toString()
    }
    LaunchedEffect(track.id) {
        try {
            val tags = vm.readLazyEditableTags(track)
            title = tags.title
            artist = tags.artist
            album = tags.album
            coverPath = tags.coverPath.takeIf { it.isNotEmpty() }?.let { "file://$it" } ?: track.artUrl
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            error = e.message ?: "Unable to read tags"
        } finally { busy = false }
    }
    val submit: (Boolean) -> Unit = { reset ->
        busy = true
        error = null
        scope.launch {
            try {
                if (reset) vm.clearLocalMetadata(track) else vm.saveLocalMetadata(track, title, artist, album, cover?.let(Uri::parse))
                onClose()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                error = e.message ?: "Unable to save tags"
            } finally { busy = false }
        }
    }
    GlassModal(onDismiss = { if (!busy) onClose() }, maxWidth = 420.dp) {
        ModalTitle("Edit Local Track")
        Column(Modifier.fillMaxWidth().heightIn(max = 380.dp).verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text("Title", color = theme.border.a(0.7f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
            GlassInput(title, { title = it }, Modifier.semantics { contentDescription = "Title" }, singleLine = true)
            Text("Artist", color = theme.border.a(0.7f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
            GlassInput(artist, { artist = it }, Modifier.semantics { contentDescription = "Artist" }, singleLine = true)
            Text("Album", color = theme.border.a(0.7f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
            GlassInput(album, { album = it }, Modifier.semantics { contentDescription = "Album" }, singleLine = true)
            if (cover == null) ArtBox(rememberArt(coverPath), 64.dp, 8.dp, 24.dp, 0.4f)
            GlassButton(onClick = { coverPicker.launch("image/*") }, enabled = !busy, modifier = Modifier.height(32.dp)) {
                GlassText(if (cover == null) "Pick Cover" else "Pick Cover · selected")
            }
            if (error != null) RtlLabel(error.orEmpty(), color = theme.danger)
        }
        GlassButton(onClick = { submit(true) }, enabled = !busy, modifier = Modifier.fillMaxWidth().height(30.dp)) {
            GlassText("Reset", color = theme.danger)
        }
        ModalButtons("Cancel", { if (!busy) onClose() }, "Save", { submit(false) }, confirmEnabled = !busy)
    }
}

@Composable
private fun PlaylistPickerModal(vm: PlayerViewModel, track: Track, onClearPlaylistFilter: () -> Unit, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    var newName by rememberSaveable { mutableStateOf("") }
    val createAndAdd = {
        val trimmed = newName.trim()
        if (trimmed.isNotEmpty()) {
            onClearPlaylistFilter()
            vm.createPlaylist(trimmed, track)
            onClose()
        }
    }
    GlassModal(onDismiss = onClose, maxWidth = 340.dp) {
        ModalTitle("Add to Playlist")
        RtlLabel(track.title, color = theme.border.a(0.72f))
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            GlassInput(
                value = newName,
                onValue = { newName = it },
                modifier = Modifier.weight(1f),
                singleLine = true,
                onDone = createAndAdd,
                placeholder = "New Playlist",
            )
            GlassButton(
                onClick = createAndAdd,
                enabled = newName.trim().isNotEmpty(),
                active = true,
                modifier = Modifier.height(34.dp),
            ) {
                GlassText("Create & Add", color = theme.accent, size = 11.sp)
            }
        }
        if (vm.playlists.isEmpty()) {
            Text("No playlists yet. Create one above.", color = theme.border.a(0.6f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
        }
        LazyColumn(Modifier.heightIn(max = 260.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            items(vm.playlists, key = { it.id }) { playlist ->
                val alreadyAdded = playlist.tracks.any { it.id == track.id }
                GlassButton(
                    onClick = {
                        vm.addToPlaylist(playlist.id, track)
                        onClose()
                    },
                    active = alreadyAdded,
                    modifier = Modifier.fillMaxWidth().height(38.dp),
                ) {
                    Row(
                        Modifier.fillMaxWidth().padding(horizontal = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            playlist.name,
                            color = Color.White,
                            fontFamily = theme.fontFamily,
                            fontSize = 12.5.sp.scaled(theme.fontScale),
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        Text(
                            if (alreadyAdded) "Added" else "${playlist.tracks.size}",
                            color = if (alreadyAdded) theme.accent else theme.border.a(0.62f),
                            fontFamily = theme.fontFamily,
                            fontSize = 11.sp.scaled(theme.fontScale),
                        )
                    }
                }
            }
        }
        GlassButton(onClick = onClose, modifier = Modifier.fillMaxWidth().height(30.dp)) {
            Text("Close", color = theme.border.a(0.8f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
        }
    }
}

@Composable
private fun NameModal(title: String, initial: String, onClose: () -> Unit, onSave: (String) -> Unit) {
    var name by rememberSaveable { mutableStateOf(initial) }
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) {
        focus.requestFocus()
    }
    val save = {
        onSave(name)
        onClose()
    }
    GlassModal(onDismiss = onClose) {
        ModalTitle(title)
        GlassInput(name, { name = it }, Modifier.focusRequester(focus), singleLine = true, onDone = save)
        ModalButtons("Cancel", onClose, "Save", save)
    }
}

@Composable
private fun GlassInput(
    value: String,
    onValue: (String) -> Unit,
    modifier: Modifier = Modifier,
    singleLine: Boolean,
    onDone: () -> Unit = {},
    minHeight: Int = 34,
    placeholder: String = "",
) {
    val theme = LocalFlyTheme.current
    val shape = RoundedCornerShape(9.dp)
    BasicTextField(
        value = value,
        onValueChange = onValue,
        singleLine = singleLine,
        textStyle = TextStyle(color = Color.White, fontFamily = theme.fontFamily, fontSize = 13.sp.scaled(theme.fontScale),
            textAlign = if (isRtlText(value)) TextAlign.Right else TextAlign.Left,
            textDirection = if (isRtlText(value)) TextDirection.Rtl else TextDirection.Ltr),
        cursorBrush = SolidColor(theme.accent),
        keyboardOptions = KeyboardOptions(imeAction = if (singleLine) ImeAction.Done else ImeAction.Default),
        keyboardActions = KeyboardActions(onDone = { onDone() }),
        decorationBox = { innerTextField ->
            Box {
                if (value.isEmpty() && placeholder.isNotEmpty()) {
                    Text(
                        placeholder,
                        color = theme.border.a(0.42f),
                        fontFamily = theme.fontFamily,
                        fontSize = 12.sp.scaled(theme.fontScale),
                        maxLines = if (singleLine) 1 else 3,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                innerTextField()
            }
        },
        modifier = modifier
            .fillMaxWidth()
            .heightIn(min = minHeight.dp)
            .clip(shape)
            .background(theme.border.a(0.08f))
            .border(1.dp, theme.accent.a(0.6f), shape)
            .padding(horizontal = 10.dp, vertical = 9.dp),
    )
}

/**
 * Desktop share/import modal. Share shows the GP1 code with Copy. Import takes a GP1 code,
 * a Spotify / YouTube / SoundCloud playlist link, or playlist JSON.
 */
@Composable
private fun ShareModal(vm: PlayerViewModel, playlistId: String?, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val isImport = playlistId == null
    val playlist = resolvePlaylist(vm.playlists, playlistId)
    if (!isImport && playlist == null) {
        LaunchedEffect(playlistId) { onClose() }
        return
    }
    var text by rememberSaveable { mutableStateOf("") }
    var status by rememberSaveable { mutableStateOf(if (isImport) "Paste a YouTube, SoundCloud or Spotify playlist, GP1: code, or links (one per line)" else "Creating share code...") }
    var busy by remember { mutableStateOf(!isImport) }
    val porting = vm.portProgress != null
    DisposableEffect(vm) { onDispose { if (isImport) vm.cancelPort() } }
    var scanQr by remember { mutableStateOf(false) }
    val cameraPermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        scanQr = granted
        if (!granted) status = "Camera access is needed to scan a QR code."
    }
    var qr by remember { mutableStateOf<ImageBitmap?>(null) }
    LaunchedEffect(text, isImport) {
        qr = if (!isImport && text.isNotEmpty() && text.length <= QrCodec.MAX_QR_CHARS) {
            withContext(Dispatchers.Default) { QrCodec.encodeQrBitmap(text)?.asImageBitmap() }
        } else null
    }

    if (playlist != null) {
        LaunchedEffect(playlist.id) {
            try {
                text = vm.shareCode(playlist)
                status = "Share this code with another FlyPlayer"
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                status = e.message ?: "Unable to create share code"
            } finally { busy = false }
        }
    }

    if (scanQr) {
        QrScannerModal(onScanned = {
            text = it
            status = "QR code scanned. Ready to import."
            scanQr = false
        }, onClose = { scanQr = false })
        return
    }

    // While a Spotify port runs, closing means cancelling it, like desktop Escape.
    val dismiss = {
        if (porting) {
            vm.cancelPort()
        }
        onClose()
    }
    GlassModal(onDismiss = dismiss, maxWidth = 420.dp) {
        ModalTitle(if (isImport) "Import Playlist" else "Share Playlist")
        val progress = vm.portProgress
        if (progress != null) {
            Box(
                Modifier.fillMaxWidth().height(48.dp).clip(RoundedCornerShape(9.dp)).background(theme.border.a(0.06f)).border(1.dp, theme.border.a(0.12f), RoundedCornerShape(9.dp)),
                contentAlignment = Alignment.CenterStart,
            ) {
                Text(progress, color = Color.White, fontFamily = theme.fontFamily, fontSize = 12.5.sp.scaled(theme.fontScale), maxLines = 2, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(horizontal = 12.dp))
            }
            GlassButton(onClick = dismiss, modifier = Modifier.fillMaxWidth().height(30.dp)) {
                Text("Cancel", color = theme.border.a(0.75f), fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale))
            }
            return@GlassModal
        }
        GlassInput(
            value = text,
            onValue = { text = it },
            modifier = Modifier.heightIn(max = 160.dp),
            singleLine = false,
            minHeight = 96,
            placeholder = if (isImport) "YouTube / SoundCloud / Spotify playlist, GP1: code, or links (one per line)" else "",
        )
        qr?.let { bitmap ->
            Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) {
                Image(bitmap, contentDescription = "Playlist QR code", modifier = Modifier.size(180.dp).background(Color.White))
            }
        }
        if (isImport) {
            GlassButton(onClick = {
                if (context.has(Manifest.permission.CAMERA)) scanQr = true else cameraPermission.launch(Manifest.permission.CAMERA)
            }, enabled = !busy, modifier = Modifier.fillMaxWidth().height(32.dp), contentDescription = "Scan QR") {
                GlassText("Scan QR", color = theme.accent)
            }
        } else if (playlist != null) {
            val plainLinks = remember(playlist.tracks) { ShareCode.exportPlainUrls(playlist) }
            val linkCount = remember(plainLinks) { if (plainLinks.isEmpty()) 0 else plainLinks.lineSequence().count() }
            GlassButton(
                onClick = {
                    val clipboard = context.getSystemService(ClipboardManager::class.java)
                    clipboard.setPrimaryClip(ClipData.newPlainText("FlyPlayer links", plainLinks))
                    status = "Copied $linkCount links to clipboard"
                },
                enabled = linkCount > 0,
                modifier = Modifier.fillMaxWidth().height(32.dp),
                contentDescription = "Copy Links",
            ) {
                GlassText(if (linkCount > 0) "Copy Links ($linkCount)" else "Copy Links (no online tracks)", color = theme.accent)
            }
        }
        if (status.isNotEmpty()) {
            Text(status, color = theme.border.a(0.62f), fontFamily = theme.fontFamily, fontSize = 11.5.sp.scaled(theme.fontScale), maxLines = 6, overflow = TextOverflow.Ellipsis)
        }
        ModalButtons(
            cancel = if (isImport) "Cancel" else "Close",
            onCancel = dismiss,
            confirm = if (isImport) "Extract & Import" else "Copy",
            confirmEnabled = !busy && text.isNotBlank(),
            onConfirm = {
                if (isImport) {
                    busy = true
                    scope.launch {
                        val message = vm.importText(text)
                        busy = false
                        if (message.isEmpty()) {
                            onClose()
                        } else {
                            status = message
                        }
                    }
                } else {
                    val clipboard = context.getSystemService(ClipboardManager::class.java)
                    clipboard.setPrimaryClip(ClipData.newPlainText("FlyPlayer playlist", text))
                    status = "Copied to clipboard"
                }
            },
        )
    }
}

/** Desktop "Spotify import done" summary with the songs that couldn't be matched. */
@Composable
private fun PortDoneModal(summary: PortSummary, onClose: () -> Unit) {
    val theme = LocalFlyTheme.current
    GlassModal(onDismiss = onClose, maxWidth = 420.dp) {
        ModalTitle("Spotify Import")
        Text(summary.summary, color = Color.White, fontFamily = theme.fontFamily, fontSize = 12.5.sp.scaled(theme.fontScale))
        if (summary.note.isNotEmpty()) {
            Text(summary.note, color = theme.border.a(0.6f), fontFamily = theme.fontFamily, fontSize = 11.5.sp.scaled(theme.fontScale))
        }
        if (summary.failed.isNotEmpty()) {
            Text("Not found:", color = theme.danger, fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale), fontWeight = FontWeight.SemiBold)
            LazyColumn(Modifier.heightIn(max = 220.dp)) {
                itemsIndexed(summary.failed, key = { index, line -> "$index-$line" }) { _, line ->
                    Text(line, color = theme.border.a(0.7f), fontFamily = theme.fontFamily, fontSize = 11.5.sp.scaled(theme.fontScale), maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.padding(vertical = 2.dp))
                }
            }
        }
        GlassButton(onClick = onClose, modifier = Modifier.fillMaxWidth().height(30.dp), active = true) {
            Text("Done", color = theme.accent, fontFamily = theme.fontFamily, fontSize = 12.sp.scaled(theme.fontScale), fontWeight = FontWeight.SemiBold)
        }
    }
}
