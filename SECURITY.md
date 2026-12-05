# Security

Report vulnerabilities privately via [GitHub Security Advisories](https://github.com/faizanxmd/media-core/security/advisories/new).

## Model

- **Home network only:** `core-engine` accepts loopback and private LAN addresses (`10/8`, `172.16/12`, `192.168/16`, IPv6 ULA/link-local) with home-network `Host` headers. Do not port-forward `8790` or `8791`, and do not put an unconfigured local reverse proxy in front of it.
- **Paired device keys:** every API route (except discovery, setup, pairing, and APK downloads) requires a 32-byte random device key (`Authorization: Bearer` or `HttpOnly`/`SameSite=Strict` cookie), stored server-side as SHA-256 (`0600`). Apps verify the server via HMAC before sending their key.
- **Plain HTTP on LAN:** traffic is unencrypted on the local network; run only on a trusted WPA2/WPA3 network.

## Verify downloads

```sh
sha256sum -c SHA256SUMS --ignore-missing
gh attestation verify core-engine-linux-amd64 --repo faizanxmd/media-core
```

Only the latest release receives security fixes. Re-run `install.sh` to update.
