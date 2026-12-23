pluginManagement {
    repositories { google(); mavenCentral(); gradlePluginPortal() }
}
dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories { google(); mavenCentral() }
}
rootProject.name = "media-core"
include(":tv") // the TV app
include(":phone") // the phone app
include(":common") // what both apps share: talking to the server, offline copies, watching a film
include(":player") // Core Player: our own (Rust, in /player) behind the Media3 Player API
