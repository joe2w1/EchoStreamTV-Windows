# Release notes

The version lives in `VERSION` at the repo root. `npm run version:set -- x.y.z` writes it there and to every copy (`package.json`, `package-lock.json`, `src-tauri/Cargo.toml`, `src-tauri/Cargo.lock`, `src-tauri/tauri.conf.json`). `npm run version:check`, the installer build and CI stop if a copy differs. The Rust code reads the version from `Cargo.toml` and the interface from `VERSION`; that covers the user agent and Settings › About.

**Making a release:**
1. Add the version's `## x.y.z (date)` section here and set the version.
2. Merge to `main`, then tag `vx.y.z`.
3. Build the installer with `scripts\build-installer.ps1`, signed (`ECHO_SIGN_CERT`).
4. Attach it to a GitHub Release with this section as its notes.

## 1.8.0 (unreleased)

Everything since the first Windows build: a full audit of the app against IPTVnator and the other EchoStream TV apps, then 12 sprints of fixes, speed work and new features.

**Before upgrading:** the library (`%LOCALAPPDATA%\EchoStreamTV\echostream.db`) is upgraded on first start, and 1.7.0 may not work with it afterwards. Keep a copy if you might go back.

### Playback that doesn't hang or give up
- **No more freezes** when stopping playback, changing channel, closing Multi-View or closing the app. Stopping, restarting and teardown now run without blocking the window, and two deadlocks were removed.
- **Reconnects** are bounded and resume where the stream stopped, for live TV and movies.
- **Final errors stop retrying.** A channel or title that no longer exists (HTTP 404/410) stops retrying and says so.
- **Timeshift keeps going** where a stream's timestamps restart, as some providers' streams do at programme or ad breaks.
- **A stall in timeshift** retries where you are, then returns to live with timeshift stopped. Before, it reconnected live while timeshift kept running behind it.
- **Provider hints.** When a provider refuses a login or hits its connection limit, the app says which. One-connection plans release the old stream before opening the next.
- **Stray false alarms fixed.**
  - Audio-only channels are no longer treated as frozen.
  - The end of a movie is treated as the end, not a stall.
  - Audio, subtitle and picture-shape choices reset when a new channel loads.
- **Per-channel M3U headers** (user agent, referrer and others) reach the player.
- **TLS certificates** are checked by default, with an opt-out per source.
- **A channel change no longer waits** for a busy interface.

### Faster with large catalogues
- **Measured on large catalogues.** Tested on synthetic libraries of 50,000 channels, 100,000 movies and 500,000 programmes, with budgets checked on every build.
- **Faster everyday actions:** search, opening a group, the guide, and zapping. The guide and channel lists draw only what is on screen.
- **Safe imports.** Guide, playlist and movie-catalogue imports replace the old data only once complete, so a failed or cut-off download never empties a list.
- **Background refreshes.**
  - One scheduler refreshes sources with limited concurrency.
  - Long jobs show progress and can be cancelled.
  - A click never waits for a sync.
- **Movies and series** are sorted, filtered and paged in the database.
- **Long upgrades** of the library keep the window responsive.

### New
- **Timeshift for HLS channels**, keyframe-aligned segments, a cap on disk use, and a "behind live" time that keeps updating while paused.
- **Catch-up** seeks round to the right minute, and the archive address variant that works for your provider is remembered.
- **Recordings:**
  - padding before and after;
  - daily and weekly repeats;
  - live progress;
  - unique file names;
  - HLS recordings that finish at the stream's end.
- **Open in mpv or VLC** at the same position (Continue Watching keeps the position), with no stream address or login on their command line.
- **Downloads** of movies, episodes and catch-up programmes: a queue, resume, and a pause when free space drops under 1 GiB.
  - A web page or error message sent instead of the video fails the download with the reason, instead of being saved.
  - A locked title queued after entering the PIN still downloads when its turn comes, even if the app has locked again.
- **Guides:** several XMLTV guides per playlist, and manual matching of a channel to a guide channel. Backups keep the matches.
- **Compressed guides and playlists:** gzip, xz and bzip2 files are unpacked as they download. M3U titles are read correctly.
- **Diagnostics report** for playback problems, with logins, passwords and tokens removed. A per-host circuit breaker stops repeated waits on a server that is down. It covers the player, Multi-View tiles, the provider's API, and playlist and guide downloads, and a server that never answers counts as down.
- **Movie details from TMDB**, opt-in with your own API key, with back-off when TMDB limits requests.
- **Movies in more than one source:** choose a preferred copy. If it's gone (HTTP 404/410), playback moves to another copy at the same position.

### Security and privacy
- **Database key protected.** It is never overwritten, even when it can't be read; a reset needs your confirmation and keeps a copy of the old key.
- **Recording addresses protected.** Stream addresses of recordings are encrypted and never sent to the interface.
- **No addresses in errors.** Errors no longer carry stream addresses.
- **Logs scrubbed.** Logs and crash logs have logins, passwords and tokens removed. The log that Settings shows, copies and exports also removes every saved source's login and any token in a stream address.
- **Remote edits validated.** Edits from a phone run only as validated, typed operations.
- **Parental PIN and settings lock.**
  - PIN checks run one at a time.
  - The settings lock is enforced in the backend.
  - The PIN is asked before a locked view or settings open.
- **Relay hardened.** The relay session stays in the backend, and only the EchoStream TV relay is allowed.
- **Exports go only to the file you choose** in Windows' save dialog.
- **libmpv checked.** The installer build stops if the bundled libmpv doesn't match its pinned SHA-256.

### Interface
- **Adding a playlist that won't load** says why and adds nothing. Before, an address that wasn't a playlist added an empty source.
- **Dialogs.** Accessible dialogs, with focus kept inside, replace the browser's prompt and confirm boxes.
- **Fixes:**
  - Keyboard shortcuts respect modifier keys.
  - The fullscreen title bar no longer covers the HUD.
  - Multi-View tiles stay aligned across display scaling changes.
- **Startup errors** show an error screen instead of a blank window.
- **Lighter drawing.** Fewer blur effects, and only GPU-composited animations.

### Installer
- **Upgrades** over an existing library skip the account setup and finish on their own.
- **Uninstall with "Delete the application data"** removes the library folder and the app's Credential Manager entries. Updates never delete data.
- **Checked builds.** The installer build runs the tests first and signs every file it ships when a certificate is configured.

### For developers
- **Performance journeys** (`npm run e2e`) and Criterion benchmarks, each compared with a per-machine baseline. CI runs them on Windows (`.github/workflows/journeys.yml`).
- **Secret scanning.** Gitleaks runs in CI (`.github/workflows/secret-scan.yml`).
- **One version source.** The version lives only in `VERSION` (`scripts/version.mjs`).

## 1.7.0 (2026-12-03)

The first native Windows build of EchoStream TV: Tauri 2 with libmpv, Xtream Codes and M3U sources, live TV with a programme guide, catch-up, timeshift, recordings, Multi-View, movies and series, a parental PIN, and phone pairing through the relay.
