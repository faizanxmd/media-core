package app.mediacore.common

import android.app.Application
import coil3.ImageLoader
import coil3.PlatformContext
import coil3.SingletonImageLoader
import coil3.network.okhttp.OkHttpNetworkFetcherFactory
import coil3.request.crossfade

/** The app before any screen: its accent colour, and pictures fetched over the API's own connection to the server. */
abstract class MediaCoreApp : Application(), SingletonImageLoader.Factory {
    /** What the server calls this app: "tv" or "phone". */
    protected abstract val platform: String
    /** May a download use mobile data? */
    protected abstract val downloadsOverMetered: Boolean

    override fun onCreate() {
        super.onCreate()
        CrashReports.install(this, platform)
        Brand.load(this)
        Offline.init(this, overMetered = downloadsOverMetered)
    }

    override fun newImageLoader(context: PlatformContext): ImageLoader =
        ImageLoader.Builder(context)
            .components { add(OkHttpNetworkFetcherFactory(callFactory = { Api.http })) }
            .crossfade(150)
            .build()
}
