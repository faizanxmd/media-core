package app.mediacore.phone

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleIn
import androidx.compose.animation.scaleOut
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Icon
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.lerp

private val PillFill = Color(0xF014161C) // dark matte, a touch see-through
private val PillOn = Color.White.copy(alpha = 0.11f) // the active slot, flush to the rim
private val Slot = 64.dp // one tab
private val PillHeight = 50.dp
private val PillWidth = Slot * 3 + 2.dp // three slots inside a 1 dp rim
private val Edge = 20.dp // from the screen's side when it sits left

private class TabLook(val tab: Tab, val name: String, val off: ImageVector, val on: ImageVector)

private val tabs = listOf(
    TabLook(Tab.Home, "Home", AppIcons.NavHome, AppIcons.NavHomeOn),
    TabLook(Tab.Downloads, "Downloads", AppIcons.NavDownloads, AppIcons.NavDownloadsOn),
    TabLook(Tab.Manage, "Manage", AppIcons.NavManage, AppIcons.NavManageOn),
)

/**
 * Home · Downloads · Manage, icons only, in a floating 50 dp capsule. Tap a tab or slide a thumb across it.
 * Scrolling down folds it into one circle at the bottom left showing the active tab; a tap or scrolling up opens
 * it. On Downloads (admin) it moves left to sit beside the white + button.
 */
@Composable
fun BoxScope.FloatingNav(nav: Nav) {
    val haptic = LocalHapticFeedback.current
    val active = nav.tab.ordinal
    val side = nav.tab == Tab.Downloads && nav.admin
    val spec = spring<Float>(Motion.Damping, Motion.Stiffness)
    val fold by animateFloatAsState(if (nav.collapsed) 1f else 0f, spec, label = "fold")
    val at by animateFloatAsState(active.toFloat(), spec, label = "at")
    val left by animateFloatAsState(if (side) 1f else 0f, spec, label = "side")

    BoxWithConstraints(Modifier.align(Alignment.BottomStart).fillMaxWidth().navigationBarsPadding().padding(bottom = 14.dp).height(PillHeight)) {
        val open = lerp((maxWidth - PillWidth) / 2, Edge, left)
        val x = lerp(open, Edge, fold)
        Box(
            Modifier.offset(x = x).width(lerp(PillWidth, PillHeight, fold)).height(PillHeight)
                .shadow(14.dp, CircleShape, ambientColor = Color.Black, spotColor = Color.Black)
                .clip(CircleShape).background(PillFill).border(1.dp, Rim, CircleShape).padding(1.dp)
                .pointerInput(Unit) {
                    awaitEachGesture {
                        val down = awaitFirstDown()
                        down.consume()
                        if (nav.collapsed) {
                            nav.collapsed = false
                            return@awaitEachGesture
                        }
                        var last = -1
                        fun pick(px: Float) {
                            val i = (px / size.width * tabs.size).toInt().coerceIn(0, tabs.lastIndex)
                            if (i == last) return
                            if (i != nav.tab.ordinal) haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            last = i
                            nav.go(tabs[i].tab)
                        }
                        pick(down.position.x)
                        while (true) {
                            val ev = awaitPointerEvent()
                            val ch = ev.changes.firstOrNull { it.id == down.id } ?: break
                            if (!ch.pressed) break
                            pick(ch.position.x)
                            ch.consume()
                        }
                    }
                },
        ) {
            // the active slot: fills it edge to edge, no gap and no second border
            Box(
                Modifier.graphicsLayer {
                    translationX = at * Slot.toPx() * (1f - fold)
                    alpha = 1f - fold
                }.width(Slot).fillMaxHeight().clip(CircleShape).background(PillOn),
            )
            Row(Modifier.fillMaxHeight()) {
                tabs.forEachIndexed { i, t ->
                    val on = i == active
                    val w = if (on) lerp(Slot, PillHeight - 2.dp, fold) else Slot * (1f - fold)
                    val dot = when (t.tab) {
                        Tab.Downloads -> nav.admin && nav.activeJobs > 0
                        Tab.Manage -> (nav.admin && nav.waitingPairs > 0) || nav.update
                        Tab.Home -> false
                    }
                    Box(
                        Modifier.width(w).fillMaxHeight().graphicsLayer { alpha = if (on) 1f else 1f - fold; clip = true }
                            .semantics {
                                contentDescription = t.name
                                role = Role.Tab
                                selected = on
                                onClick { nav.go(t.tab); true }
                            },
                        contentAlignment = Alignment.Center,
                    ) {
                        Box {
                            Icon(if (on) t.on else t.off, null, tint = if (on) Ink else Off, modifier = Modifier.size(22.dp))
                            if (dot && !on) Box(Modifier.align(Alignment.TopEnd).offset(x = 3.dp, y = (-1).dp).size(6.dp).clip(CircleShape).background(Ink))
                        }
                    }
                }
            }
        }
    }

    // Downloads' white +: paste or type a link for the server
    AnimatedVisibility(
        side,
        modifier = Modifier.align(Alignment.BottomEnd).navigationBarsPadding().padding(end = Edge, bottom = 14.dp),
        enter = scaleIn(spring(Motion.Damping, Motion.Stiffness)) + fadeIn(),
        exit = scaleOut() + fadeOut(),
    ) {
        Box(
            Modifier.size(PillHeight).shadow(14.dp, CircleShape, ambientColor = Color.Black, spotColor = Color.Black)
                .clip(CircleShape).background(Ink).tap { nav.downloadsTab = 0; nav.adding = "" }
                .semantics { contentDescription = "Add a download" },
            contentAlignment = Alignment.Center,
        ) { Icon(AppIcons.Plus, null, tint = Base, modifier = Modifier.size(22.dp)) }
    }
}
