# Contributing to Correctr

Issues and pull requests are welcome. Correctr is a macOS menu-bar app
(Rust, Tauri 2, a small TypeScript frontend). Open an issue before a large
change so the approach can be settled first.

## Develop

Requirements: macOS 12 or newer, Rust stable, Node 24 (CI uses Node 24).

```bash
npm install
npm run tauri dev
```

`CORRECTR_SHOW_SETTINGS=1 npm run tauri dev` opens the settings window on launch.

The bundle is ad-hoc signed. After each rebuild, macOS drops the Accessibility
grant. Tick Correctr again in System Settings → Privacy & Security →
Accessibility, or the hotkey will not fire. If that pane hangs, use the tray
item **Reset Accessibility Grant…**, relaunch, and tick it again.

## Checks

CI runs these on every pull request. Please run them before pushing.

```bash
node scripts/sync-version.mjs --check
node scripts/changelog-notes.mjs --check
npm run build
```

On macOS, from `src-tauri`:

```bash
cargo clippy -- -D warnings
cargo test
```

`npm run build` type-checks the frontend and refuses to build when
`package.json` does not match the Cargo.toml version.

## Version

The only version to edit by hand is `version` in `src-tauri/Cargo.toml`.
`tauri.conf.json` has no `version` field, so the macOS bundle version comes
from that crate version. After changing it:

```bash
node scripts/sync-version.mjs
```

That copies the version into `package.json` and the root entries of
`package-lock.json`. Add a `## [X.Y.Z]` section at the top of `CHANGELOG.md`
(Keep a Changelog style). The release workflow uses that section as the
GitHub Release notes.

## Releasing

Releases are cut by the maintainer, not by pull requests.

1. Merge the version bump to `main`.
2. Tag the merge commit and push the tag: `git tag vX.Y.Z && git push origin vX.Y.Z`.
   The tag must match `src-tauri/Cargo.toml`. `.github/workflows/release.yml`
   builds a universal ad-hoc signed app, packages `Correctr.dmg` and
   `Correctr-macos.zip`, and publishes the GitHub Release. It does not notarize.
3. Copy the `Correctr.dmg` digest from the release's `SHA256SUMS` asset into
   `packaging/homebrew/correctr.rb`, replacing the placeholder, and open a
   pull request on [weiykong/homebrew-tap](https://github.com/weiykong/homebrew-tap).
   Do not push the cask from this repository.

## Secrets

Do not commit API keys, `config.json`, or keychain exports. See
[SECURITY.md](SECURITY.md).

## Code style

Match the surrounding code. Keep changes focused. The hotkey, paste-back, and
preview HUD have macOS-specific constraints called out in the README
architecture section; read those before editing `src-tauri/src/lib.rs`.
