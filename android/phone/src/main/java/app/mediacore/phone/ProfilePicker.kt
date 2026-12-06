package app.mediacore.phone

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import app.mediacore.core.Api

/** Shown on launch when the server has more than one profile. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun ProfilePickerScreen(nav: Nav) {
    val ctx = LocalContext.current

    Column(
        Modifier
            .fillMaxSize()
            .background(Base)
            .safeDrawingPadding()
            .padding(horizontal = 28.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center,
    ) {
        Wordmark()
        Spacer(Modifier.height(24.dp))
        Text("Who's watching?", style = Type.Display, textAlign = TextAlign.Center)
        Spacer(Modifier.height(36.dp))
        FlowRow(
            horizontalArrangement = Arrangement.spacedBy(24.dp, Alignment.CenterHorizontally),
            verticalArrangement = Arrangement.spacedBy(24.dp),
            maxItemsInEachRow = 2,
        ) {
            nav.profiles.forEach { (id, name) ->
                val active = id == Api.profileId
                val initials = remember(name) {
                    name.trim().split(Regex("\\s+")).take(2)
                        .mapNotNull { it.firstOrNull()?.uppercaseChar() }
                        .joinToString("")
                        .ifEmpty { "?" }
                }
                Column(
                    Modifier
                        .width(120.dp)
                        .tap {
                            if (id != Api.profileId) {
                                Api.setProfile(id)
                                java.io.File(ctx.cacheDir, "home.json").delete()
                                nav.home = null
                                nav.homeJson = null
                                nav.titles.clear()
                                nav.refresh++
                            }
                            nav.profilePicked = true
                        },
                    horizontalAlignment = Alignment.CenterHorizontally,
                ) {
                    Box(
                        Modifier
                            .size(92.dp)
                            .clip(CircleShape)
                            .background(if (active) Overlay else Raised)
                            .border(
                                if (active) 1.5.dp else 1.dp,
                                if (active) Ink.copy(alpha = 0.55f) else Rim,
                                CircleShape,
                            ),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(initials, style = Type.Display)
                    }
                    Spacer(Modifier.height(10.dp))
                    Text(
                        name,
                        style = Type.Label.copy(color = if (active) Ink else Muted),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        textAlign = TextAlign.Center,
                    )
                }
            }
        }
    }
}
