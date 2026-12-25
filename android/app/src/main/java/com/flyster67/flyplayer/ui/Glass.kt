package com.flyster67.flyplayer.ui

import android.content.ComponentCallbacks2
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.util.LruCache
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Text
import androidx.compose.material3.minimumInteractiveComponentSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.asAndroidBitmap
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.PathParser
import androidx.compose.foundation.layout.offset
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.semantics.ProgressBarRangeInfo
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.progressBarRangeInfo
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.setProgress
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.isSpecified
import androidx.compose.ui.unit.sp
import com.flyster67.flyplayer.data.FontChoice
import com.flyster67.flyplayer.data.Track
import com.flyster67.flyplayer.data.UiDensity
import com.flyster67.flyplayer.data.UiSettings
import com.flyster67.flyplayer.data.isRtlTrack
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import java.io.ByteArrayOutputStream
import java.io.File
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.ConcurrentHashMap

/** Desktop `Theme` global defaults (app.slint / config.rs). */
object Fly {
    const val OPACITY = 0.72f
    val Bg = Color(0xFF0E111A)
    val Card = Color(0xFF161B28)
    val Border = Color.White
    val Accent = Color(0xFF38BDF8)
    val Heart = Color(0xFFFB3768)
    val Danger = Color(0xFFFB7185)
    val PlayIcon = Color(0xFF0B0E17)
}

data class FlyThemeData(
    val bg: Color = Fly.Bg,
    val card: Color = Fly.Card,
    val border: Color = Fly.Border,
    val accent: Color = Fly.Accent,
    val heart: Color = Fly.Heart,
    val danger: Color = Fly.Danger,
    val playIcon: Color = Fly.PlayIcon,
    val opacity: Float = Fly.OPACITY,
    val fontFamily: FontFamily = FontFamily.Default,
    val fontScale: Float = 1.0f,
    val uiDensity: UiDensity = UiDensity.Normal,
)

fun UiSettings.toFlyThemeData(): FlyThemeData = FlyThemeData(
    bg = Color(android.graphics.Color.parseColor(themePreset.bgHex)),
    card = Color(android.graphics.Color.parseColor(themePreset.cardHex)),
    border = Color(android.graphics.Color.parseColor(themePreset.borderHex)),
    accent = Color(android.graphics.Color.parseColor(effectiveAccentHex())),
    fontFamily = when (fontChoice) {
        FontChoice.System -> FontFamily.Default
        FontChoice.Sans -> FontFamily.SansSerif
        FontChoice.Serif -> FontFamily.Serif
        FontChoice.Mono -> FontFamily.Monospace
    },
    fontScale = fontScale.multiplier,
    uiDensity = uiDensity,
)

val LocalFlyTheme = staticCompositionLocalOf { FlyThemeData() }

fun TextUnit.scaled(scale: Float): TextUnit = (this.value * scale).sp
fun Color.a(alpha: Float) = copy(alpha = alpha)

/** 135deg specular rim used on every desktop glass card. */
fun rimBrush(start: Float, middle: Float, end: Float, border: Color = Fly.Border) = Brush.linearGradient(
    0f to border.a(start),
    0.6f to border.a(middle),
    1f to border.a(end),
    start = Offset.Zero,
    end = Offset.Infinite,
)

@Composable
fun Modifier.glassCard(
    radius: Dp = 16.dp,
    fillAlpha: Float = maxOf(LocalFlyTheme.current.opacity * 0.58f, 0.14f),
): Modifier {
    val theme = LocalFlyTheme.current
    val shape = RoundedCornerShape(radius)
    return clip(shape)
        .background(theme.card.a(fillAlpha))
        .border(1.dp, rimBrush(0.20f, 0.05f, 0.12f, theme.border), shape)
}

@Composable
fun GlassButton(
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    active: Boolean = false,
    enabled: Boolean = true,
    shape: Shape = RoundedCornerShape(10.dp),
    contentDescription: String? = null,
    content: @Composable BoxScope.() -> Unit,
) {
    val theme = LocalFlyTheme.current
    val interaction = remember { MutableInteractionSource() }
    val pressed by interaction.collectIsPressedAsState()
    val fillAlpha = when {
        !enabled -> 0.03f
        pressed -> 0.20f
        active -> 0.11f
        else -> 0.06f
    }
    Box(
        modifier
            // Desktop buttons are 22-38px; keep the look but give fingers a 48dp target.
            .minimumInteractiveComponentSize()
            .clip(shape)
            .background(theme.border.a(fillAlpha))
            .border(1.dp, if (active) theme.accent.a(0.55f) else theme.border.a(0.11f), shape)
            .clickable(interaction, indication = null, enabled = enabled, role = Role.Button, onClick = onClick)
            .semantics {
                if (contentDescription != null) {
                    this.contentDescription = contentDescription
                }
            },
        contentAlignment = Alignment.Center,
        content = content,
    )
}

@Composable
fun GlassText(text: String, color: Color = Color.White, size: TextUnit = 11.5.sp, weight: FontWeight = FontWeight.Medium) {
    val theme = LocalFlyTheme.current
    Text(
        text, color = color, fontSize = size.scaled(theme.fontScale), fontFamily = theme.fontFamily,
        fontWeight = weight, maxLines = 1, overflow = TextOverflow.Ellipsis,
        modifier = Modifier.padding(horizontal = if (theme.uiDensity == UiDensity.Compact) 8.dp else 10.dp),
    )
}

/** Pure 1:1 horizontal slider ratio mapping: left edge (0px) -> 0f, right edge (widthPx) -> 1f. */
internal fun computeSliderFraction(x: Float, widthPx: Int): Float =
    (x / widthPx.coerceAtLeast(1)).coerceIn(0f, 1f)

/** Desktop HairlineSlider: 4dp groove, accent fill, small white thumb; always LTR so RTL locales never invert drag. */
@Composable
fun HairlineSlider(
    value: Float,
    onMove: (Float) -> Unit,
    onRelease: (Float) -> Unit,
    modifier: Modifier = Modifier,
    label: String,
) {
    val theme = LocalFlyTheme.current
    val currentOnMove by rememberUpdatedState(onMove)
    val currentOnRelease by rememberUpdatedState(onRelease)
    var pressed by remember { mutableStateOf(false) }
    CompositionLocalProvider(LocalLayoutDirection provides LayoutDirection.Ltr) {
        Box(
            modifier
                .height(32.dp)
                .semantics {
                    contentDescription = label
                    progressBarRangeInfo = ProgressBarRangeInfo(value.coerceIn(0f, 1f), 0f..1f)
                    setProgress { target ->
                        currentOnRelease(target.coerceIn(0f, 1f))
                        true
                    }
                }
                .pointerInput(Unit) {
                    awaitEachGesture {
                        val down = awaitFirstDown()
                        pressed = true
                        var last = computeSliderFraction(down.position.x, size.width)
                        currentOnMove(last)
                        down.consume()
                        try {
                            while (true) {
                                val event = awaitPointerEvent()
                                val change = event.changes.firstOrNull { it.id == down.id } ?: break
                                if (!change.pressed) {
                                    last = computeSliderFraction(change.position.x, size.width)
                                    currentOnMove(last)
                                    change.consume()
                                    break
                                }
                                last = computeSliderFraction(change.position.x, size.width)
                                currentOnMove(last)
                                change.consume()
                            }
                        } finally {
                            pressed = false
                            currentOnRelease(last)
                        }
                    }
                },
            contentAlignment = Alignment.CenterStart,
        ) {
            val fraction = value.coerceIn(0f, 1f)
            Box(Modifier.fillMaxWidth().height(4.dp).clip(RoundedCornerShape(2.dp)).background(theme.border.a(0.14f))) {
                Box(Modifier.fillMaxWidth(fraction).fillMaxHeight().clip(RoundedCornerShape(2.dp)).background(theme.accent))
            }
            val thumb = if (pressed) 13.dp else 9.dp
            BoxWithConstraints(Modifier.fillMaxWidth()) {
                Box(
                    Modifier
                        .offset(x = (maxWidth - thumb) * fraction)
                        .size(thumb)
                        .clip(CircleShape)
                        .background(Color.White)
                        .border(1.dp, theme.accent, CircleShape)
                )
            }
        }
    }
}

@Composable
fun ArtBox(art: ImageBitmap?, size: Dp, radius: Dp, iconSize: Dp, iconAlpha: Float) {
    val theme = LocalFlyTheme.current
    val shape = RoundedCornerShape(radius)
    Box(
        Modifier.size(size).clip(shape).background(theme.border.a(0.08f)).border(1.dp, theme.border.a(0.12f), shape),
        contentAlignment = Alignment.Center,
    ) {
        if (art != null) {
            Image(art, contentDescription = null, contentScale = ContentScale.Crop, modifier = Modifier.fillMaxSize())
        } else {
            Icon(NoteIcon, contentDescription = null, tint = theme.border.a(iconAlpha), modifier = Modifier.size(iconSize))
        }
    }
}

@Composable
fun HeartIcon(favorite: Boolean, size: Dp, idleAlpha: Float) {
    val theme = LocalFlyTheme.current
    Icon(
        if (favorite) HeartFilledIcon else HeartOutlineIcon,
        contentDescription = if (favorite) "Remove from favorites" else "Add to favorites",
        tint = if (favorite) theme.heart else theme.border.a(idleAlpha),
        modifier = Modifier.size(size),
    )
}

/** Desktop TrackRow: tap plays (desktop double-click), long-press opens the playlist picker (desktop right-click). */
@OptIn(ExperimentalFoundationApi::class)
@Composable
fun TrackRow(
    track: Track,
    isPlaying: Boolean,
    isFavorite: Boolean,
    onPlay: () -> Unit,
    onLongPress: () -> Unit,
    onFavorite: () -> Unit,
    onRemove: (() -> Unit)? = null,
    height: Dp = Dp.Unspecified,
    onAddToPlaylist: (() -> Unit)? = null,
    onQueue: (() -> Unit)? = null,
    onEdit: (() -> Unit)? = null,
    onArtistClick: (() -> Unit)? = null,
) {
    val theme = LocalFlyTheme.current
    val compact = theme.uiDensity == UiDensity.Compact
    val rowHeight = when {
        height.isSpecified -> height
        compact -> 50.dp
        else -> 58.dp
    }
    val inset = if (compact) 8.dp else 10.dp
    val shape = RoundedCornerShape(11.dp)
    val rtl = isRtlTrack(track.title, track.artist)
    val textAlign = if (rtl) TextAlign.End else TextAlign.Start
    val textStyle = LocalTextStyle.current.copy(
        fontFamily = theme.fontFamily,
        textDirection = if (rtl) TextDirection.Rtl else TextDirection.Ltr,
    )
    Box(
        Modifier
            .fillMaxWidth()
            .height(rowHeight)
            .padding(2.dp)
            .clip(shape)
            .background(if (isPlaying) theme.accent.a(0.18f) else Color.Transparent)
            .border(1.dp, if (isPlaying) theme.accent.a(0.50f) else Color.Transparent, shape)
            .combinedClickable(onClick = onPlay, onLongClick = onLongPress, onLongClickLabel = "Add to playlist"),
    ) {
        if (isPlaying) {
            Box(Modifier.padding(start = 3.dp, top = 11.dp, bottom = 11.dp).width(3.dp).fillMaxHeight().clip(RoundedCornerShape(1.5.dp)).background(theme.accent))
        }
        Row(Modifier.fillMaxSize().padding(start = inset, end = 2.dp), verticalAlignment = Alignment.CenterVertically) {
            ArtBox(rememberArt(track.artUrl), if (compact) 36.dp else 42.dp, 8.dp, 16.dp, 0.38f)
            Column(Modifier.weight(1f).padding(horizontal = inset), verticalArrangement = Arrangement.spacedBy(if (compact) 0.dp else 2.dp)) {
                Text(
                    track.title, color = if (isPlaying) theme.accent else Color.White, fontSize = 13.sp.scaled(theme.fontScale),
                    fontWeight = FontWeight.SemiBold, maxLines = 1, overflow = TextOverflow.Ellipsis,
                    textAlign = textAlign, style = textStyle, modifier = Modifier.fillMaxWidth(),
                )
                if (onArtistClick != null && track.artist.isNotBlank()) {
                    Box(Modifier.fillMaxWidth(), contentAlignment = if (rtl) Alignment.CenterEnd else Alignment.CenterStart) {
                        Text(
                            track.artist, color = theme.border.a(0.76f), fontSize = 11.5.sp.scaled(theme.fontScale),
                            maxLines = 1, overflow = TextOverflow.Ellipsis,
                            textAlign = textAlign,
                            style = textStyle.copy(textDecoration = TextDecoration.Underline),
                            modifier = Modifier.clickable(role = Role.Button, onClickLabel = "Open artist", onClick = onArtistClick),
                        )
                    }
                } else {
                    Text(
                        track.artist, color = theme.border.a(0.66f), fontSize = 11.5.sp.scaled(theme.fontScale),
                        maxLines = 1, overflow = TextOverflow.Ellipsis,
                        textAlign = textAlign, style = textStyle, modifier = Modifier.fillMaxWidth(),
                    )
                }
            }
            Box(Modifier.width(44.dp).height(20.dp).clip(RoundedCornerShape(6.dp)).background(theme.border.a(0.06f)), contentAlignment = Alignment.Center) {
                Text(
                    formatDuration(track.durationSec * 1000L), color = theme.border.a(0.75f),
                    fontSize = 11.sp.scaled(theme.fontScale), fontFamily = theme.fontFamily,
                )
            }
            if (onEdit != null) {
                Box(Modifier.size(30.dp).clickable(role = Role.Button, onClickLabel = "Edit track", onClick = onEdit), contentAlignment = Alignment.Center) {
                    Icon(EditIcon, contentDescription = "Edit track", tint = theme.border.a(0.45f), modifier = Modifier.size(14.dp))
                }
            }
            if (onAddToPlaylist != null) {
                Box(Modifier.size(32.dp).clickable(role = Role.Button, onClickLabel = "Add to playlist", onClick = onAddToPlaylist), contentAlignment = Alignment.Center) {
                    Icon(PlaylistAddIcon, contentDescription = "Add to playlist", tint = theme.accent.a(0.85f), modifier = Modifier.size(16.dp))
                }
            }
            if (onQueue != null) {
                Box(Modifier.size(30.dp).clickable(role = Role.Button, onClickLabel = "Add to queue", onClick = onQueue), contentAlignment = Alignment.Center) {
                    Icon(QueueIcon, contentDescription = "Add to queue", tint = theme.border.a(0.45f), modifier = Modifier.size(14.dp))
                }
            }
            if (onRemove != null) {
                Box(Modifier.minimumInteractiveComponentSize().clickable(role = Role.Button, onClickLabel = "Remove from playlist", onClick = onRemove), contentAlignment = Alignment.Center) {
                    Icon(TrashIcon, contentDescription = "Remove from playlist", tint = theme.border.a(0.45f), modifier = Modifier.size(13.dp))
                }
            }
            Box(Modifier.minimumInteractiveComponentSize().clickable(role = Role.Button, onClick = onFavorite), contentAlignment = Alignment.Center) {
                HeartIcon(isFavorite, 17.dp, 0.42f)
            }
        }
    }
}

/** Desktop modal: 35% black scrim, glass panel; tap outside or Back closes it. */
@Composable
fun GlassModal(onDismiss: () -> Unit, maxWidth: Dp = 320.dp, content: @Composable ColumnScope.() -> Unit) {
    val theme = LocalFlyTheme.current
    val compact = theme.uiDensity == UiDensity.Compact
    BackHandler(onBack = onDismiss)
    Box(
        Modifier
            .fillMaxSize()
            .background(Color.Black.a(0.35f))
            .clickable(remember { MutableInteractionSource() }, indication = null, onClick = onDismiss)
            .windowInsetsPadding(WindowInsets.safeDrawing)
            .imePadding(),
        contentAlignment = Alignment.Center,
    ) {
        val shape = RoundedCornerShape(16.dp)
        Column(
            Modifier
                .padding(20.dp)
                .widthIn(max = maxWidth)
                .fillMaxWidth()
                .clip(shape)
                .background(theme.bg.a(maxOf(theme.opacity, 0.85f)))
                .border(1.dp, theme.border.a(0.22f), shape)
                // Swallow taps inside the panel so they don't dismiss it.
                .clickable(remember { MutableInteractionSource() }, indication = null) { }
                .padding(if (compact) 12.dp else 16.dp),
            verticalArrangement = Arrangement.spacedBy(if (compact) 8.dp else 12.dp),
            content = content,
        )
    }
}

@Composable
fun ModalTitle(text: String) {
    val theme = LocalFlyTheme.current
    Text(text, color = Color.White, fontSize = 14.sp.scaled(theme.fontScale), fontFamily = theme.fontFamily, fontWeight = FontWeight.SemiBold)
}

@Composable
fun ModalButtons(
    cancel: String,
    onCancel: () -> Unit,
    confirm: String,
    onConfirm: () -> Unit,
    confirmColor: Color = LocalFlyTheme.current.accent,
    confirmEnabled: Boolean = true,
) {
    val theme = LocalFlyTheme.current
    val height = if (theme.uiDensity == UiDensity.Compact) 28.dp else 30.dp
    val fontSize = 12.sp.scaled(theme.fontScale)
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        GlassButton(onClick = onCancel, modifier = Modifier.weight(1f).height(height)) {
            Text(cancel, color = theme.border.a(0.75f), fontSize = fontSize, fontFamily = theme.fontFamily)
        }
        GlassButton(onClick = onConfirm, modifier = Modifier.weight(1f).height(height), active = true, enabled = confirmEnabled) {
            Text(confirm, color = confirmColor, fontSize = fontSize, fontFamily = theme.fontFamily, fontWeight = FontWeight.SemiBold)
        }
    }
}

@Composable
fun IconLabel(
    icon: ImageVector,
    tint: Color = if (icon == PlayIcon || icon == PauseIcon) LocalFlyTheme.current.playIcon else LocalFlyTheme.current.border,
    size: Dp,
    description: String? = null,
) {
    Icon(icon, contentDescription = description, tint = tint, modifier = Modifier.size(size))
}

@Composable
fun VSpace(height: Dp) {
    Spacer(Modifier.height(height))
}

fun formatDuration(ms: Long): String {
    val totalSec = (ms / 1000).coerceAtLeast(0)
    return "%d:%02d".format(totalSec / 60, totalSec % 60)
}

// ---- Album art -------------------------------------------------------------------------

private const val MAX_ART_PX = 512
private const val MAX_ART_DOWNLOAD = 15 * 1024 * 1024

private val artCacheMaxBytes = (Runtime.getRuntime().maxMemory() / 16L)
    .coerceIn(4L * 1024 * 1024, 16L * 1024 * 1024)
    .toInt()

private val artCache = object : LruCache<String, Bitmap>(artCacheMaxBytes) {
    override fun sizeOf(key: String, value: Bitmap) = value.byteCount
}

private val artScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
private val artInFlight = ConcurrentHashMap<String, Deferred<Bitmap?>>()

fun trimArtCache(level: Int) {
    when {
        level >= ComponentCallbacks2.TRIM_MEMORY_BACKGROUND ||
            level == ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL -> artCache.evictAll()
        level == ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN ||
            level == ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW -> artCache.trimToSize(artCacheMaxBytes / 2)
    }
}

private suspend fun loadArt(url: String): Bitmap? {
    artCache.get(url)?.let { return it }
    val created = artScope.async(start = CoroutineStart.LAZY) {
        artCache.get(url)?.let { return@async it }
        val result = runCatching {
            val bytes = if (url.startsWith("file://")) {
                File(Uri.parse(url).path ?: url.removePrefix("file://"))
                    .takeIf { it.exists() && it.length() <= MAX_ART_DOWNLOAD }?.readBytes()
            } else {
                download(url)
            }
            bytes?.let { decodeArt(it) }
        }.getOrNull()
        if (result != null) {
            artCache.put(url, result)
        }
        result
    }
    val active = artInFlight.putIfAbsent(url, created) ?: created
    if (active === created) {
        created.invokeOnCompletion { artInFlight.remove(url, created) }
        created.start()
    } else {
        created.cancel()
    }
    return active.await()
}

/** Artwork by URL, memory-cached like desktop art.rs; null means show the music-note placeholder. */
@Composable
fun rememberArt(url: String?): ImageBitmap? {
    var bitmap by remember(url) { mutableStateOf(url?.takeIf { it.isNotEmpty() }?.let { artCache.get(it) }) }
    LaunchedEffect(url) {
        if (url.isNullOrEmpty() || bitmap != null) {
            return@LaunchedEffect
        }
        bitmap = loadArt(url)
    }
    return remember(bitmap) { bitmap?.asImageBitmap() }
}

private fun download(url: String): ByteArray? {
    val connection = URL(url).openConnection() as HttpURLConnection
    return try {
        connection.connectTimeout = 5_000
        connection.readTimeout = 5_000
        if (connection.responseCode != 200 || connection.contentLengthLong > MAX_ART_DOWNLOAD) {
            null
        } else {
            connection.inputStream.use { input ->
                val out = ByteArrayOutputStream()
                val buffer = ByteArray(8192)
                var total = 0
                while (true) {
                    val read = input.read(buffer)
                    if (read <= 0) break
                    total += read
                    if (total > MAX_ART_DOWNLOAD) return null
                    out.write(buffer, 0, read)
                }
                out.toByteArray()
            }
        }
    } finally {
        connection.disconnect()
    }
}

/** Downsampled decode: embedded or remote art can be several thousand pixels wide. */
fun decodeArt(bytes: ByteArray): Bitmap? {
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
    var sample = 1
    while (maxOf(bounds.outWidth, bounds.outHeight) / sample > MAX_ART_PX) {
        sample *= 2
    }
    return BitmapFactory.decodeByteArray(bytes, 0, bytes.size, BitmapFactory.Options().apply { inSampleSize = sample })
}

/** Desktop ambient tint: art's dominant colour pushed to a visible saturation/brightness. */
fun ambientColor(art: ImageBitmap?): Color {
    if (art == null) {
        return Fly.Accent
    }
    val source = art.asAndroidBitmap()
    val scaled = Bitmap.createScaledBitmap(source, 1, 1, true)
    val average = try {
        scaled.getPixel(0, 0)
    } finally {
        if (scaled !== source) {
            scaled.recycle()
        }
    }
    val hsv = FloatArray(3)
    android.graphics.Color.colorToHSV(average, hsv)
    hsv[1] = hsv[1].coerceIn(0.45f, 0.85f)
    hsv[2] = hsv[2].coerceIn(0.65f, 0.95f)
    return Color(android.graphics.Color.HSVToColor(hsv))
}

// ---- Desktop icons (exact SVG paths from app.slint) ----------------------------------

/** Builds a 24x24 filled icon from an SVG path string, so icons match the desktop exactly. */
fun svgIcon(pathData: String): ImageVector = ImageVector.Builder(
    defaultWidth = 24.dp,
    defaultHeight = 24.dp,
    viewportWidth = 24f,
    viewportHeight = 24f,
).addPath(PathParser().parsePathString(pathData).toNodes(), fill = SolidColor(Color.White)).build()

val SearchIcon = svgIcon("M15.5 14h-.79l-.28-.27A6.471 6.471 0 0 0 16 9.5 6.5 6.5 0 1 0 9.5 16c1.61 0 3.09-.59 4.23-1.57l.27.28v.79l5 4.99L20.49 19l-4.99-5zm-6 0C7.01 14 5 11.99 5 9.5S7.01 5 9.5 5 14 7.01 14 9.5 11.99 14 9.5 14z")
val CloseIcon = svgIcon("M19 6.41L17.59 5 12 10.59 6.41 5 5 6.41 10.59 12 5 17.59 6.41 19 12 13.41 17.59 19 19 17.59 13.41 12z")
val PlayIcon = svgIcon("M8 5v14l11-7z")
val PauseIcon = svgIcon("M6 19h4V5H6v14zm8-14v14h4V5h-4z")
// Absolute M after z: Android PathParser restarts a relative "m" from the wrong point here.
val PrevIcon = svgIcon("M6 6h2v12H6zM9.5 12l8.5 6V6z")
val NextIcon = svgIcon("M6 18l8.5-6L6 6v12zM16 6v12h2V6h-2z")
val RepeatIcon = svgIcon("M7 7h10v3l4-4-4-4v3H5v6h2V7zm10 10H7v-3l-4 4 4 4v-3h12v-6h-2v4z")
val VolumeIcon = svgIcon("M3 9v6h4l5 5V4L7 9H3zm13.5 3c0-1.77-1.02-3.29-2.5-4.03v8.05c1.48-.73 2.5-2.25 2.5-4.02z")
val NoteIcon = svgIcon("M12 3v10.55c-.59-.34-1.27-.55-2-.55-2.21 0-4 1.79-4 4s1.79 4 4 4 4-1.79 4-4V7h4V3h-6z")
val HeartFilledIcon = svgIcon("M12 21.35l-1.45-1.32C5.4 15.36 2 12.28 2 8.5 2 5.42 4.42 3 7.5 3c1.74 0 3.41.81 4.5 2.09C13.09 3.81 14.76 3 16.5 3 19.58 3 22 5.42 22 8.5c0 3.78-3.4 6.86-8.55 11.54L12 21.35z")
val HeartOutlineIcon = svgIcon("M16.5 3c-1.74 0-3.41.81-4.5 2.09C10.91 3.81 9.24 3 7.5 3 4.42 3 2 5.42 2 8.5c0 3.78 3.4 6.86 8.55 11.54L12 21.35l1.45-1.32C18.6 15.36 22 12.28 22 8.5 22 5.42 19.58 3 16.5 3zm-4.4 15.55l-.1.1-.1-.1C7.14 14.24 4 11.39 4 8.5 4 6.5 5.5 5 7.5 5c1.54 0 3.04.99 3.57 2.36h1.87C13.46 5.99 14.96 5 16.5 5c2 0 3.5 1.5 3.5 3.5 0 2.89-3.14 5.74-7.9 10.05z")
val TrashIcon = svgIcon("M6 19c0 1.1.9 2 2 2h8c1.1 0 2-.9 2-2V7H6v12zM19 4h-3.5l-1-1h-5l-1 1H5v2h14V4z")
// Not in the desktop app (it has no collapse button); standard chevron for the phone's full player.
val CollapseIcon = svgIcon("M7.41 8.59L12 13.17l4.59-4.58L18 10l-6 6-6-6 1.41-1.41z")
val ShuffleIcon = svgIcon("M10.59 9.17L5.41 4 4 5.41l5.17 5.17 1.42-1.41zM14.5 4l2.04 2.04L4 18.59 5.41 20 17.96 7.46 20 9.5V4h-5.5zM14.83 13.41l-1.41 1.41 3.13 3.13L14.5 20H20v-5.5l-2.04 2.04-3.13-3.13z")
val QueueIcon = svgIcon("M3 6h12v2H3zM3 10h12v2H3zM3 14h8v2H3zM17 11v4h-4v2h4v4h2v-4h4v-2h-4v-4z")
val PlaylistAddIcon = svgIcon("M14 10H3v2h11v-2zm0-4H3v2h11V6zm4 8v-4h-2v4h-4v2h4v4h2v-4h4v-2h-4zM3 16h7v-2H3v2z")
val LyricsIcon = svgIcon("M20 2H4c-1.1 0-2 .9-2 2v18l4-4h14c1.1 0 2-.9 2-2V4c0-1.1-.9-2-2-2zM18 14H6v-2h12v2zM18 11H6V9h12v2zM18 8H6V6h12v2z")
val StatsIcon = svgIcon("M4 18h4V10H4v8zM10 18h4V4h-4v14zM16 18h4v-6h-4v6z")
val EditIcon = svgIcon("M3 17.25V21h3.75L17.81 9.94l-3.75-3.75L3 17.25zM20.71 7.04c.39-.39.39-1.02 0-1.41l-2.34-2.34a.996.996 0 0 0-1.41 0l-1.83 1.83 3.75 3.75 1.83-1.83z")
val ArrowUpIcon = svgIcon("M4 12l1.41 1.41L11 7.83V20h2V7.83l5.59 5.58L20 12l-8-8-8 8z")
val ArrowDownIcon = svgIcon("M20 12l-1.41-1.41L13 16.17V4h-2v12.17l-5.59-5.58L4 12l8 8 8-8z")
val QrIcon = svgIcon("M3 3h8v8H3zM5 5v4h4V5zM13 3h8v8h-8zM15 5v4h4V5zM3 13h8v8H3zM5 15v4h4v-4zM13 13h3v3h-3zM18 13h3v3h-3zM13 18h3v3h-3zM18 18h3v3h-3z")
val HomeIcon = svgIcon("M10 20v-6h4v6h5v-8h3L12 3 2 12h3v8z")
val SettingsIcon = svgIcon("M19.14 12.94c.04-.3.06-.61.06-.94 0-.32-.02-.64-.07-.94l2.03-1.58a.49.49 0 0 0 .12-.61l-1.92-3.32a.488.488 0 0 0-.59-.22l-2.39.96c-.5-.38-1.03-.7-1.62-.94l-.36-2.54a.484.484 0 0 0-.48-.41h-3.84c-.24 0-.43.17-.47.41l-.36 2.54c-.59.24-1.13.57-1.62.94l-2.39-.96c-.22-.08-.47 0-.59.22L2.74 8.87c-.12.21-.08.47.12.61l2.03 1.58c-.05.3-.09.63-.09.94s.02.64.07.94l-2.03 1.58a.49.49 0 0 0-.12.61l1.92 3.32c.12.22.37.29.59.22l2.39-.96c.5.38 1.03.7 1.62.94l.36 2.54c.05.24.24.41.48.41h3.84c.24 0 .44-.17.47-.41l.36-2.54c.59-.24 1.13-.56 1.62-.94l2.39.96c.22.08.47 0 .59-.22l1.92-3.32c.12-.22.07-.47-.12-.61l-2.01-1.58zM12 15.6c-1.98 0-3.6-1.62-3.6-3.6s1.62-3.6 3.6-3.6 3.6 1.62 3.6 3.6-1.62 3.6-3.6 3.6z")
