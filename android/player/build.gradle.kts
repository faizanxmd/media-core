import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.android")
}

// Core Player: Media Core's own playback engine. The engine is Rust (../player); this module is
// its Android face: the JNI binding, the AudioTrack output, the device scan, and CorePlayer, which
// implements Media3's Player interface so the apps' screens drive it like any player.
android {
    namespace = "app.mediacore.player"
    compileSdk = 36
    defaultConfig {
        minSdk = 26
        consumerProguardFiles("consumer-rules.pro")
        ndk { abiFilters += ((findProperty("abis") as String?) ?: "arm64-v8a,armeabi-v7a").split(",") }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

kotlin { compilerOptions { jvmTarget.set(JvmTarget.JVM_17) } }

// The native library, cross-compiled with cargo and the NDK before every build.
val abis = ((findProperty("abis") as String?) ?: "arm64-v8a,armeabi-v7a").split(",")
val buildRust by tasks.registering(Exec::class) {
    val script = rootProject.file("../player/android/build.sh")
    inputs.dir(rootProject.file("../player/core/src"))
    inputs.dir(rootProject.file("../player/android/src"))
    outputs.dir(file("src/main/jniLibs"))
    commandLine(listOf("bash", script.path) + abis.flatMap { listOf("--abi", it) })
}
tasks.named("preBuild") { dependsOn(buildRust) }

dependencies {
    implementation(project(":core"))
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
    val media3 = "1.8.0"
    api("androidx.media3:media3-common:$media3")
}
