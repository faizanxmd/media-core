# Core Player

Core Player is Media Core's own video player for the Android apps. On the TV it is the only player: it
streams from `core-engine` over `core://` when the server offers it (`core_port` in `/api/v1/hello`), else
reads the file over HTTP, and a file it can't play ends in an error that says so. (The phone app still
plays with ExoPlayer.)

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
  be decoded. Dolby Vision 8.1 comes first and falls back to HEVC HDR10. Profile 7 (Blu-ray remuxes) plays
  as itself on a TV that takes it, and otherwise as 8.1, converted packet by packet (`codec::dovi`). Audio is passed through to the TV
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
  PlayerView and SubtitleView drive Core Player as any Media3 player. `CoreTracks` and `CoreCues`
  translate track lists and subtitles. `scrubTo` and `commitScrub` drive live scrubbing directly, and
  `skipBy` a remote's skips (`Player::skip`).
- `CorePrewarm` keeps one `Prewarm` (`NativePlayer.prewarmStart`): the TV's title page warms what Play
  would start, and `CorePlayer` takes it over (`NativePlayer.openPrepared`) when it opens the same address.

## macOS

`player/macos` builds `libcoreplayer_macos.a`, a static library with a C API
(`player/macos/include/coreplayer_macos.h`) that the SwiftUI app in `macos/` calls. Pictures decode on
VideoToolbox; each one reaches Swift through `on_frame` as a `CVPixelBuffer` with the host time (ns, the
`mach_absolute_time` clock) it should show at, and Swift queues it on an `AVSampleBufferDisplayLayer`.
`on_video_flush` asks Swift to drop what it queued after a seek. Sound plays on CoreAudio's default output.
The Mac advertises only 16-bit PCM, so over `core://` the server decodes every other sound track
(`Transform::AudioPcm`); surround is mixed down to stereo when the output has fewer channels. Dolby Vision
plays only as 8.1 (profile 7 is converted), else as HDR10.

Events come as `on_event(kind, json)`:

| kind | JSON |
| --- | --- |
| 1 opened | `{duration, video, audio, text, tracks:[{id, kind, lang, name, codec, mime, channels, width, height, default, forced, sdh, commentary, playable}], chapters:[{start, title}], keyframes}` |
| 2 phase | `{phase}`: `opening`, `buffering`, `ready`, `ended`, `failed` |
| 3 video size | `{width, height, aspect}` |
| 4 first frame | `{}` |
| 6 network | `{trouble}` |
| 7 error | `{kind, message}` |
| 8 tracks | `{audio, text}`, the chosen ids or `null` |

Subtitles come as `on_cues(json, bitmaps, count)`: `[{text, top}]` for text, and for PGS
`[{bitmap, x, y, w, h, cw, ch}]` where `bitmap` indexes the ARGB pictures passed alongside. Times are µs
(`start_us`, `position_us`), and no callback runs once `core_player_destroy` returns. `core_prewarm_start`
works as on Android, and `core_player_open_prepared` takes the prewarm over.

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

## Streaming packets: `core://`

Over HTTP the player fetches a file's bytes and demuxes them itself. `core-engine` (`player/server`) is a
small Rust server that demuxes on the server instead, with the same demuxers, and sends the player only the
packets of the tracks it plays, over one TCP connection (`core/src/stream/proto.rs` has the wire format).
A seek is one message on that connection; every packet carries the seek it belongs to, so stale ones are
dropped without another round trip. `CoreStreamDemuxer` (`core/src/stream/client.rs`) is just another
`Demuxer`, so the engine doesn't change, and a dropped connection is picked up again by the loader's
usual retry. The player acknowledges what it receives and the server keeps only about two
bandwidth-delay products in flight (`server/src/flow.rs`, measured per connection), so a seek on slow Wi-Fi
waits behind a few hundred KB of old packets instead of the megabytes TCP's buffers would hold. A parsed
film is kept and forked for each new connection (`Demuxer::fork`), so opening it again reads nothing from
disk, and `Handle::warm` parses one ahead of time. Sound tracks in files beside a film
(`Film.mc.en.stereo.m4a`) show up as more tracks of the film.

```sh
cargo run --release -p core-engine -- --root /srv/media --listen 0.0.0.0:8781 --token "$TOKEN"
cargo run --release -p mcplay -- play "core://10.0.0.2:8781/Movies/Film%20(2024)/Film%20(2024).mkv"
cargo test -p core-engine --test compare -- --nocapture   # http:// against core:// on the test clips
```

The key can also come from `CORE_ENGINE_TOKEN`, which keeps it out of the process list.

## Instant start: `Prewarm`

An app that expects Play soon (a title page opens, an episode nears its end) starts
`engine::Prewarm::start(uri, platform, opts)`. On a thread of its own it connects, opens the film, picks
the tracks the player would (`opts.prefs`), seeks to `opts.start_at` and loads a second or two from the
keyframe, without making any decoder. `Player::open_prepared(prewarm, …)` then takes that live session:
no connect, `OPEN`, `MANIFEST` or `SEEK`, and the loaded packets go straight to the decoders. Play pressed
while it is still opening waits for it; dropping it (the viewer backed out) halts it at once, connection
and thread included; if it failed on the network the player opens the film afresh, and any other failure
is reported as an open would report it. It works the same for files and `http://`.

## Live scrubbing

`Player::scrub(to)` shows the keyframe at or before `to` while the viewer drags; call it on every move and
end with `Player::commit_scrub(to, mode)` (or `seek`). Over `core://` each step is one `SCRUB` message,
and the server answers with that keyframe alone: no sound, no subtitles, no other pictures, never held
back by the flow-control window, then nothing until the next request. Other sources use
`Demuxer::scrub_frame`'s default (seek, read to the keyframe). The sound pauses once and is flushed once
when the drag ends; steps not yet sent are passed over for the newest one.

```sh
mcplay play "core://…/Film.mkv" --prewarm 5                    # Play after 5 s on the title page
mcplay play "core://…/Film.mkv" --scrub-burst 3:600:900:20 --commit 5:900
```

## Skipping and exact seeks

`Player::skip(delta)` is a remote's ±10 s tap. It lands on the keyframe closest to the target inside a
window around it (`+6…+14 s` for `+10 s`, `−14…−5 s` for `−10 s`, past or before where the film is), which
needs one picture decoded; with no keyframe there (no index, or a group of pictures longer than the window)
it seeks exactly to the target. Either way it is served from the queues when they hold it.

An exact seek over `core://` is a `SEEK_EXACT`, to servers that list `FEATURE_SEEK_EXACT` in their manifest
(older ones get a plain `SEEK`). The server then leaves out the pictures before the target that nothing refers
to (`codec::RefCheck`, read on the container's own length-prefixed packets); keyframes, reference pictures,
sound and subtitles all still come, so the picture at the target is the same. That thinned pre-roll is fit to
decode through but not to play from, so the video queue remembers it (`Queue::thinned_before`) and a later
seek that would start playing inside it goes to the server again for the whole pictures.

## Tracks the server changes

Before tracks are picked, `select::adapt` asks a `core://` server to change the ones this device would
otherwise struggle with (`ClientMsg::Transform`, for servers listing the feature):

- Dolby Vision 7 on a TV that takes only profile 8 (`FEATURE_DV_P81`): the server sends it as 8.1,
  enhancement layer left out and RPUs rewritten exactly as `dovi_tool -m 2` does (checked byte for byte
  against it in `codec::dovi`'s tests). From a file or `http://` the player does the same itself
  (`FilterKind::DoviP7ToP81`).
- Sound the TV can neither pass through nor decode, TrueHD or DTS-HD MA say (`FEATURE_AUDIO_PCM`): the
  server decodes it with an `ffmpeg` child (`server/src/audio_decode.rs`, fed the track as Matroska on its
  stdin) and sends 16-bit PCM in the shape `codec::pcm_params` gives. The player plays it as it comes
  (`RawPcm`, no MediaCodec), trimming to a seek's target sample by sample. Tracks that play as they are
  stay untouched.

The demuxer describes changed tracks as they arrive (`Transform::apply_to`), asks for the changes again on
every reconnect, and a prewarmed session keeps them. The server starts a decoder at the first packet after
each seek, and a seek, a switch of track or the end of the connection kills and reaps it.

## Checks

```sh
cd player && cargo fmt --check && cargo test && android/build.sh
```
