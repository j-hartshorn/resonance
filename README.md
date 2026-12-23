# Resonance

A terminal app for small-group voice chat that sounds like sitting in the same room: spatial, hi-fi, peer-to-peer and end-to-end encrypted.

Early and experimental. See [docs/vision.md](docs/vision.md).

## Build

```sh
cargo build
cargo run
```

## Calling someone

Press `l` for a link and send it to the other person. They press `j` and paste it. If they cannot reach you directly, their app shows a reply code: they send it back, and you press `r` and paste it. Wear headphones.

Each side asks a public STUN server (Cloudflare, then Google) for its own public address. Some strict networks, such as certain mobile and office ones, cannot connect.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
