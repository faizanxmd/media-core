package app.mediacore.phone

import android.content.Context
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.dp
import app.mediacore.common.Api

fun Nav.selectProfile(ctx: Context, id: String) {
    if (id != Api.profileId) {
        Api.setProfile(id)
        java.io.File(ctx.cacheDir, "home.json").delete()
        home = null
        homeJson = null
        titles.clear()
        query = ""
        searching.value = false
        collection = HomeCollection.Home
        filter = 0
        refresh++
    }
    profilePicked = true
}

@Composable
fun ProfileLine(id: String, name: String, action: () -> Unit, trailing: @Composable () -> Unit) {
    val scenes = listOf(R.drawable.profile_coast, R.drawable.profile_summit, R.drawable.profile_valley)
    val scene = if (id == "default") 0 else 1 + (id.hashCode() and 1)
    Row(Modifier.fillMaxWidth().tap(onClick = action).padding(vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(16.dp)) {
        Image(painterResource(scenes[scene]), null, Modifier.size(88.dp, 55.dp).clip(CardShape))
        Text(name, style = Type.Heading, modifier = Modifier.weight(1f))
        trailing()
    }
}

@Composable
fun ProfilePickerScreen(nav: Nav) {
    val ctx = LocalContext.current
    LazyColumn(Modifier.fillMaxSize().background(Base).safeDrawingPadding(),
        contentPadding = PaddingValues(28.dp), verticalArrangement = Arrangement.Center,
        horizontalAlignment = Alignment.CenterHorizontally) {
        item {
            Wordmark()
            Text("Who’s watching?", style = Type.Heading, modifier = Modifier.padding(vertical = 28.dp))
        }
        items(nav.profiles, key = { it.first }) { (id, name) ->
            ProfileLine(id, name, { nav.selectProfile(ctx, id) }) {
                if (id == Api.profileId) Icon(AppIcons.CheckLine, "Current profile", tint = Ink)
            }
        }
    }
}
