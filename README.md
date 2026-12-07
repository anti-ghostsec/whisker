# Whisker

[![Build](https://github.com/anti-ghostsec/whisker/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/anti-ghostsec/whisker/actions/workflows/build.yml)

A Matrix chat app for Linux, Windows and Android, written in Rust.

Whisker keeps all your accounts signed in at once, on any server, inside an encrypted vault. Alt accounts can sit in a hidden vault that only opens with its own passphrase.

![A group chat in Whisker](docs/screenshots/chat.png)

| ![Creating a vault](docs/screenshots/unlock.png) | ![Settings](docs/screenshots/settings.png) |
|---|---|

## Download

Get the latest build from [Releases](https://github.com/anti-ghostsec/whisker/releases/latest): `whisker-windows-x86_64-setup.exe`, `whisker-linux-x86_64.tar.gz` or `whisker.apk`. Whisker updates itself after that, and only installs files signed with its own key.

## What it does

- Many accounts at once, with tags, and a separate proxy (Tor, say) for each
- Encrypted vaults, hidden vaults and decoy files ([how they look on disk](docs/VAULTS.md))
- End-to-end encryption, with an extra post-quantum layer between Whisker users ([protocol](docs/PQ_PROTOCOL.md))
- Uploads stripped of metadata, link previews and YouTube through your own Invidious
- Bookmarks synced between your devices, sealed so the server can't read them
- Optional rewriting of how you type, so your accounts don't read alike
- Times shown in UTC, so screenshots don't give away your time zone
- AI accounts that can chat and moderate, with limits you set ([setup](docs/AI_ACCOUNTS.md))

## Build

```sh
cargo build --release
./target/release/whisker
```

Android needs the NDK and [xbuild](https://github.com/rust-mobile/xbuild):

```sh
rustup target add aarch64-linux-android
x build -p whisker --platform android --arch arm64
```

Release APKs are signed with the key whose SHA-256 is in `apps/whisker/android-release-cert.sha256`.

## Layout

```
crates/whisker-core    accounts, vaults, encryption, timeline
crates/whisker-agent   AI accounts
apps/whisker           the app (Slint, desktop and Android)
apps/whisker-agentd    command line, for running AI accounts on a server
```

Whisker works with any Matrix server and has extras on [anoncat](https://github.com/anti-ghostsec/anoncat). It is still early.

## License

GPL-3.0-or-later
