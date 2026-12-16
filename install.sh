#!/usr/bin/env bash
# auto-compress installer:  curl -fsSL https://raw.githubusercontent.com/Lynerrr/auto-compress/main/install.sh | bash
# uninstall:                curl -fsSL https://raw.githubusercontent.com/Lynerrr/auto-compress/main/install.sh | bash -s -- --uninstall
set -euo pipefail

REPO="Lynerrr/auto-compress"
BIN="$HOME/.local/bin/auto-compress"
CFG_DIR="$HOME/.config/auto-compress"
CFG="$CFG_DIR/config.json"
STATE="$HOME/.local/state/auto-compress"
UNIT="$HOME/.config/systemd/user/auto-compress.service"
PORT=8787

c() { printf '\033[%sm%s\033[0m' "$1" "$2"; }
say()  { echo "$(c '1;35' '::') $*"; }
ok()   { echo "  $(c 32 '✓') $*"; }
warn() { echo "  $(c 33 '!') $*"; }
die()  { echo "  $(c 31 '✗') $*" >&2; exit 1; }
# read from the terminal even when the script itself comes from `curl | bash`
ask() { local a=""; if (exec </dev/tty) 2>/dev/null; then read -r -p "  $1 " a </dev/tty || true; fi; echo "$a"; }
json_str() { local s=${1//\\/\\\\}; s=${s//\"/\\\"}; printf '"%s"' "$s"; }

distro_hint() {
  local id; id=$( . /etc/os-release 2>/dev/null; echo "${ID:-} ${ID_LIKE:-}" )
  case "$id" in
    *arch*)            echo "sudo pacman -S --needed $1" ;;
    *debian*|*ubuntu*) echo "sudo apt install $1" ;;
    *fedora*)          echo "sudo dnf install $1   (ffmpeg with SVT-AV1 needs RPM Fusion: https://rpmfusion.org)" ;;
    *suse*)            echo "sudo zypper install $1   (full ffmpeg is in Packman)" ;;
    *)                 echo "install '$1' with your package manager" ;;
  esac
}

if [[ "${1:-}" == "--uninstall" ]]; then
  say "Uninstalling auto-compress"
  systemctl --user disable --now auto-compress 2>/dev/null || true
  rm -f "$BIN" "$UNIT"; systemctl --user daemon-reload 2>/dev/null || true
  ok "service and binary removed"
  if [[ "$(ask 'Also delete settings and history? [y/N]')" =~ ^[Yy] ]]; then
    rm -rf "$CFG_DIR" "$STATE"; ok "settings removed"
  fi
  echo "  Already-compressed videos are kept, of course."
  exit 0
fi

echo
echo "$(c '1;35' '  AUTO-COMPRESS')  shrinks your gpu-screen-recorder replays in the background"
echo

# ---------- requirements ----------
say "Checking requirements"
[[ "$(uname -s)" == Linux ]] || die "Linux only"
command -v systemctl >/dev/null && systemctl --user show-environment >/dev/null 2>&1 \
  || die "needs systemd (user services) to run in the background"
ok "systemd user session"
for t in nice ionice chrt; do command -v $t >/dev/null || die "'$t' missing: $(distro_hint util-linux)"; done
command -v ffmpeg >/dev/null && command -v ffprobe >/dev/null || die "ffmpeg missing: $(distro_hint ffmpeg)"
ffv=$(ffmpeg -version | head -1 | sed -E 's/^ffmpeg version n?([0-9]+).*/\1/')
# git builds report a date/hash instead of a number; assume those are new enough
if [[ "$ffv" =~ ^[0-9]+$ ]] && (( ffv < 5 )); then
  die "ffmpeg $ffv is too old, need 5.1+ (Ubuntu 22.04 ships 4.4: use a newer release or a static ffmpeg build)"
fi
ok "ffmpeg $(ffmpeg -version | head -1 | awk '{print $3}')"
encs=$(ffmpeg -hide_banner -encoders 2>/dev/null)
encoder=libsvtav1
if grep -q libsvtav1 <<<"$encs"; then ok "SVT-AV1 encoder"
elif grep -q libx265 <<<"$encs"; then encoder=libx265; warn "no SVT-AV1 in your ffmpeg, using x265 (HEVC) instead. Files will be ~30% bigger"
else die "your ffmpeg has neither libsvtav1 nor libx265: $(distro_hint ffmpeg)"; fi
command -v curl >/dev/null || die "curl missing: $(distro_hint curl)"

# ---------- binary ----------
[[ -x "$BIN" ]] && say "Updating the installed binary" || say "Installing binary"
mkdir -p "$(dirname "$BIN")"
if [[ "$(uname -m)" == x86_64 ]]; then
  tmp=$(mktemp)
  curl -fL --progress-bar -o "$tmp" "https://github.com/$REPO/releases/latest/download/auto-compress-x86_64-linux" \
    || die "download failed"
  chmod +x "$tmp"; mv "$tmp" "$BIN"
else
  command -v cargo >/dev/null || die "no prebuilt binary for $(uname -m); install Rust (https://rustup.rs) and rerun"
  cargo install --locked --git "https://github.com/$REPO" --root "$HOME/.local"
fi
ok "$BIN"

# ---------- settings ----------
if [[ -f "$CFG" ]]; then
  say "Keeping your existing settings ($CFG)"
else
  say "Where do your replays get saved?"
  found=()
  add() { local d=${1%/}; [[ -d "$d" ]] || return 0; for f in "${found[@]:-}"; do [[ "$f" == "$d" ]] && return 0; done; found+=("$d"); }
  # gpu-screen-recorder-ui settings: the "replay" section's save_directory
  gsr="$HOME/.config/gpu-screen-recorder/config_ui"
  if [[ -f "$gsr" ]]; then
    d=$(awk '/"replay"[[:space:]]*:/{r=1} r && /"save_directory"/{print; exit}' "$gsr" | sed -E 's/.*"save_directory"[[:space:]]*:[[:space:]]*"(.*)".*/\1/; s#\\/#/#g')
    [[ -n "$d" ]] && add "$d"
  fi
  # a running gpu-screen-recorder: its -o / -ro folders
  while read -r line; do
    set -- $line
    while (($#)); do [[ "$1" == -o || "$1" == -ro ]] && { add "${2:-}"; shift; }; shift; done
  done < <(pgrep -a gpu-screen-reco 2>/dev/null | cut -d' ' -f2- || true)
  ((${#found[@]})) || add "$HOME/Videos"
  echo "  Found: $(c 36 "$(IFS=';'; echo "${found[*]:-none}")")"
  ans=$(ask "Press Enter to use these, or type folders separated by ';':")
  dirs=()
  if [[ -z "$ans" ]]; then dirs=("${found[@]}")
  else IFS=';' read -ra parts <<<"$ans"; for p in "${parts[@]}"; do p=$(echo "$p" | sed 's/^ *//; s/ *$//'); p=${p/#\~/$HOME}; [[ -n "$p" ]] && dirs+=("${p%/}"); done; fi
  ((${#dirs[@]})) || die "no folders given"
  for d in "${dirs[@]}"; do [[ -d "$d" ]] && ok "$d" || warn "$d doesn't exist (yet)"; done

  prefix=$(ask "Only touch files starting with [Replay_] (* = every .mp4):"); prefix=${prefix:-Replay_}
  recursive=false
  [[ "$(ask 'Also look inside subfolders (e.g. one folder per game)? [y/N]')" =~ ^[Yy] ]] && recursive=true

  echo
  [[ $prefix == '*' ]] && what='ALL *.mp4' || what="${prefix}*.mp4"
  echo "  It compresses $(c 36 "$what") files and $(c 1 'replaces the originals') once the copy is verified."
  start=false
  [[ "$(ask 'Start compressing right away? (otherwise press START in the web UI) [y/N]')" =~ ^[Yy] ]] && start=true

  dj=$(for d in "${dirs[@]}"; do json_str "$d"; echo -n ,; done); dj=${dj%,}
  if [[ $encoder == libx265 ]]; then q='"quality": 24, "preset": "medium",'; else q=''; fi
  mkdir -p "$CFG_DIR"
  cat >"$CFG" <<EOF
{ "dirs": [$dj], "prefix": $(json_str "$prefix"), "recursive": $recursive, "encoder": "$encoder", $q "paused": $([[ $start == true ]] && echo false || echo true), "port": $PORT }
EOF
  ok "settings saved (everything else is editable in the web UI)"
fi

# ---------- service ----------
say "Setting up the background service"
mkdir -p "$(dirname "$UNIT")"
cat >"$UNIT" <<'EOF'
[Unit]
Description=auto-compress: shrink gpu-screen-recorder replays in the background

[Service]
ExecStart=%h/.local/bin/auto-compress
Restart=on-failure
Nice=10

[Install]
WantedBy=default.target
EOF
systemctl --user daemon-reload
systemctl --user enable auto-compress >/dev/null 2>&1
systemctl --user restart auto-compress
sleep 2
systemctl --user is-active --quiet auto-compress || die "service failed to start: journalctl --user -u auto-compress"
ok "running, starts automatically when you log in"

port=$(sed -nE 's/.*"port"[[:space:]]*:[[:space:]]*([0-9]+).*/\1/p' "$CFG" | head -1)
echo
echo "  $(c '1;35' "Open http://127.0.0.1:${port:-$PORT}") to watch it work and change settings."
echo
