package app.mediacore

import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextOverflow
import app.mediacore.common.Api

/** Shown on launch when the server has more than one profile. */
@Composable
fun ProfilePickerScreen(nav: Nav) {
    val ctx = LocalContext.current
    val profiles = nav.profiles
    val requesters = remember(profiles) { profiles.associate { it.first to FocusRequester() } }

    LaunchedEffect(profiles, nav.offline) {
        if (!nav.offline && profiles.isNotEmpty()) {
            withFrameNanos { }
            val initial = profiles.firstOrNull { it.first == Api.profileId }?.first ?: profiles.first().first
            runCatching { requesters[initial]?.requestFocus() }
        }
    }

    Box(Modifier.fillMaxSize().background(Pal.Base)) {
        GrainPlain()
        Column(
            Modifier.fillMaxSize(),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
        ) {
            Wordmark(height = 44.px)
            Spacer(Modifier.height(48.px))
            Text("Who's watching?", style = ts(60, 68, 700, track = -0.015f))
            Spacer(Modifier.height(64.px))
            Row(
                horizontalArrangement = Arrangement.spacedBy(56.px),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                profiles.forEach { (id, name) ->
                    ProfileTile(
                        name = name,
                        active = id == Api.profileId,
                        requester = requesters.getValue(id),
                        onPick = {
                            if (id != Api.profileId) {
                                Api.setProfile(id)
                                nav.home = null
                                nav.homeJson = null
                                nav.details.clear()
                                java.io.File(ctx.cacheDir, "home.json").delete()
                                nav.refresh++
                            }
                            nav.profilePicked = true
                        },
                    )
                }
            }
        }
    }
}

@Composable
private fun ProfileTile(
    name: String,
    active: Boolean,
    requester: FocusRequester,
    onPick: () -> Unit,
) {
    var focused by remember { mutableStateOf(false) }
    val scale by animateFloatAsState(if (focused) 1.08f else 1f, Move.fade(Move.Focus), label = "scale")
    val bg by animateColorAsState(if (focused) Pal.Ink else Pal.Raised, Move.fade(Move.Focus), label = "bg")
    val fg by animateColorAsState(if (focused) Pal.Base else Pal.Ink, Move.fade(Move.Focus), label = "fg")
    val ring by animateColorAsState(
        when {
            focused -> Pal.Ink
            active -> Pal.Ink.copy(alpha = 0.45f)
            else -> Color.White.copy(alpha = 0.10f)
        },
        Move.fade(Move.Focus),
        label = "ring",
    )

    val initials = remember(name) {
        name.trim().split(Regex("\\s+")).take(2).mapNotNull { it.firstOrNull()?.uppercaseChar() }.joinToString("").ifEmpty { "?" }
    }

    Column(
        Modifier
            .width(210.px)
            .focusRequester(requester)
            .onFocusChanged { focused = it.isFocused }
            .clickable(remember { MutableInteractionSource() }, null, onClick = onPick),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Box(
            Modifier
                .size(176.px)
                .graphicsLayer { scaleX = scale; scaleY = scale }
                .clip(CircleShape)
                .background(bg)
                .border(if (focused) 4.px else 2.px, ring, CircleShape),
            contentAlignment = Alignment.Center,
        ) {
            Text(initials, style = ts(60, 68, 700, fg))
        }
        Spacer(Modifier.height(22.px))
        Text(
            name,
            style = ts(30, 36, if (focused || active) 600 else 500, if (focused) Pal.Ink else Pal.Muted),
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.padding(horizontal = 8.px),
        )
    }
}
