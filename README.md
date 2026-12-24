# Flow

Push-to-talk dictation for Windows and Linux. Hold a key, speak, release, and the text is typed at the cursor in whatever app has focus.

Flow is free and open source (MIT). Speech recognition runs on your own machine by default, and you can switch to a cloud model with your own API key. There is no account, no telemetry and no Flow server.

Since 0.2.0, Flow is a native Rust app ([flow-rs/](flow-rs/)). It looks and works the same as the 0.1.0 Electron app, which stays in the repository root, but idles in one process at about 9 MB of private memory instead of six processes and 159 MB, and installs in 77 MB instead of 415 MB. [flow-rs/README.md](flow-rs/README.md) has the measurements.

## Status

Version 0.3.0, pre-release.

- Windows 11 and Linux, x64 only. The Linux version is new; see [Linux](#linux) for what differs. macOS is planned after the Windows 1.0.
- English only.
- The installer is not code-signed yet, so Windows SmartScreen warns before running it (see [Install](#install)).
- Performance targets in [SPEC.md](SPEC.md) are design goals. The few figures measured so far are under [Models](#models).

## Install

For Linux, see the [Linux installation instructions](#linux). On Windows, follow these steps.

1. Download `Flow-Setup-<version>.exe` from the [latest release](https://github.com/AshtonLong/flow/releases/latest).
2. Run it. If Windows SmartScreen says "Windows protected your PC", click **More info**, then **Run anyway**.
3. Choose a folder (the default is `%LOCALAPPDATA%\Programs\Flow`) and click **Install**. No administrator rights are needed.
4. Leave **Start Flow** ticked and click **Finish**. Flow starts in the system tray. On first run it asks for a microphone, a hotkey and a model.

The installer contains no speech model. The default model (475 MB) downloads on first run. Updates arrive through the app from GitHub Releases.

**Upgrading on Windows.** Accept the update when Flow offers it or run the latest installer. It replaces the previous version in place, including the 0.1.0 Electron app. Your settings, API keys, history and downloaded models stay in their existing folders.

To uninstall, use **Settings > Apps > Installed apps > Flow**. Your settings and models stay in `%APPDATA%\Flow` and `%LOCALAPPDATA%\Flow`; delete those folders to remove them too.

## Linux

Linux packages start with 0.3.0. Flow works on X11 and on Wayland (through XWayland for the overlay and the clipboard).

1. Download `flow-<version>-linux-x86_64.tar.gz` from the [latest release](https://github.com/AshtonLong/flow/releases/latest), or [build it](#development).
2. Unpack it and run `./install.sh`. It installs for your user only, in `~/.local/lib/flow`, and needs no root.
3. Grant the two permissions below, then restart the computer.
4. Start **Flow** from the applications menu.

**Permissions.** Linux has no common way for an app to see a held key or press Ctrl+V in another window, so Flow reads the keyboard from `/dev/input` and types through `/dev/uinput`. Both are closed by default; `install.sh` prints the commands for what is missing:

```sh
sudo usermod -aG input $USER                                                  # hotkeys
sudo install -m 644 ~/.local/lib/flow/70-flow-uinput.rules /etc/udev/rules.d/ # pasting and typing
```

The `input` group lets every program you run read the keyboard. Flow compares key presses with your hotkeys and discards them without storing or logging them. Without keyboard access, hotkeys do nothing. Without access to `/dev/uinput`, Flow copies transcripts to the clipboard for manual pasting.

Flow stops listening for hotkeys and cancels pending input when logind or the desktop screen saver reports a locked session. If your screen locker sends neither notification, hotkeys can still work on the lock screen. Quit Flow before locking on those systems.

**Tray icon.** GNOME shows tray icons only with the [AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/). Without it, start Flow again to open its settings.

**What differs from Windows**

- The Windows key is shown as `Super`. `config.toml` still says `Win`, so the same file works on both; `Super` is accepted too.
- On Wayland, apps cannot see which window has focus, so per-app profiles do not apply. On X11 they do.
- Pasting restores text and HTML to the clipboard afterwards. An image or files you had copied are replaced by the transcript.
- `Ctrl+V` does not paste in most terminals. Set `insert.paste_shortcut = "Ctrl+Shift+V"` or `insert.method = "type"` if you dictate into one.
- API keys are encrypted with a key kept in the desktop keyring (GNOME Keyring, KWallet), so one must be running to save them.
- Flow says when an update is out but does not install it. Download the new version and run its `install.sh`.

`~/.local/lib/flow/install.sh --uninstall` removes Flow and keeps your settings and models.

| Data                                     | Location                      |
| ---------------------------------------- | ----------------------------- |
| Settings, API keys, history, logs        | `~/.config/flow`              |
| Models, optional GPU pack (`gpu-pack`)   | `~/.local/share/flow`         |

## Hotkeys

| Action          | Default               | Behaviour                                  |
| --------------- | --------------------- | ------------------------------------------ |
| Hold to talk    | Hold `Ctrl+Win`       | Records while held, transcribes on release |
| Hands-free lock | Double-tap `Ctrl+Win` | Keeps recording until the next tap         |
| Toggle          | `Ctrl+Win+Space`      | Press once to start, again to stop         |
| Cancel          | `Esc` while recording | Discards the recording, types nothing      |
| Paste last      | `Alt+Shift+V`         | Re-inserts the previous transcript         |
| Reflow          | `Alt+Win`             | Off by default; see [Reflow](#reflow)      |

A binding can be a key, a combination, a lone modifier (for example `RCtrl`) or a mouse button (`Mouse3` to `Mouse5`).

## Reflow

Reflow writes with the coding agent you already have. It is off until you turn it on under **Reflow** in the settings.

- **Hold** `Alt+Win` (`Alt+Super` on Linux), say what you want, such as "tell Sam I'm running late", and let go. The agent writes it and Flow types it at the cursor. With text highlighted, say how to change it.
- **Tap** it to speak without holding. Flow stops listening two seconds after you stop talking, or when you tap again.
- **Say nothing**, and the agent continues what you are writing, or rewords the highlighted text. This shows in the overlay first: press the shortcut again to insert it.

`Esc`, or typing on, cancels at any point. The overlay is blue while Reflow is at work.

Turn **Say what you want** off to skip the recording: one press asks for a suggestion and the next inserts it. In terminals (`insert.paste_shortcut = "Ctrl+Shift+V"`), text of several lines is always shown before it is inserted.

| Agent                | Uses                                                                       |
| -------------------- | -------------------------------------------------------------------------- |
| Codex                | Your ChatGPT plan                                                          |
| Claude Code          | Your Claude plan                                                           |
| OpenCode             | Any provider you connected to it                                           |
| Antigravity (`agy`)  | Your Google account                                                        |
| Local model          | Ollama, LM Studio or any server with the OpenAI chat completions API       |

Except for the local model, install the agent's command-line program and sign in to it first. Flow runs that program and never sees your login. Each request counts towards your plan's limits, and the provider's terms apply.

**Web search.** Turn on **Web search** in the Reflow settings to let the agent look things up when it needs to, or when you say something like "fact check this". It is off by default and adds a few seconds when used. It works with Codex, Claude Code and OpenCode, which can be allowed to search and nothing else. OpenCode uses the search provider picked in it, or any of its free ones if you have not picked one.

**How it reads your text.** Flow presses the keys you would: `Ctrl+Insert` to copy what is highlighted, and with nothing highlighted `Ctrl+Shift+Home` first, to copy what is before the cursor. Your clipboard is put back afterwards.

- A clipboard manager may keep a copy of what was read.
- In LibreOffice Writer, writing at the cursor works only with the cursor at the end of the document. Elsewhere it reports that it could not read the text and leaves the cursor at the end. Changing highlighted text works anywhere.
- With `insert.paste_shortcut = "Ctrl+Shift+V"`, the setting for terminals, only highlighted text is read.

## Models

The catalog lives in [resources/catalog.json](resources/catalog.json). Prices and benchmark figures are as of 2026-10-03.

### Local (free, offline)

Model files download to `%LOCALAPPDATA%\Flow\models`. Downloads resume if interrupted and are verified by SHA-256.

| Model                          | Download | Runs on | Average WER | Licence    |
| ------------------------------ | -------- | ------- | ----------- | ---------- |
| Parakeet TDT 0.6B v2 (default) | 475 MB   | CPU     | 6.05%       | CC-BY-4.0  |
| Whisper large-v3-turbo         | 1.6 GB   | GPU     | 7.75%       | MIT        |
| Whisper Small                  | 493 MB   | GPU     |             | MIT        |
| Moonshine v2 Medium            | 296 MB   | CPU     |             | MIT        |
| Moonshine v2 Tiny              | 50 MB    | CPU     |             | MIT        |
| IBM Granite Speech 4.1 2B      | 1.6 GB   | GPU     | 5.33%       | Apache-2.0 |
| Cohere Transcribe              | 1.6 GB   | GPU     | 5.42%       | Apache-2.0 |
| NVIDIA Canary-Qwen 2.5B        | 1.7 GB   | GPU     | 5.63%       | CC-BY-4.0  |

WER is the average word error rate on the Open ASR Leaderboard; lower is better.

`model.device = "auto"` uses a discrete GPU when one is present and the CPU otherwise. GPUs run through Vulkan, which ships in the installer. The speech engine publishes no prebuilt CUDA library for Windows yet; if you build one, put `transcribe.dll` and the CUDA runtime in `%LOCALAPPDATA%\Flow\gpu-pack` and Flow loads it instead.

Measured on the development machine (Ryzen 5 5600X, GTX 1070 Ti) with a 10 to 11 second clip and the model already loaded: Parakeet takes about 720 ms on the CPU and 220 ms on the GPU; the three 2B models take 600 to 840 ms on the GPU and 4.5 to 5.3 s on the CPU.

You can also register your own GGUF file:

```toml
[[local_models]]
id = "my-model"
path = "D:\\models\\my-model.gguf"
```

### Cloud (your own API key)

You pay the provider directly at its list price. Flow adds no markup and audio goes straight from your machine to the provider.

| Model                                      | Price per hour of audio |
| ------------------------------------------ | ----------------------- |
| Groq: Whisper large-v3-turbo (recommended) | $0.04                   |
| Groq: Whisper large-v3                     | $0.111                  |
| Mistral: Voxtral Mini Transcribe 2         | $0.18                   |
| OpenAI: gpt-4o-mini-transcribe             | $0.18                   |
| ElevenLabs: Scribe v2                      | $0.22                   |
| Deepgram: Nova-3                           | $0.26                   |
| OpenAI: gpt-transcribe                     | $0.27                   |
| OpenAI: gpt-4o-transcribe                  | $0.36                   |

Groq bills a minimum of 10 seconds per request. Any server that implements the OpenAI transcription API can be added as a custom endpoint; see [docs/configuration.md](docs/configuration.md#providersid).

If a cloud request fails or the machine is offline, Flow falls back to the installed local model and says so in the overlay.

### Text cleanup

Local rules (dictionary, snippets, spoken formatting, filler removal) always run and need no network. An optional language-model pass is off by default; it uses a cleanup model from the catalog (Groq gpt-oss-20b is the recommended one) or a local Ollama or LM Studio endpoint.

## Privacy

- No account, no telemetry, no analytics.
- Audio is held in memory and never written to disk. With a local model it never leaves the machine.
- With a cloud model, audio goes directly to the provider you chose. The overlay shows a cloud icon whenever that happens.
- API keys are encrypted (with Windows DPAPI, or a key in the desktop keyring on Linux) and never written to the config file or logs.
- Transcript history is off by default and stored locally when on.
- Reflow is off by default. When on, each press of its shortcut sends the highlighted text, or up to 6,000 characters before the cursor, to the agent you chose. With a model on your own machine it stays there. The agent runs in an empty folder with its tools turned off. With web search on, it may also send searches, which can include words from your text, to its search service. OpenCode keeps each request as an archived session in its own data.
- The only outbound traffic is model downloads, the catalog refresh, update checks, calls to providers you have configured and, if you use it, the Reflow agent.

## Configuration

Every setting lives in one file, `%APPDATA%\Flow\config.toml` (`~/.config/flow/config.toml` on Linux). The settings window reads and writes that same file, and edits made in a text editor apply within a second. Every option has a default, so an empty file is valid.

```toml
version = 1

[hotkeys]
hold_to_talk = "Ctrl+Win"

[model]
active = "parakeet-tdt-0.6b-v2"
fallback = "parakeet-tdt-0.6b-v2"   # used when a cloud model fails
keep_loaded_minutes = 10            # 0 = unload at once, -1 = never unload

[providers.groq]
api_key = "secret:groq"             # a reference; the key itself is stored encrypted

[cleanup]
llm_enabled = false

[[dictionary]]
heard = ["tory", "towery"]
write = "Tauri"

[[profiles]]
name = "Terminals"
match_process = ["WindowsTerminal.exe"]
insert.paste_shortcut = "Ctrl+Shift+V"
```

The full reference is in [docs/configuration.md](docs/configuration.md).

| Data                     | Location                     |
| ------------------------ | ---------------------------- |
| Settings                 | `%APPDATA%\Flow\config.toml` |
| API keys (encrypted)     | `%APPDATA%\Flow\secrets.bin` |
| History (off by default) | `%APPDATA%\Flow\history.db`  |
| Logs                     | `%APPDATA%\Flow\logs`        |
| Models                   | `%LOCALAPPDATA%\Flow\models` |

## Development

The app is in [flow-rs/](flow-rs/), a Rust workspace. It needs Windows 11 or Linux, x64, and stable Rust. NSIS 3 is needed only to build the Windows installer.

```sh
cd flow-rs
cargo run -p flow --bin Flow                        # run the app
cargo test --workspace                              # unit tests
cargo clippy --workspace --all-targets -- -D warnings
pwsh scripts/package.ps1                            # build the installer into dist/ (does not publish)
```

On Linux, install the ALSA and OpenSSL headers first, and use the shell scripts:

```sh
sudo apt install build-essential pkg-config libasound2-dev libssl-dev   # Debian, Ubuntu
sudo dnf install gcc pkgconf alsa-lib-devel openssl-devel               # Fedora
scripts/stage-engine.sh target/debug                # once: the prebuilt speech engine
scripts/package.sh                                  # dist/flow-<version>-linux-x86_64.tar.gz
```

[flow-rs/README.md](flow-rs/README.md) covers the crate layout, the end-to-end tests and the installer test. Product behaviour is specified in [SPEC.md](SPEC.md).

### The Electron app

The 0.1.0 Electron app is still in the repository root (`src/`), and the Rust app's look and behaviour are checked against it. It needs Node.js 22 or newer and pnpm:

```sh
pnpm install
pnpm dev        # run with hot reload
pnpm test       # unit tests (Vitest)
pnpm test:e2e   # end-to-end tests against the built app (run pnpm build first)
pnpm build      # type-check and bundle into out/
```

Its process model and IPC are described in [ARCHITECTURE.md](ARCHITECTURE.md).

### Releasing

Bump `version` in `flow-rs/Cargo.toml`, then push a matching tag. Pushing a tag `vX.Y.Z` that matches the version in `flow-rs/Cargo.toml` runs [.github/workflows/release.yml](.github/workflows/release.yml). It tests the app, builds the installer and `latest.yml`, installs and uninstalls a test copy, and then publishes the GitHub Release. Installed copies, Electron or Rust, update from the latest release. The installer is unsigned. A second job then builds the Linux package and adds it to the same release; if it fails, the Windows release is unaffected.

### Signing the catalog

The app refreshes its model catalog from `resources/catalog.json` on the `main` branch, and accepts it only with a valid Ed25519 signature in `resources/catalog.json.sig`. The public key is embedded in [flow-rs/crates/core/src/catalog/verify.rs](flow-rs/crates/core/src/catalog/verify.rs). The private key is kept outside the repository and must never be committed.

After any change to `resources/catalog.json`:

```sh
node scripts/sign-catalog.mjs
```

This reads the private key from the path in `FLOW_CATALOG_KEY`, or `%USERPROFILE%\.flow\catalog-signing-key.pem`, and rewrites `catalog.json.sig`. Commit both files together. A unit test fails if they do not match.

- The signature covers the exact bytes of the file, with LF line endings. Format the file with Prettier before signing, not after.
- Raise `asOf` when you change the catalog. The app ignores a catalog older than the one it already has.
- `node scripts/sign-catalog.mjs --generate` creates a new key pair and prints the public key. Replacing the key means updating `CATALOG_PUBLIC_KEY` and shipping an app update; older installs keep using their bundled or cached catalog.

## Third-party licences

Flow is MIT-licensed; see [LICENSE](LICENSE). It builds on:

| Component                                                          | Licence           | Notes                                                              |
| ------------------------------------------------------------------ | ----------------- | ------------------------------------------------------------------ |
| [transcribe.cpp](https://github.com/handy-computer/transcribe.cpp) | MIT               | Local speech engine, from the Handy project                        |
| [Silero VAD](https://github.com/snakers4/silero-vad)               | MIT               | Voice activity detection; weights from `resources/silero_vad.onnx` |
| [egui](https://github.com/emilk/egui)                              | MIT or Apache-2.0 | Settings window; a patched epaint is in `flow-rs/vendor/epaint`    |
| [tiny-skia](https://github.com/linebender/tiny-skia)               | BSD-3-Clause      | Draws the recording overlay                                        |
| [winit](https://github.com/rust-windowing/winit)                   | Apache-2.0        | Settings window                                                    |
| [windows-rs](https://github.com/microsoft/windows-rs)              | MIT or Apache-2.0 | Win32 calls, key and mouse hook                                    |
| [evdev](https://github.com/emberian/evdev)                         | MIT or Apache-2.0 | Linux: hotkeys and simulated keys                                  |
| [x11rb](https://github.com/psychon/x11rb)                          | MIT or Apache-2.0 | Linux: the overlay window                                          |
| [ksni](https://github.com/iovxw/ksni)                              | Unlicense         | Linux: tray icon                                                   |
| [cpal](https://github.com/RustAudio/cpal)                          | Apache-2.0        | Microphone capture                                                 |
| [nnnoiseless](https://github.com/jneem/nnnoiseless)                | BSD-3-Clause      | Noise suppression                                                  |
| [rusqlite](https://github.com/rusqlite/rusqlite)                   | MIT               | History store (bundles SQLite, public domain)                      |
| [Tokio](https://tokio.rs/)                                         | MIT               | Async runtime                                                      |
| [Lucide](https://lucide.dev/)                                      | ISC               | Icons                                                              |
| [Recursive](https://www.recursive.design/)                         | OFL-1.1           | Typeface for the settings window and the overlay                   |

The 0.1.0 Electron app also uses Electron, ONNX Runtime, uiohook-napi, koffi and better-sqlite3 (all MIT).

Speech models are downloaded separately and keep their own licences, shown in the catalog:

- **Parakeet TDT 0.6B v2** by NVIDIA, licensed under [CC-BY-4.0](https://creativecommons.org/licenses/by/4.0/). Source: [nvidia/parakeet-tdt-0.6b-v2](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v2). Flow uses the GGUF conversion published by [handy-computer](https://huggingface.co/handy-computer).
- **Canary-Qwen 2.5B** by NVIDIA, CC-BY-4.0. Source: [nvidia/canary-qwen-2.5b](https://huggingface.co/nvidia/canary-qwen-2.5b).
- **Whisper** by OpenAI, MIT. **Moonshine** by Useful Sensors, MIT.
- **Granite Speech 4.1 2B** by IBM and **Cohere Transcribe** by Cohere, Apache-2.0.
