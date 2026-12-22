// swift-tools-version:6.0
// Media Core for macOS: the SwiftUI app, on the Rust player (player/mac).
// `apps/mac/build.sh` builds the player first and packages "Media Core.app"; a plain
// `swift build` works once `target/release/libcoreplayer_macos.a` exists.
import PackageDescription

/// Where libcoreplayer_macos.a is: CORE_PLAYER_LIB_DIR, else the workspace's release build.
let rustLibDir = Context.environment["CORE_PLAYER_LIB_DIR"]
    ?? (Context.packageDirectory + "/../../target/release")

let package = Package(
    name: "MediaCore",
    platforms: [.macOS(.v15)],
    products: [
        .executable(name: "MediaCore", targets: ["MediaCore"]),
    ],
    targets: [
        // The C API in player/mac/include/coreplayer_macos.h, and the static library behind it.
        .target(
            name: "CCorePlayer",
            path: "Sources/CCorePlayer",
            linkerSettings: [
                .unsafeFlags(["-L", rustLibDir]),
                .linkedLibrary("coreplayer_macos"),
                .linkedFramework("VideoToolbox"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("AudioToolbox"),
                .linkedFramework("CoreAudio"),
                .linkedFramework("CoreFoundation"),
            ]
        ),
        .executableTarget(
            name: "MediaCore",
            dependencies: ["CCorePlayer"],
            path: "Sources/MediaCore",
            resources: [.process("Brand")]
        ),
        .testTarget(name: "MediaCoreTests", dependencies: ["MediaCore"]),
    ],
    swiftLanguageModes: [.v5]
)
