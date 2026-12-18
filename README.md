# EchoStream TV for Windows 📺

[![journeys](https://github.com/joe2w1/EchoStreamTV-Windows/actions/workflows/journeys.yml/badge.svg)](https://github.com/joe2w1/EchoStreamTV-Windows/actions/workflows/journeys.yml)
[![secret-scan](https://github.com/joe2w1/EchoStreamTV-Windows/actions/workflows/secret-scan.yml/badge.svg)](https://github.com/joe2w1/EchoStreamTV-Windows/actions/workflows/secret-scan.yml)

**EchoStream TV for Windows** is the native Windows 10/11 desktop member of the EchoStream TV family of IPTV and TV-guide players. The family also covers Android TV, Google TV and onn boxes, Roku and Samsung (Tizen). It is built with **Tauri 2**: a Rust backend, a TypeScript interface in WebView2, and **libmpv** for hardware-accelerated playback.

You use **your own IPTV subscription** (Xtream Codes or M3U): the app contains no channels, accounts or provider addresses.

## ⬇️ Install

| | |
|---|---|
| **System** | Windows 10 or 11, 64-bit. The installer adds Microsoft's WebView2 runtime if it is missing. |
| **Installer** | `EchoStreamTV_<version>_x64-setup.exe`, built with [`scripts/build-installer.ps1`](#-building-from-source). Installers will be attached to [Releases](https://github.com/joe2w1/EchoStreamTV-Windows/releases) once they are signed. |
| **Where it installs** | For the current user only (no administrator rights), in `%LOCALAPPDATA%\EchoStreamTV`. |
| **First install** | Opens the account setup and waits for it. |
| **Upgrade** | An upgrade over an existing library skips setup and finishes on its own. Your accounts, favourites, recordings and settings stay. |
| **Uninstall** | Windows Settings › Apps. The library is kept unless you tick **Delete the application data**, which also removes the app's Credential Manager entries. |

Release notes for every version are in [docs/RELEASE_NOTES.md](docs/RELEASE_NOTES.md).

---

## ✨ Features

### 📡 Sources and guide
* **Xtream Codes and M3U playlists**, several at once, with per-source HTTP headers from the playlist and TLS checks that can be turned off per source.
* **Compressed guides and playlists**: gzip, xz and bzip2 XMLTV and M3U files are unpacked as they download.
* **Several XMLTV guides per playlist**, and **manual guide matching** for channels whose guide id doesn't match.
* Guide, playlist and movie-catalogue imports are **atomic**: a failed or truncated download never replaces what you already have.

### 📺 Live TV
* **Quick Guide** and a full **programme guide** that stay smooth with tens of thousands of channels and hundreds of thousands of programmes.
* **Unified search** across channels, groups, movies, series and the guide.
* **Playback that recovers by itself**: bounded reconnects, terminal handling of a channel that no longer exists (HTTP 404/410), and hints when the provider refuses a login or a connection limit is reached. A **per-host circuit breaker** stops repeated waits on a server that is down.
* **Stream format**: Auto (HLS, falling back to MPEG-TS), MPEG-TS or HLS. Hardware or software decoding.
* **Timeshift**: pause and rewind live TV, including HLS channels, with a cap on disk use.
* **Catch-up** (provider archive), with the archive address variant that works for your provider remembered.
* **Multi-View**: several channels at once in tiles.
* **Recordings**: one-off, daily and weekly, with padding before and after, and live progress.

### 🎬 Movies and series
* Browse, sort and search large catalogues; **Continue Watching** for movies and episodes.
* **Downloads** of movies, episodes and catch-up programmes, with a queue, resume and a free-space pause.
* Optional **movie details from TMDB** (your own API key; off by default).
* **Movies in more than one source**: choose a preferred copy; if it's gone (HTTP 404/410), playback moves to another copy at the same position.

### 🔌 Elsewhere
* **Open in mpv or VLC** at the same position, without putting the stream address or your login on their command line. Your position is still saved to Continue Watching.
* **Parental PIN** for locked channels and titles, and a settings lock.
* **Link an account or edit channels from a phone**, through the EchoStream TV relay. It is end-to-end encrypted: the relay only passes ciphertext.
* **Backup and restore** in Universal Backup v2, the format shared with the other EchoStream TV apps (no passwords, tokens or PINs in the file).
* **Redacted diagnostics report** for playback problems, with logins, passwords and tokens removed.

---

## 🔒 Privacy and security

* **Secrets in Credential Manager.** Account passwords and the database key are stored there, under `EchoStreamTV/…`. Stream addresses saved in the database are encrypted (AES-GCM) with that key.
* **Logs scrubbed.** Logs, crash logs and the diagnostics report have logins, passwords and tokens removed.
* **Interface sees less.** Stream addresses of recordings never cross into the web interface.
* **Exports go only where you choose.** They are written only to a file you pick in Windows' save dialog.
* **Checked commands.** Remote edits run only as validated, typed operations, and the parental PIN and settings lock are enforced in the backend.

| What | Where |
|---|---|
| Library: database, recordings, timeshift buffer, downloads, logs, and the program itself | `%LOCALAPPDATA%\EchoStreamTV` |
| WebView2 data | `%LOCALAPPDATA%\com.echostream.tv.windows` |
| Account passwords, database key, parental PIN | Windows Credential Manager, `EchoStreamTV/…` |

---

## 🛠️ Repository structure and tech stack

```text
EchoStreamTV-Windows/
├── src/                     # Interface: TypeScript (no framework), Vite; components/, state/, api/
├── src-tauri/               # Backend: Rust, Tauri 2
│   ├── src/                 # player/ (libmpv), db/ (SQLite, FTS5), parsers/ (M3U, XMLTV, Xtream, TMDB),
│   │                        # recording/, downloads/, relay/ (pairing and remote edit), security/, net/
│   ├── benches/             # Criterion benchmarks and their baseline
│   ├── examples/            # gen_fixtures: synthetic large catalogues for tests and benchmarks
│   ├── nsis/                # Installer hooks (setup on fresh installs, clean-up on uninstall)
│   └── tauri.conf.json
├── e2e/                     # Performance journeys and their per-machine baselines
├── scripts/                 # build-installer.ps1, sign-file.ps1, fetch-libmpv.ps1, bench.ps1,
│                            # version.mjs, fixture-server.mjs, guardsweep.py
├── specs/                   # Test vectors shared with the other EchoStreamTV apps (read by the unit tests)
├── docs/RELEASE_NOTES.md
├── .github/workflows/
│   ├── journeys.yml         # Windows: version check, unit tests, performance journeys, benchmarks
│   └── secret-scan.yml      # Gitleaks secret and credential scan
├── run-release.bat          # Build (with release tests) and launch a release build
├── test-dev.bat             # Run the app in development mode
└── VERSION
```

---

## 🚀 Building from source

**You need:**
* Windows 10/11 x64.
* [Node.js](https://nodejs.org/) 22.
* [Rust](https://rustup.rs/), stable, MSVC toolchain, with the Visual Studio Build Tools' *Desktop development with C++*.
* PowerShell 5.1 or later.

```powershell
npm ci
# Downloads libmpv-2.dll from the pinned mpv build and checks its SHA-256
powershell -ExecutionPolicy Bypass -File scripts\fetch-libmpv.ps1
# Development mode (Vite on port 1420 plus the app)
.\test-dev.bat
```

* **Release build:** `run-release.bat` builds and launches one. It runs the release-mode tests first unless you pass `--skip-tests`; `--no-launch` builds only.
* **Installer:** `scripts\build-installer.ps1`. It stops before bundling if the version copies don't match `VERSION`, `npm run build` fails, or `cargo test --release` fails. The installer is copied to `installer\`.
* **Signing:** set `ECHO_SIGN_CERT` to a `.pfx` file or a certificate thumbprint, and `ECHO_SIGN_CERT_PASSWORD` if the `.pfx` has one. Every file the installer ships is then signed, and the signatures are checked after the build. The options are in [`scripts/sign-file.ps1`](scripts/sign-file.ps1).

## 🧪 Tests and benchmarks

| Command | What it checks |
|---|---|
| `cargo test --manifest-path src-tauri/Cargo.toml` | Unit tests: parsers, database, player state, security, relay crypto, and the shared cases in [`specs/`](specs/README.md) |
| `npm run build` | TypeScript type check and the production bundle |
| `npm run e2e` | Performance journeys on synthetic catalogues (launch, group open, zap, search, guide refresh, VOD), compared with this machine's baseline and the budgets. Needs a `perf-fixtures` build; the steps are at the top of [`e2e/journeys.mjs`](e2e/journeys.mjs) |
| `scripts\bench.ps1` | Criterion benchmarks (parsers, database, search), compared with the stored baseline |
| `python scripts/guardsweep.py` | Finds code that blocks while holding a lock taken in an `if let` / `while let` condition |
| `npm run version:check` | `package.json`, `Cargo.toml` and `tauri.conf.json` carry the version in `VERSION` |

`perf-fixtures` builds never touch the Credential Manager: their database key exists only in the test profile.

## 🏷️ Versions and releases

* **The version lives in `VERSION`.** `npm run version:set -- 1.9.0` writes it there and to every copy: `package.json`, `package-lock.json`, `src-tauri/Cargo.toml`, `Cargo.lock` and `tauri.conf.json`.
* **The code picks it up by itself.** Rust reads it from `Cargo.toml`, and the interface from `VERSION` through Vite.
* **Release notes** go in [docs/RELEASE_NOTES.md](docs/RELEASE_NOTES.md).

---

## 📄 License

This project is licensed under the Apache License 2.0 ([LICENSE](LICENSE)).

The installer bundles **libmpv** from the pinned [mpv-winbuild-cmake](https://github.com/shinchiro/mpv-winbuild-cmake) build named in `scripts/fetch-libmpv.ps1`. libmpv and the libraries it is built with have their own licenses; mpv itself is GPL-2.0-or-later, or LGPL-2.1-or-later depending on how it is built.
