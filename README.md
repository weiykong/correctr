# Correctr

[![CI](https://github.com/weiykong/correctr/actions/workflows/ci.yml/badge.svg)](https://github.com/weiykong/correctr/actions/workflows/ci.yml)
[![MIT License](https://img.shields.io/badge/license-MIT-green)](LICENSE)
[![macOS 12+](https://img.shields.io/badge/macOS-12%2B-blue)](https://github.com/weiykong/correctr/releases)

AI text corrector and translator for the macOS menu bar. Correctr succeeds the archived
[Smart Translator for macOS](https://github.com/weiykong/Smart-Translator-for-macOS):
the same `Ctrl+Cmd+C` hotkey, rebuilt in Rust and Tauri with a native settings window
and a streaming diff HUD. Providers are OpenAI, Gemini, Anthropic, and any
OpenAI-compatible endpoint.

## Features

- **Menu-bar app** — tray icon with live status (provider + model), no dock clutter
- **In-place Diff Preview & Streaming** — a floating glass HUD streams the answer with a
  word-level diff (additions/deletions) before it replaces your text
- **Anchored to your selection** — the HUD is placed next to the text you selected
  (Accessibility `AXBoundsForRange`), below it by default, flipped above when there is no
  room, clamped to the monitor it belongs to
- **Transient by design** — `↵` accepts and pastes, `Esc` dismisses, *any other key* or a
  click anywhere else makes it disappear
- **Global hotkey** `Ctrl+Cmd+C` — correct the selected text anywhere; the result is pasted
  back over the selection and kept on the clipboard
- **Providers** — OpenAI, Gemini, Anthropic, plus **any OpenAI-compatible endpoint**
  (Together, Fireworks, vLLM, LM Studio, a company gateway…)
- **Translate** — clipboard → any language, targets managed in settings
- **Skills** — one-click clipboard actions (Token Saver, Debug Helper, Explain Code, Commit
  Message, JSON Cleaner) + your own
- **Undo** — one click restores the previous clipboard
- **Keys stay in the Keychain** — the macOS login keychain, service `app.correctr`.
  `config.json` holds everything else and is mode `600`. A key left in an older
  config file is moved into the Keychain on the next launch

Removed vs. the Python version: Playwright Gemini bridge, LLM-generated skill wizard,
Ollama native protocol (any Ollama endpoint works as a custom OpenAI-compatible provider),
and the old legacy config migration path.

## Screenshots

Screenshots are not in the repository yet. The shots to take (tray menu, streaming
diff HUD, settings) and how to add them are in
[`docs/screenshots/README.md`](docs/screenshots/README.md). Do not link images that
are not in that folder, and do not commit a shot that shows an API key or private text.

## Install

macOS 12 or newer. The download is ad-hoc signed and not notarized, so Gatekeeper
will quarantine it the first time.

### Download

1. Open [GitHub Releases](https://github.com/weiykong/correctr/releases) and download
   **Correctr.dmg** (or **Correctr-macos.zip** if you prefer a zip).
2. Open the disk image and drag **Correctr** to Applications.
3. Clear the quarantine flag, then launch the app:

   ```bash
   xattr -dr com.apple.quarantine /Applications/Correctr.app
   open /Applications/Correctr.app
   ```

   You can instead right-click the app, choose **Open**, and confirm the prompt.

### Homebrew

Once the cask is in the tap:

```bash
brew tap weiykong/tap
brew install --cask correctr
```

`brew` prints the same quarantine and Accessibility steps. The formula in this
repo is [`packaging/homebrew/correctr.rb`](packaging/homebrew/correctr.rb). It is
not in the tap until a release exists and the placeholder `sha256` in that file
has been replaced.

### Accessibility

Correctr needs Accessibility permission for the global hotkey, for synthesizing
⌘C / ⌘V, and for placing the preview next to your selection.

System Settings → Privacy & Security → Accessibility → enable **Correctr**.

Turn it on again after every update. The build is ad-hoc signed, so each release
has a new code signature and macOS drops the previous grant. If the pane hangs
or Correctr is missing from the list, use the tray item **Reset Accessibility
Grant…**, relaunch, and tick Correctr again.

## Requirements

- macOS 12+
- Rust stable (1.77+), Node 24 to match CI

## Develop

```bash
npm install
npm run tauri dev
```

## Build

```bash
npm install
npm run tauri build
```

Output: `src-tauri/target/release/bundle/macos/Correctr.app`

The bundle is signed ad-hoc (`signingIdentity: "-"` in `tauri.conf.json`). That matters:
an app whose bundle seal is invalid makes the *whole* Accessibility pane in System Settings
hang, and cargo's linker-only signature is not a valid bundle signature. Verify after
installing with `codesign -v --deep --strict /Applications/Correctr.app`.

Grant **Accessibility** on first launch (hotkey, ⌘C/⌘V synthesis and the selection anchor all
need it): System Settings → Privacy & Security → Accessibility. Because the signature is
ad-hoc, every rebuild changes the cdhash and macOS drops the grant — re-tick it after
installing a new build, or use a stable self-signed identity if you iterate a lot.

## Hotkey & flow

1. Select text anywhere, press `Ctrl+Cmd+C`
2. Correctr waits for the modifiers to be released, synthesizes ⌘C, reads the selection
3. The preview HUD appears next to the selection and streams the correction with a diff
4. `↵` replaces the selection (clipboard + synthesized ⌘V into the app you came from);
   `Esc`, any other key, or a click elsewhere dismisses without touching your text

Without the preview (`preview_before_replace: false`) the result goes straight to the
clipboard, and is pasted back when `auto_paste` is on.

## Adding a custom provider

Settings → Add custom provider: name, base URL (the part before `/chat/completions`),
API key, model. It appears in the tray status line immediately.

## Config

`~/Library/Application Support/Correctr/config.json` (0600) holds preferences only.
API keys are not in this file; they live in the login Keychain (see [SECURITY.md](SECURITY.md)).

```json
{
  "provider": "openai",
  "openai_model": "gpt-4o-mini",
  "temperature": null,
  "languages": ["French", "English", "Chinese", "Spanish"],
  "preview_before_replace": true,
  "auto_paste": true,
  "hotkey": "Ctrl+Cmd+C",
  "custom_providers": [],
  "skills": [],
  "api_keys": {}
}
```

A key saved in Settings takes priority over env vars (`OPENAI_API_KEY`, `GEMINI_API_KEY`
or `GOOGLE_API_KEY`, `ANTHROPIC_API_KEY`). Those variables are a fallback and are
never written to disk. Custom-provider keys are optional so a local server can run
without one.

## Architecture

```
src-tauri/src/
  lib.rs        — app shell, tray menu, global hotkey, paste-back, preview window, commands
  ax.rs         — Accessibility: where is the selection on screen (AXBoundsForRange)
  config.rs     — config schema, persistence (0600), skills
  secrets.rs    — which settings are written to disk; API keys stay out of the file
  keychain.rs   — macOS login Keychain (Security framework)
  providers.rs  — OpenAI / Anthropic / Gemini / Ollama wire clients (SSE streaming) + models
  engine.rs     — provider resolution, prompt templates
src/
  main.ts       — settings UI (vanilla TS + Vite), four panes
  preview.ts    — preview HUD: word diff, adaptive sizing, dismiss rules
  style.css     — settings + HUD styling
```

macOS notes worth knowing before changing the paste/HUD code:

- ⌘C/⌘V are posted as real key events from a **private** `CGEventSource` with the Command
  flag set explicitly; enigo's synthetic modifier press does not survive the trip.
- The HUD takes focus, so the frontmost app's bundle id is captured *before* it is shown
  (`lsappinfo`) and re-activated before pasting.
- The preview window is frameless, transparent, **shadowless** (a non-opaque NSWindow's
  shadow is drawn from a rectangular backing store and reads as an outline), and its blur is
  clipped with `clip-path: inset(0 round 12px)` because WKWebView does not round a
  backdrop-filter layer that also hosts children.

## License

[MIT](LICENSE) © 2026 Weiykong
