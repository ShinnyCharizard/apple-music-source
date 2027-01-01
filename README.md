# Apple Music (Lossless)

Native Rust process source plugin for Apple Music with a single account
sign-in, an isolated FairPlay worker process, bit-perfect ALAC Hi-Res lossless
playback (up to 24-bit/192 kHz), Dolby Atmos (E-AC-3), AAC-LC fallback,
SQLite-backed library browsing, lyrics, and on-demand 2x2 playlist covers.

Version 2.0.0 replaces the earlier Python/Go hybrid implementation under the
same plugin ID (`io.github.shinnycharizard.apple-music`). Linux x86_64 (native
and Flatpak with the same package) and experimental Windows x86_64 are
supported. An active Apple Music subscription is required.

## Windows support (experimental)

Windows x86_64 support is experimental. It needs no WSL: the FairPlay worker is
a native Windows process that loads Apple's own libraries with
[libhybris-win](https://github.com/silentone12725/libhybris-win), so this plugin
still runs Apple's FairPlay rather than circumventing DRM. It needs Windows 10
version 1709 or later and a CPU with FSGSBASE.

A sign-in saved in WSL by an earlier version is copied over the first time the
worker starts, so upgrading does not sign you out.

## Connect your account

Open the plugin settings and follow the four-step assistant:

1. **Prepare**: Download and verify the 22 pinned Apple Android FairPlay
   libraries into the plugin's private cache directory. Apple's proprietary
   `.so` binaries are never bundled in this repository or in release ZIPs;
   every file is checked against its exact byte size and SHA-256 digest before
   installation. If automatic download is blocked on your network, open the
   manual setup option to copy a shell/PowerShell command or import a local
   folder containing the verified files.
2. **Sign in**: Sign in once with your Apple Account and password, then enter
   Apple's verification code if requested. The single authenticated session
   drives both Apple Music catalog browsing and lossless playback.
3. **Quality**: Choose the stereo quality cap (`Hi-Res Lossless`, `Lossless`,
   or `High Quality AAC`) and toggle `Dolby Atmos (E-AC-3)` independently.
4. **Ready**: Review account status, adjust quality or Dolby Atmos at any time,
   verify the connection, sign out, or forget the local device identity.

Passwords and two-factor codes are never written to disk or returned to the
settings form.

## Features in 2.0.0

- **Single sign-in**: One Apple Account login handles both FairPlay playback
  and personal catalog/library operations.
- **Isolated FairPlay worker**: All `libhybris`/Bionic calls run inside a
  dedicated `--fairplay-worker` child process over a private stdin/stdout pipe
  (libhybris on Linux x86_64, libhybris-win on Windows x86_64).
- **Lossless, Hi-Res, Dolby Atmos, and AAC**:
  - ALAC streams decrypt in memory (CBC-S) and decode into seekable PCM WAV
    with exact bit depth and sample rate preserved.
  - Dolby Atmos (`ec-3`) and AAC-LC streams repackage into clean seekable M4A
    without misreporting lossless bit depth.
  - Personal library uploads (`i.*`) without a catalog counterpart fall back to
    `webPlayback` when available.
  - Background worker warming and `preload` -> `play` ticket reuse minimize
    first-track startup delay.
- **Library and browsing**:
  - Local SQLite WAL index (`library-<account>.sqlite3`) powering fast filtered
    collection views (`All`, `Playlists`, `Songs`, `Albums`, `Artists`,
    `Favorites`) with incremental, paced, view-prioritized sync and single-flight
    API deduplication.
  - Discovery tabs (`Home`, `Browse`, `Radio`, `Genres`), search with lossless
    and Hi-Res filters, artist views, album related releases, synchronized TTML
    lyrics, and `music.apple.com` / `applemusic://` link resolution.
  - Separate favorite and library actions, playlist creation/copy/add, and
    read-only playlist folder trees.
  - On-demand 600x600 2x2 JPEG cover collages generated locally for custom
    playlists without explicit artwork.

## Build and verify

Prerequisites: Rust 1.90+, C compiler (`cc`), `zip`/`unzip`, and `readelf`.

```bash
cargo test --workspace --offline
./tools/build-linux
./tools/smoke-native dist/2.0.0-x86_64-unknown-linux-gnu --direct
```

`./tools/build-linux` builds the release binary, stages
`dist/2.0.0-x86_64-unknown-linux-gnu/`, creates
`dist/apple-music-source-2.0.0-linux-x86_64.zip`, enforces package size limits,
verifies zero proprietary Apple `.so` binaries are packaged, and rejects any
Linux ELF requiring `glibc` newer than `2.39`.

For Windows x86_64, build `plugin.exe` with `x86_64-pc-windows-msvc` and package
it with the libhybris-win runtime in `runtime/windows/`:

```bash
./tools/build-windows --windows-bin /path/to/plugin.exe
```

## License and credits

This plugin is licensed under `GPL-3.0-or-later`; see `COPYING` and `NOTICE`.
Apple's proprietary Android binaries retain their own licenses and are never
redistributed.
