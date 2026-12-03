# Changelog

All notable changes to Correctr are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The app version lives in `src-tauri/Cargo.toml`. Pushing a `vX.Y.Z` tag that
matches that version publishes a GitHub Release whose notes are the matching
section below.

## [0.1.0] - 2026-12-03

First public release of Correctr, the Rust/Tauri successor to
[Smart Translator for macOS](https://github.com/weiykong/Smart-Translator-for-macOS).

### Added

- Menu-bar app (no Dock icon) with a live provider and model status.
- Global hotkey (`Ctrl+Cmd+C` by default) that corrects the current selection
  and pastes the result back.
- Streaming diff HUD anchored to the selection. Return accepts, Escape dismisses.
- Providers: OpenAI, Gemini, Anthropic, and any OpenAI-compatible endpoint.
- Translation targets, one-click skills, and clipboard undo.
- API keys are stored in the macOS login Keychain (service `app.correctr`).
  A key left in an older `config.json` is moved there on the next launch.
- Ad-hoc signed universal macOS build (Apple Silicon and Intel) attached to
  the GitHub Release as `Correctr.dmg` and `Correctr-macos.zip`. Not notarized.

### Security

- Provider API keys and custom-provider secrets are no longer written to
  `~/Library/Application Support/Correctr/config.json`.

### Known limitations

- The app is ad-hoc signed. Gatekeeper quarantines the download; clear it once
  with `xattr -dr com.apple.quarantine /Applications/Correctr.app`.
- Accessibility permission has to be granted on first launch and again after
  every update, because the ad-hoc signature changes.
