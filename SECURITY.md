# Security

## API keys

Correctr talks to OpenAI, Gemini, Anthropic, and OpenAI-compatible endpoints
with keys you provide. Those secrets are stored in the **macOS login Keychain**,
service name `app.correctr`:

| Account | What it is |
| --- | --- |
| `provider:openai` | OpenAI key |
| `provider:gemini` | Gemini key |
| `provider:anthropic` | Anthropic key |
| `custom:<id>` | A custom provider's key |

`~/Library/Application Support/Correctr/config.json` holds the rest of the
settings (provider, models, languages, skills, hotkey) and is written with
mode `0600`. It is not a secret store. On launch, a key still present in an
older `config.json` is copied into the Keychain and removed from the file.
If the Keychain write fails, the file is left unchanged so the key is not
lost, and Correctr reports that.

The settings window still shows a key so you can replace it. That value stays
in the app's memory for the session. It is not written back to `config.json`.

Environment variables are a fallback when no Keychain item is set, and they
are never copied to disk:

- `OPENAI_API_KEY`
- `GEMINI_API_KEY` or `GOOGLE_API_KEY`
- `ANTHROPIC_API_KEY`

A key saved in Settings takes priority over the environment variable.

The app is ad-hoc signed, so the Keychain may ask for permission again after
an update (the code signature changed). Denying that prompt leaves the key
unavailable until you allow it, but does not delete it. Uninstalling the app
does not delete Keychain items; remove them in Keychain Access if you want them
gone.

Do not paste API keys into issues, pull requests, screenshots, or logs.

## Reporting a vulnerability

Report security issues privately through
[GitHub Security Advisories](https://github.com/weiykong/correctr/security/advisories/new).

Please do not open a public issue for a vulnerability, and do not include a
live API key in the report. A description of the affected version and the
impact is enough.

## Supported versions

| Version | Supported |
| --- | --- |
| 0.1.x | Yes, once tagged |

There are no older releases. The app is not notarized and has no auto-update
channel; install updates from GitHub Releases or the Homebrew cask.
