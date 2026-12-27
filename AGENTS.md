# Sluice

A standalone Rust download manager app with a built-in torrent client and torrent search. The Slint app is `app\`, the shared engine is `crates\`, the browser link and installer helper is `host\`, the installer is `setup\`.

## Live files

- Settings: `%LOCALAPPDATA%\Sluice\settings.json`.
- Search plugins in use: `%LOCALAPPDATA%\Sluice\search\nova3\`. The list in `crates\sluice-core\build.rs` selects files from `plugins\nova3\`. Confirm redistribution terms and update plugin credits before adding any.

## Rules

- Finish the whole open job list in one turn: while the build waits at the load gate, do every other owed part, and never end the turn on "still queued".
- Build only through `heavy.py run`; exit 75 means retry later, never go round it.
- The running copy holds the single-instance lock: back up, stop the running copy, then swap files.
- Capture the app with PrintWindow off-screen; it starts hidden in the tray and must never be brought to the front.
- Keep the window responding: draw only the rows on screen and never do file, network or plugin work on the window's thread. `app\src\window_tests.rs` must pass before every install.
- Never commit API keys: `jackett.json` and `prowlarr.json` stay out of `plugins\`.

## Tests and packaging

On clean Windows runners, use `cargo test --workspace --locked` and `node --test extension/tests/*.test.*`. Run `./scripts/package.ps1` to create the installer and both browser extensions. Use the tower load gate for local builds. Never run the installer smoke test on a personal profile.

## Releases

- Stable: push a tag like `v0.2.1`. The release workflow builds the app, the browser helper, then the installer, and publishes `sluice-setup.exe` with its checksum in the same step. The title is Sluice and the version.
- Nightly: check for changes daily, or run Stable and Nightly manually from main. It is a preview and is never the finished release. It does not build on every save to main.
- The checksum file has to be on the release when it goes up. The later scan is extra.
- Do not publish a build that was not tested, and do not reuse an old installer under a new name.

## Notes

- State file: `H:\System Configuration\notes\2026-12-11-sdm-search-state.md`.
