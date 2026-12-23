package app.mediacore.phone

import app.mediacore.common.Brand
import android.app.Application
import app.mediacore.common.Api
import app.mediacore.common.Offline
import coil3.ImageLoader
import coil3.PlatformContext
import coil3.SingletonImageLoader
import coil3.network.okhttp.OkHttpNetworkFetcherFactory
import coil3.request.crossfade

/** Images share the API's connection to the server; full colour so dark backdrops don't band. */
class App : Application(), SingletonImageLoader.Factory {
    override fun onCreate() {
        super.onCreate()
        Brand.load(this)
        Offline.init(this, overMetered = !phoneSettings(this).getBoolean("wifi", true))
    }

    override fun newImageLoader(context: PlatformContext): ImageLoader =
        ImageLoader.Builder(context)
            .components { add(OkHttpNetworkFetcherFactory(callFactory = { Api.http })) }
            .crossfade(150)
            .build()
}
