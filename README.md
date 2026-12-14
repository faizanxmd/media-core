<div align="center">

<img src="brand/studio-panel.svg" width="408" alt="Media Core">

# Media Core

Personal home-network media server and native video player for Android TV, Android, and macOS.

</div>

## Install

```sh
curl -fsSL https://github.com/faizanxmd/media-core/releases/latest/download/install.sh | sh
```

On Linux with systemd, rerun the installer to update. It leaves an active engine running and shows both versions. If a restart is pending, wait for playback and downloads to finish, then run `systemctl --user restart media-core.service`.

## Build from source

```sh
cd player && cargo build --release -p core-engine
./target/release/core-engine --root /srv/data/media --http 0.0.0.0:8790 --listen 0.0.0.0:8791
```

## Links

[Releases](https://github.com/faizanxmd/media-core/releases) · [Changelog](CHANGELOG.md) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [MIT License](LICENSE)
