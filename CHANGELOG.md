# Changelog

All notable changes to Correctr are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The app version lives in `src-tauri/Cargo.toml`. Pushing a `vX.Y.Z` tag that
matches that version publishes a GitHub Release whose notes are the matching
section below.

## [0.1.2] - Unreleased

### Added

- Optional live correction powered by a bundled local model. Release builds
  fetch and bundle the model.
- Accessibility guidance and hotkey validation in Settings.
- Release packaging, changelog, and security documentation.

### Changed

- API keys are stored in the macOS login Keychain (service `app.correctr`).
  A key left in an older `config.json` is moved there on the next launch.
- Ad-hoc signed universal macOS build (Apple Silicon and Intel) attached to
  the GitHub Release as `Correctr.dmg` and `Correctr-macos.zip`. Not notarized.

### Security

- Provider API keys and custom-provider secrets are no longer written to
  `~/Library/Application Support/Correctr/config.json`.

### Fixed

- Live fixes and undo no longer corrupt text when you keep typing.
- Typed words are no longer written to the log.
- Live correction turns itself off cleanly when it cannot start, and survives
  rapid toggles.
- Reject bare-key global hotkeys; validate before registration and roll back.
- Cancel superseded and dismissed model requests.
- Show provider errors sent inside a stream, and keep a final line that has no
  trailing newline.
- Preserve multi-byte text split across network chunks.
- Fix tray freezes when toggling live correction.

## [0.1.1] - 2026-12-10

### Fixed

- Return and Escape work in the preview HUD as soon as it opens.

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

### Known limitations

- The app is ad-hoc signed. Gatekeeper quarantines the download; clear it once
  with `xattr -dr com.apple.quarantine /Applications/Correctr.app`.
- Accessibility permission has to be granted on first launch and again after
  every update, because the ad-hoc signature changes.
