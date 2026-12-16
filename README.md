# auto-compress

Shrinks your [gpu-screen-recorder](https://git.dec05eba.com/gpu-screen-recorder/about/) replays in the background, so they stop eating your disk.

- Re-encodes `Replay_*.mp4` to **AV1** (SVT-AV1, CRF 38): roughly **3–4× smaller**, VMAF ~95, which looks basically the same.
- Only works when your PC is free. It freezes mid-file while a **game** is running (any Steam game is detected automatically) or when CPU/GPU use is high, and continues once things calm down.
- Runs at the lowest possible priority (nice 19, idle CPU + IO scheduling), so it doesn't steal frames.
- The original is replaced **only after** the new file is checked (same length, actually smaller). Same file name, same date.
- Retro web UI at **http://127.0.0.1:8787**: progress, ETA, space saved, log, all settings, and a color picker.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/Lynerrr/auto-compress/main/install.sh | bash
```

The installer checks for ffmpeg, detects your replay folders from gpu-screen-recorder's settings (you can change them), installs a static binary to `~/.local/bin` and a systemd user service that starts when you log in.

It starts **paused** unless you said otherwise. Open the UI, check the settings, and press **START**.

**Needs:** x86_64 Linux with systemd, and ffmpeg 5.1+ (ideally with SVT-AV1; x265 is used as a fallback).

### Windows

In PowerShell:

```powershell
irm https://raw.githubusercontent.com/Lynerrr/auto-compress/main/install.ps1 | iex
```

If ffmpeg is missing, the installer gets it with winget (`Gyan.FFmpeg`). It finds your OBS recording folders, puts the program in `%LOCALAPPDATA%\auto-compress` and starts it on login (no window, so use the web UI). The default prefix is `Replay`, which matches OBS replay buffer files; `*` means every `.mp4`. On Windows, a game counts as running when Steam says one is running, or when any app is fullscreen in the foreground (a fullscreen video too: press **[ not demanding, ignore it ]** for your browser if that bothers you). Anything else is covered by the GPU limit (3D load, as Task Manager shows it). Only the CPU encoders (SVT-AV1, x265) are offered.

To update, run the same install command again: it keeps your settings.

Uninstall: `$env:AC_UNINSTALL=1; irm https://raw.githubusercontent.com/Lynerrr/auto-compress/main/install.ps1 | iex`

## Use

| Status | Meaning |
|---|---|
| ENCODING | compressing right now |
| THROTTLED | frozen mid-file because a game is running or the PC is busy, resumes by itself |
| WAITING | the PC is busy, so the next file hasn't started yet |
| PAUSED | you pressed PAUSE |
| IDLE | nothing left to do; new replays get picked up ~2 min after they're saved |

If a game that barely uses your PC (an idle game, say) keeps it paused, click **[ not demanding, ignore it ]** under GAME.

```sh
systemctl --user status auto-compress     # is it running
journalctl --user -u auto-compress -f      # logs
systemctl --user restart auto-compress     # restart
```

**From your phone:** set `"bind": "0.0.0.0"` in the config and restart. A random `token` is generated and the full link (`http://<ip>:8787/?token=…`) is printed in the journal; open it once and a cookie keeps you logged in. Reach the PC through a VPN (ZeroTier/Tailscale) or a tunnel rather than opening the port to the internet. Behind a tunnel that talks to 127.0.0.1, set `token` yourself.

Settings: `~/.config/auto-compress/config.json` · history: `~/.local/state/auto-compress/history.json`

## Uninstall

```sh
curl -fsSL https://raw.githubusercontent.com/Lynerrr/auto-compress/main/install.sh | bash -s -- --uninstall
```

## Build from source

```sh
cargo build --release
```
