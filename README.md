<div align="center">

<img src="brand/studio-panel.svg" width="408" alt="Media Core">

# Media Core

Personal home-network media server and native video player for Android TV, Android, and macOS.

</div>

## Install

Download the [macOS player or Android apps](https://github.com/faizanxmd/media-core/releases/latest). To install the server on Linux, run the following command.

```sh
curl -fsSL https://github.com/faizanxmd/media-core/releases/latest/download/install.sh | sh
```

On Linux with systemd, check your state backup before upgrading. Rerun the installer to update the binary. It preserves the existing user service and configuration. When playback and downloads finish, use the restart command it prints.

To undo an upgrade, run `sh install.sh --rollback` from this checkout and follow the printed restart command. This restores the previous binary only. If the upgrade changed the database incompatibly, restore the matching pre-upgrade state with the service stopped before starting the older engine.

## Build from source

```sh
cargo build --release -p server
./target/release/core-engine --root /srv/data/media --http 0.0.0.0:8790 --listen 0.0.0.0:8791
```

## What is where

| Folder | What it is |
|---|---|
| `server` | Runs at home: the library, TorBox, the web page, and sending films to the apps |
| `streaming` | Brings films over the network: decides, fetches, keeps and drops |
| `player` | Plays films inside the apps: timing, picture, sound, subtitles |
| `shared` | What server and player both need: reading film files, and the language they talk in |
| `apps` | The TV, phone and Mac apps |
| `rehearsal` | Pretend evenings that time what a viewer would see |

## Links

[Releases](https://github.com/faizanxmd/media-core/releases) · [Changelog](CHANGELOG.md) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [MIT License](LICENSE)
