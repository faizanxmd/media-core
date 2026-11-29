# Core Player

Core Player is Media Core's own video player for the Android apps. It replaces ExoPlayer for files the
server streams, so playback never again depends on tuning someone else's player. ExoPlayer stays as a
fallback (TV app: Settings › Player).

It is written in Rust (`player/`), with a thin Android layer in Kotlin (`android/player`). Decoding stays on the
device's own hardware decoders (MediaCodec); everything around them is ours: reading the file over the network,
the clock, keeping sound and picture together, seeking, and subtitles.

## The pipeline

```text
 ByteSource ──▶ Demuxer ──▶ PacketFilter* ──▶ Decoder ──▶ Output
 io/           container/   codec/            platform    platform
                              └──▶ subtitle decoders ──▶ cues for the app
```

Each stage is a trait, and each stage knows only the one before it.

- **ByteSource** (`core/src/io`) gives bytes at an offset. `FileSource` reads local files. `HttpSource` keeps
  one long streaming request running ahead of playback into a block cache, makes separate range requests for
  far jumps, and reconnects with backoff when the network drops.
- **Demuxer** (`core/src/container`) turns a file into tracks and packets (`media.rs`). Containers register
  in `container::FORMATS` and are picked by a probe score: Matroska, and MP4 (normal and fragmented,
  which covers the Light copies). MPEG-TS would be one more `Format`, and nothing else changes.
- **PacketFilter** (`core/src/codec`) reshapes packets for a decoder, for example length-prefixed NAL units
  to Annex B.
- **Decoder options** (`codec::options`, `codec/audio.rs`) list, in order of preference, the ways a track can
  be decoded. Dolby Vision 8.1 comes first and falls back to HEVC HDR10. Audio is passed through to the TV
  compressed (DD+, DD, DTS, DTS-HD, TrueHD) when the output takes it, and decoded to PCM otherwise. A new
  codec is one more entry here.
- **Platform** (`core/src/platform.rs`) is the device: which decoders exist, a video decoder, audio decoders,
  and an audio output. `sim.rs` is a fake device, so the whole engine runs and is tested on a desktop.

## The engine

`core/src/engine` owns time. It runs a few threads that share one `Core`:

- **control** opens the file, picks tracks (`select.rs`), and runs the state machine: Opening → Buffering
  → Ready ⇄ Buffering → Ended or Failed. Every seek, track switch and recovery goes through one `seek`, so
  there is exactly one way the pipeline restarts.
- **loader** reads packets ahead into three queues (video, audio, subtitles) until 40 s or 160 MB is
  buffered. The queues keep 30 s of history, so a skip back is served from memory without the network.
- **lanes**, one per stream, feed their decoder and pace its output. The audio lane writes to the output and
  the media clock follows what the hardware says it has played. The video lane releases each frame for its
  vsync, drops frames that are too late, skips pictures nothing else refers to on the way to an exact seek
  target, and recovers a stalled decoder itself.
- **subtitles** decode the chosen track into a store of cues and tell the app when what's on screen changes.
  Text keeps italics and nothing else, so the app draws it in its own style. Blu-ray pictures (PGS) become
  bitmaps placed on the frame. Subtitle files beside the video (`Movie.en.srt`, from the server's list) are
  extra tracks, read whole when chosen.

Every queue entry carries a generation number. A seek bumps it, and stale packets from before are dropped
wherever they are. That makes seeking simple to get right.

## Android

`player/android` is the Rust side of the binding: MediaCodec through the NDK, the device's capabilities as
the Kotlin side reports them, and the JNI entry points. `player/android/build.sh` cross-compiles it for
32-bit and 64-bit ARM; Gradle runs it before every build of `android/player`.

`android/player` is the Kotlin side:

- `NativePlayer` declares the native calls.
- `AudioOut` wraps the AudioTrack the engine writes into.
- `DeviceCaps` scans the device's decoders and passthrough formats.
- `CorePlayer` implements Media3's `Player` interface (through `SimpleBasePlayer`), so PlayerActivity,
  PlayerView and SubtitleView drive Core Player exactly as they drove ExoPlayer. `CoreTracks` and `CoreCues`
  translate track lists and subtitles.

## Trying it on a desktop

`mcplay` (`player/cli`) runs the engine on the simulated device:

```sh
cd player
cargo run --release -p mcplay -- probe /srv/media/film.mkv
cargo run --release -p mcplay -- play /srv/media/film.mkv --for 20 --seek 5:3600
cargo run --release -p mcplay -- play http://10.0.0.2:8780/api/v1/stream/abc --sidecar film.en.srt --subs 1:10000
```

`play` reports startup and seek times, dropped frames, A/V sync and frame pacing. `MCPLAY_AUTH` sets the
Authorization header for a server stream.

## Checks

```sh
cd player && cargo fmt --check && cargo test && android/build.sh
```
