#!/usr/bin/env bash
# VZT Flow macOS installer.
#
#   curl -fsSL https://raw.githubusercontent.com/vonzelle-vzt/vzt-flow/main/scripts/install.sh | bash
#
# Downloads the latest GitHub Release (.dmg + CLI tarball), installs
# "VZT Flow.app" to /Applications, the `flow` CLI to a PATH dir, and the
# MCP server to ~/.vzt-flow/mcp (registering it with `claude mcp add` when
# the `claude` CLI is present). node (>=18) is required only for the MCP
# server — `flow` itself is a standalone Rust binary. If node is missing or
# too old, the app + CLI install still completes; MCP registration is
# skipped with an actionable warning instead of silently failing at runtime.
# Model downloads (see INSTALL_MODELS below) are preceded by a disk-space
# check against $HOME's filesystem so a full disk fails fast and clearly
# rather than leaving a half-extracted staging directory.
#
# The repo is public, so no authentication is needed for the default path.
#
# Env flags:
#   INSTALL_YES=1     never prompt (assume yes to overwrite prompts)
#   NO_LAUNCH=1       skip `open -a "VZT Flow"` at the end
#   GITHUB_TOKEN      optional; only needed as a fallback if `gh` isn't
#                     installed and unauthenticated GitHub API requests are
#                     rate-limited (60/hr per IP), or for a private fork
#   INSTALL_MODELS    opt-in, non-interactive model download so the one-liner
#                     leaves a working, transcription-capable install.
#                     One of: asr (default — fetches parakeet-v3 only, so ASR
#                     works immediately), all (parakeet-v3 then cleanup),
#                     none (skip both, run `flow models download` yourself
#                     later — this is what agent-driven installs pass
#                     explicitly, since a 456MB fetch can exceed an agent
#                     shell tool's timeout; see AGENT-INSTALL.md).
#                     parakeet-v3 is ~456MB download (~640MB on disk);
#                     cleanup is ~1.1GB. Both land in
#                     ~/.config/vzt-flow/models/. A failed download warns
#                     and does not abort an otherwise-successful install.
set -euo pipefail

REPO="vonzelle-vzt/vzt-flow"
APP_NAME="VZT Flow.app"
INSTALL_YES="${INSTALL_YES:-0}"
NO_LAUNCH="${NO_LAUNCH:-0}"
NO_APP="${NO_APP:-0}"
INSTALL_MODELS="${INSTALL_MODELS:-asr}"

log() { printf '==> %s\n' "$1"; }
warn() { printf 'warning: %s\n' "$1" >&2; }
die() { printf 'error: %s\n' "$1" >&2; exit 1; }

# Validate early (before any download/install work starts) so a typo fails
# fast instead of 5 minutes into the install.
case "$INSTALL_MODELS" in
  none|asr|all) ;;
  *) die "invalid INSTALL_MODELS='$INSTALL_MODELS' (valid values: none, asr, all)" ;;
esac

# --- platform check -----------------------------------------------------

OS_KIND="$(uname -s)"
ARCH="$(uname -m)"

case "$OS_KIND" in
  Darwin)
    case "$ARCH" in
      arm64)
        DMG_PATTERN="*aarch64*.dmg"
        CLI_PATTERN="vzt-flow-cli-macos-aarch64.tar.gz"
        ;;
      x86_64)
        # Intel Mac: CPU-only inference (no Metal/CoreML) — see the README
        # hardware compat matrix. Built and packaged in CI, cross-compiled from
        # an arm64 runner; not verified on real Intel hardware.
        warn "Intel Mac detected — CPU-only inference (no Metal/CoreML), slower than Apple Silicon. See README for details."
        # Tauri names the x86_64 dmg with "x64", not "x86_64" (see
        # tauri-bundler's dmg/mod.rs: Arch::X86_64 => "x64") — e.g.
        # "VZT Flow_0.1.0_x64.dmg". The CLI tarball name is ours, not Tauri's.
        DMG_PATTERN="*_x64.dmg"
        CLI_PATTERN="vzt-flow-cli-macos-x86_64.tar.gz"
        ;;
      *)
        die "unsupported macOS architecture: $ARCH (VZT Flow ships arm64 and x86_64 builds only)"
        ;;
    esac
    ;;
  Linux)
    # Linux x86_64 only. Built and tested in CI but never run on real Linux
    # hardware — see the README hardware compat matrix and docs/USAGE-Linux.md
    # (X11 full, Wayland degraded). Install path handled by install_linux()
    # below, which exits before the macOS dmg/hdiutil code.
    case "$ARCH" in
      x86_64)
        CLI_PATTERN="vzt-flow-cli-linux-x86_64.tar.gz"
        ;;
      *)
        die "unsupported Linux architecture: $ARCH (VZT Flow ships an x86_64 Linux build only)"
        ;;
    esac
    ;;
  *)
    die "unsupported OS: $OS_KIND (macOS and Linux x86_64 only; Windows: scripts/install.ps1)"
    ;;
esac

WORKDIR="$(mktemp -d)"
cleanup() { rm -rf "$WORKDIR"; }
trap cleanup EXIT

# --- download helpers -----------------------------------------------------
# Two download paths: `gh release download` (no auth needed for this public
# repo — works out of the box whether or not you've run `gh auth login`),
# or plain curl against the GitHub REST API, authenticated with
# GITHUB_TOKEN if set, otherwise falling back to an unauthenticated request
# (fine for occasional installs; GitHub rate-limits unauthenticated API
# calls to 60/hr per IP, which GITHUB_TOKEN lifts). Both branches leave
# files in $WORKDIR.

HAVE_GH=0
if command -v gh >/dev/null 2>&1; then
  HAVE_GH=1
fi

# --- node preflight (needed for MCP registration only) ---------------------
# `flow` itself is a standalone Rust binary and needs no node. The MCP server
# does: it's a compiled Node/TypeScript stdio server (mcp/dist/index.js),
# registered via `claude mcp add -- node <entry>`. mcp/package.json has no
# `engines` field of its own, but its @modelcontextprotocol/sdk dependency
# declares `"engines": {"node": ">=18"}` (checked directly against the
# installed package.json) — CI builds/tests against node 24. If node is
# missing, the app + CLI install is still fully useful (dictation doesn't
# need node); we skip MCP registration with an actionable warning rather
# than writing a registration that fails with an opaque spawn error later.
NODE_MIN_MAJOR=18
HAVE_NODE=0
MCP_STATUS="MCP server: skipped — node not found (need node >=${NODE_MIN_MAJOR}); install node then run: claude mcp add vzt-flow --scope user -- node \"\$HOME/.vzt-flow/mcp/index.js\""
if command -v node >/dev/null 2>&1; then
  HAVE_NODE=1
  NODE_MAJOR="$(node -e 'process.stdout.write(String(process.versions.node.split(".")[0]))' 2>/dev/null || printf '0')"
  if [ -n "$NODE_MAJOR" ] && [ "$NODE_MAJOR" -lt "$NODE_MIN_MAJOR" ] 2>/dev/null; then
    warn "node $(node -v 2>/dev/null) found, but the MCP server's @modelcontextprotocol/sdk dependency requires node >=${NODE_MIN_MAJOR} — MCP tools may fail at runtime. Upgrade node (https://nodejs.org), then run: claude mcp add vzt-flow --scope user -- node \"\$HOME/.vzt-flow/mcp/index.js\""
  fi
fi

download_with_gh() {
  local pattern="$1"
  gh release download --repo "$REPO" --pattern "$pattern" --dir "$WORKDIR" --clobber
}

download_with_token() {
  local pattern="$1"
  local token="${GITHUB_TOKEN:-}"
  # Repo is public — GITHUB_TOKEN is optional. Set it to lift GitHub's
  # 60/hr-per-IP unauthenticated API rate limit, or to fetch from a
  # private fork.
  # bash 3.2 (macOS) treats "${arr[@]}" of an empty array as unbound under
  # `set -u`, hence the ${arr[@]+...} form at each use.
  local auth_header=()
  [ -n "$token" ] && auth_header=(-H "Authorization: Bearer ${token}")

  local api="https://api.github.com/repos/${REPO}/releases/latest"
  local assets_json
  assets_json="$(curl -fsSL ${auth_header[@]+"${auth_header[@]}"} -H "Accept: application/vnd.github+json" "$api")" \
    || die "failed to query GitHub releases API for ${REPO} (rate-limited? set GITHUB_TOKEN) or install gh: https://cli.github.com"

  # Portable enough without jq: pull "browser_download_url" / "id" / "name"
  # lines and match by simple glob translated to a regex.
  local regex
  regex="$(printf '%s' "$pattern" | sed -e 's/\./\\./g' -e 's/\*/.*/g')"

  local name url
  while IFS=$'\t' read -r name url; do
    if [[ "$name" =~ ^${regex}$ ]]; then
      log "downloading $name"
      curl -fsSL ${auth_header[@]+"${auth_header[@]}"} \
        -H "Accept: application/octet-stream" \
        -o "$WORKDIR/$name" "$url"
      return 0
    fi
  done < <(printf '%s' "$assets_json" | python3 -c '
import json, sys
data = json.load(sys.stdin)
for a in data.get("assets", []):
    print(a["name"] + "\t" + a["url"])
' 2>/dev/null || printf '')

  die "no release asset matching '$pattern' found for ${REPO}"
}

fetch_asset() {
  local pattern="$1"
  if [ "$HAVE_GH" = "1" ]; then
    download_with_gh "$pattern"
  else
    download_with_token "$pattern"
  fi
}

# --- Linux install path (deb / AppImage) ----------------------------------
# Debian/Ubuntu (dpkg + apt present) get the .deb; everything else falls back
# to the portable .AppImage dropped in ~/.local/bin. Then the shared flow CLI
# + MCP steps. Kept in a function invoked from the dispatch just below so the
# macOS dmg/hdiutil path further down stays byte-for-byte unchanged.
install_linux() {
  local kind bundle_pattern
  if command -v apt-get >/dev/null 2>&1 && command -v dpkg >/dev/null 2>&1; then
    kind="deb"; bundle_pattern="*.deb"
  else
    kind="appimage"; bundle_pattern="VZT*Flow*.AppImage"
  fi

  log "fetching latest release assets for ${REPO} (Linux x86_64, ${kind})"
  fetch_asset "$bundle_pattern"
  fetch_asset "$CLI_PATTERN"

  local bundle tarball
  bundle="$(find "$WORKDIR" -maxdepth 1 \( -name '*.deb' -o -name '*.AppImage' \) ! -name 'linuxdeploy*' | head -n1)"
  [ -n "$bundle" ] || die "download succeeded but no .deb/.AppImage found in $WORKDIR"
  tarball="$WORKDIR/$CLI_PATTERN"
  [ -f "$tarball" ] || die "download succeeded but CLI tarball not found in $WORKDIR"

  # --- install the desktop app ---
  if [ "$kind" = "deb" ]; then
    log "installing $(basename "$bundle") (apt, needs sudo)"
    if command -v sudo >/dev/null 2>&1; then
      # apt-get resolves the runtime deps (webkit2gtk, libayatana-appindicator,
      # alsa) from the package's control file; dpkg -i + apt-get -f is the
      # fallback if the direct-file install form isn't supported.
      # Refresh the package index first: with a stale index those deps
      # resolve to versions the mirror has already dropped (404) and the
      # whole install fails. Best-effort — an offline/partial update should
      # not stop us from trying with what's cached.
      sudo apt-get update || warn "apt-get update failed; trying the install with the cached package index"
      sudo apt-get install -y "$bundle" \
        || { sudo dpkg -i "$bundle" || true; sudo apt-get -f install -y; }
    else
      warn "sudo not found — install the .deb manually: apt-get install -y '$bundle'"
    fi
  else
    local appdir="$HOME/.local/bin"
    mkdir -p "$appdir"
    install -m 0755 "$bundle" "$appdir/vzt-flow.AppImage"
    log "installed AppImage to $appdir/vzt-flow.AppImage"
    warn "AppImage needs FUSE at runtime (apt: libfuse2) and the tray needs libayatana-appindicator3 — see docs/USAGE-Linux.md."
  fi

  # --- install the flow CLI ---
  log "extracting CLI tarball"
  tar -xzf "$tarball" -C "$WORKDIR"
  local cli_src
  cli_src="$(find "$WORKDIR" -maxdepth 1 -type d -name 'vzt-flow-cli-*' | head -n1)"
  [ -n "$cli_src" ] || die "CLI tarball did not contain the expected vzt-flow-cli-* directory"

  # flow finds libonnxruntime via rpath $ORIGIN/../lib/vzt-flow, so the bin
  # dir and its sibling lib dir must both be writable. /usr/local/bin can be
  # writable while /usr/local/lib is not (seen on CI runners) — then use
  # ~/.local for both rather than splitting them.
  local cli_dest="/usr/local/bin"
  local cli_libroot="/usr/local/lib"
  if [ ! -w "$cli_dest" ] || { [ -d "$cli_src/lib" ] && [ ! -w "$cli_libroot" ]; }; then
    cli_dest="$HOME/.local/bin"
  fi
  mkdir -p "$cli_dest"
  log "installing flow CLI to $cli_dest"
  install -m 0755 "$cli_src/bin/flow" "$cli_dest/flow"
  # flow links Microsoft's onnxruntime dynamically; its rpath is
  # $ORIGIN/../lib and $ORIGIN/../lib/vzt-flow, i.e. next to the bin dir.
  if [ -d "$cli_src/lib" ]; then
    local lib_dest
    lib_dest="$(dirname "$cli_dest")/lib/vzt-flow"
    mkdir -p "$lib_dest"
    install -m 0644 "$cli_src"/lib/libonnxruntime.so* "$lib_dest/"
  fi
  if [[ ":$PATH:" != *":$cli_dest:"* ]]; then
    warn "$cli_dest is not on your PATH — add this to your shell profile:"
    warn "  export PATH=\"$cli_dest:\$PATH\""
  fi

  download_models "$cli_dest"

  # --- install the MCP server (same layout as the macOS path) ---
  local mcp_dest="$HOME/.vzt-flow/mcp"
  log "installing MCP server to $mcp_dest"
  mkdir -p "$HOME/.vzt-flow"
  rm -rf "$mcp_dest"
  cp -R "$cli_src/mcp/dist" "$mcp_dest"
  [ -d "$cli_src/mcp/node_modules" ] && cp -R "$cli_src/mcp/node_modules" "$mcp_dest/node_modules"
  [ -f "$cli_src/mcp/package.json" ] && cp "$cli_src/mcp/package.json" "$mcp_dest/package.json"
  cp "$cli_src/mcp/README-snippet.md" "$HOME/.vzt-flow/mcp-README.md" 2>/dev/null || true

  local mcp_entry="$mcp_dest/index.js"
  if [ "$HAVE_NODE" != "1" ]; then
    warn "node not found — the flow CLI and app are installed and fully usable, but the MCP server needs node (>=${NODE_MIN_MAJOR}) to run. Skipping MCP registration."
  elif [ -f "$mcp_entry" ] && command -v claude >/dev/null 2>&1; then
    log "registering vzt-flow with claude mcp"
    claude mcp remove vzt-flow --scope user >/dev/null 2>&1 || true
    if claude mcp add vzt-flow --scope user -- node "$mcp_entry"; then
      MCP_STATUS="MCP server: registered with claude mcp (node $(node -v 2>/dev/null))"
    else
      warn "failed to register MCP server via 'claude mcp add' — retry:\n  claude mcp add vzt-flow --scope user -- node \"$mcp_entry\""
    fi
  else
    [ -f "$mcp_entry" ] || warn "MCP entry file not found at $mcp_entry — skipping claude mcp registration"
    command -v claude >/dev/null 2>&1 || log "claude CLI not found — skipping MCP registration (install later with: claude mcp add vzt-flow --scope user -- node \"$mcp_entry\")"
    MCP_STATUS="MCP server: skipped — claude CLI not found or entry missing (install later with: claude mcp add vzt-flow --scope user -- node \"$mcp_entry\")"
  fi

  cat <<'EOF'

VZT Flow is installed (Linux — built/tested in CI, not yet validated on real
Linux hardware; see docs/USAGE-Linux.md).

Runtime notes (full X11-vs-Wayland support matrix in docs/USAGE-Linux.md):
  - Hold-to-talk hotkey (Ctrl+Shift+Space) works on X11. On Wayland it only
    fires while an XWayland-backed window is focused — the tray's Start/Stop
    item works on both.
  - The tray icon needs libayatana-appindicator3 installed
    (apt: libayatana-appindicator3-1).
  - Paste: on Wayland the transcript is left on the clipboard and you press
    Ctrl+V (synthetic paste can't reach native Wayland apps). On X11 it pastes
    automatically.
  - Grant microphone access; there is no accessibility grant to make on Linux.
  - Meeting mode is not yet available on Linux (needs a PipeWire capture
    backend — on the roadmap).

CLI:  flow --help    (run 'flow doctor' first)
MCP:  claude mcp list   (should show "vzt-flow")
EOF
  printf '\n%s\n' "$MCP_STATUS"
  print_models_next_steps "$cli_dest"
}

# --- disk space preflight -------------------------------------------------
# parakeet-v3 is a measured 478,517,071-byte download that peaks at ~700MB on
# disk while the archive and its extracted copy briefly coexist; cleanup is a
# measured 1,107,409,472-byte single-file download with no comparable
# extraction blowup. Both padded with headroom below. Checked against $HOME's
# filesystem (~/.config/vzt-flow/models/ is where both land) with `df -Pk`
# (POSIX -P output + -k for kilobyte blocks, portable across macOS/Linux).
REQUIRED_BYTES_PARAKEET=800000000   # ~800MB headroom over the ~700MB peak
REQUIRED_BYTES_CLEANUP=1300000000   # ~1.3GB headroom over the ~1.1GB file

check_disk_space() {
  local required_bytes="$1" label="$2"
  local avail_kb
  avail_kb="$(df -Pk "$HOME" 2>/dev/null | awk 'NR==2 {print $4}')"
  if [ -z "$avail_kb" ]; then
    warn "could not determine free disk space — proceeding without a preflight check for $label"
    return 0
  fi
  local avail_bytes=$((avail_kb * 1024))
  if [ "$avail_bytes" -lt "$required_bytes" ]; then
    warn "insufficient free disk space for $label (need ~$((required_bytes / 1000000))MB, have ~$((avail_bytes / 1000000))MB free on \$HOME's filesystem) — skipping this model download. Free up space, then retry manually."
    return 1
  fi
  return 0
}

# --- opt-in model download (INSTALL_MODELS=asr|all) -----------------------
# Shared between the Linux and macOS install paths. Invokes the flow CLI we
# just installed by absolute path (not bare `flow`) since $dest may not be on
# this shell's PATH yet. A failed download warns and does not abort an
# otherwise-successful install — the user can always retry manually. Each
# model is gated on a disk-space preflight (check_disk_space above) for the
# same reason: fail early and clearly rather than filling the disk mid-
# extraction and leaving a half-written staging dir.
download_models() {
  local dest="$1"
  case "$INSTALL_MODELS" in
    none) return 0 ;;
    asr)
      if check_disk_space "$REQUIRED_BYTES_PARAKEET" "parakeet-v3"; then
        log "downloading ASR model (parakeet-v3, ~456MB download / ~640MB on disk)"
        "$dest/flow" models download parakeet-v3 \
          || warn "model download failed for parakeet-v3 — retry with: $dest/flow models download parakeet-v3"
      fi
      ;;
    all)
      if check_disk_space "$REQUIRED_BYTES_PARAKEET" "parakeet-v3"; then
        log "downloading ASR model (parakeet-v3, ~456MB download / ~640MB on disk)"
        "$dest/flow" models download parakeet-v3 \
          || warn "model download failed for parakeet-v3 — retry with: $dest/flow models download parakeet-v3"
      fi
      if check_disk_space "$REQUIRED_BYTES_CLEANUP" "cleanup"; then
        log "downloading cleanup model (cleanup, ~1.1GB)"
        "$dest/flow" models download cleanup \
          || warn "model download failed for cleanup — retry with: $dest/flow models download cleanup"
      fi
      ;;
  esac
}

# Prints the accurate "next steps" line for models depending on
# INSTALL_MODELS. Kept out of the trailing heredocs (one of which is
# single-quoted) so it works regardless of heredoc quoting.
print_models_next_steps() {
  local dest="$1"
  # INSTALL_MODELS=none skips the *download*, it says nothing about what is
  # already on disk — an upgrade or a re-run almost always has the models
  # already. Reporting "not downloaded yet" unconditionally sends a working
  # user off to re-fetch 456MB for nothing, so look before speaking.
  local model_root="${VZT_FLOW_CONFIG_DIR:-$HOME/.config/vzt-flow}/models"
  case "$INSTALL_MODELS" in
    none)
      if [ -d "$model_root/parakeet-v3" ] && [ -d "$model_root/cleanup" ]; then
        printf '\nModels: parakeet-v3 + cleanup already present — ready to use.\n'
      elif [ -d "$model_root/parakeet-v3" ]; then
        printf '\nModels: parakeet-v3 already present — ready to use. For clean/polish modes, run:\n'
        printf '  %s/flow models download cleanup\n' "$dest"
      else
        printf '\nModels: not downloaded yet — run:\n'
        printf '  %s/flow models download parakeet-v3   (required for ASR)\n' "$dest"
        printf '  %s/flow models download cleanup        (optional, for clean/polish modes)\n' "$dest"
      fi
      ;;
    asr)
      printf '\nModels: parakeet-v3 downloaded (INSTALL_MODELS=asr). For clean/polish modes, run:\n'
      printf '  %s/flow models download cleanup\n' "$dest"
      ;;
    all)
      printf '\nModels: parakeet-v3 + cleanup downloaded (INSTALL_MODELS=all) — ready to use.\n'
      ;;
  esac
}

# Dispatch the Linux path here; the macOS dmg/hdiutil code below is never
# reached on Linux.
if [ "$OS_KIND" = "Linux" ]; then
  install_linux
  exit 0
fi

# --- download release assets ----------------------------------------------

log "fetching latest release assets for ${REPO} (arch: $ARCH)"
# NO_APP=1 installs only the CLI, MCP server and models. This is the supported
# path for Homebrew users: the cask owns /Applications/VZT Flow.app, and this
# script would otherwise `rm -rf` it out from under brew's receipt, leaving
# `brew upgrade` managing a bundle it no longer wrote. Skip the dmg entirely
# rather than downloading ~15-25MB we will not use.
if [ "$NO_APP" != "1" ]; then
  # Two .dmg assets ship per release (aarch64 + x86_64) — fetch the one
  # matching this machine's arch specifically, not a bare "*.dmg" glob, or
  # we'd risk grabbing the wrong one when both are present in $WORKDIR.
  fetch_asset "$DMG_PATTERN"
fi
fetch_asset "$CLI_PATTERN"

TARBALL_PATH="$WORKDIR/$CLI_PATTERN"
[ -f "$TARBALL_PATH" ] || die "download succeeded but CLI tarball not found in $WORKDIR"

REGRANT_NEEDED=0
if [ "$NO_APP" = "1" ]; then
  log "NO_APP=1 — skipping the .app; installing CLI, MCP server and models only"
else

DMG_PATH="$(find "$WORKDIR" -maxdepth 1 -name '*.dmg' | head -n1)"
[ -n "$DMG_PATH" ] || die "download succeeded but no .dmg found in $WORKDIR"

# --- install the .app -----------------------------------------------------

log "mounting $(basename "$DMG_PATH")"
hdiutil attach "$DMG_PATH" -nobrowse -quiet
# Scan /Volumes for the freshly-mounted app volume rather than parsing
# `hdiutil attach -plist` output, which is brittle across macOS versions.
MOUNT_POINT="$(find /Volumes -maxdepth 1 -iname '*vzt*flow*' 2>/dev/null | head -n1 || true)"
[ -n "$MOUNT_POINT" ] || die "could not locate mounted dmg volume under /Volumes"

unmount_dmg() { hdiutil detach "$MOUNT_POINT" -quiet 2>/dev/null || true; }
trap 'unmount_dmg; cleanup' EXIT

SRC_APP="$MOUNT_POINT/$APP_NAME"
[ -d "$SRC_APP" ] || SRC_APP="$(find "$MOUNT_POINT" -maxdepth 1 -iname '*.app' | head -n1)"
[ -d "$SRC_APP" ] || die "no .app bundle found on mounted dmg ($MOUNT_POINT)"

DEST_APP="/Applications/$(basename "$SRC_APP")"

# TCC pins Accessibility and Input Monitoring to a code requirement — for an
# ad-hoc signed build that requirement is `cdhash H"..."`, which changes with
# every release. After an upgrade the old grant rows survive and still read
# "allowed" in System Settings, but they no longer match the new binary, so
# macOS denies both and the hotkey is silently dead: no dialog, no error, the
# key just does nothing. Toggling the checkbox does not fix it — it toggles
# the stale row. Clearing the rows makes macOS prompt again from scratch.
# Only Accessibility/ListenEvent are worth clearing; leave the microphone grant
# alone — in practice it survives, and if it doesn't macOS just re-prompts,
# because the bundle carries a purpose string. Requires no sudo.
#
# This applies to AD-HOC builds only. A Developer ID signature gives TCC a
# stable requirement (team + bundle id) instead of a cdhash, so grants survive
# an upgrade on their own — and clearing them would then be pure vandalism,
# making the user re-grant on every release for no reason. So: reset only when
# the identity is not Developer-ID-signed on both sides of the upgrade.
# Read codesign's output into a variable before matching it. Piping it into a
# consumer that exits early (`awk ... exit`, `grep -q`) closes the pipe, codesign
# takes SIGPIPE, and under `set -o pipefail` the pipeline reports 141 — so the
# surrounding `VAR=$(...)` fails and `set -e` kills the installer mid-run, after
# the app has been replaced but before the CLI and MCP server are installed. It
# is a race: whether codesign has finished writing when the consumer exits. CI
# never lost it; a real machine did, every time.
APP_CDHASH() {
  local out; out="$(codesign -dv --verbose=4 "$1" 2>&1 || true)"
  printf '%s' "$out" | awk -F= '/^CDHash=/{print tolower($2); exit}'
}
APP_IS_DEVID() {
  local out; out="$(codesign -dv --verbose=4 "$1" 2>&1 || true)"
  printf '%s' "$out" | grep -q "Authority=Developer ID Application"
}

OLD_CDHASH=""
OLD_DEVID=0
if [ -d "$DEST_APP" ]; then
  if [ "$INSTALL_YES" != "1" ]; then
    # Ask the terminal, not stdin: under `curl ... | bash` stdin is this script,
    # so a plain `read` takes the next line of code as the answer and aborts.
    reply=""
    if { exec 3</dev/tty; } 2>/dev/null; then
      printf '%s' "‘${DEST_APP}’ already exists — overwrite? [y/N] " >&2
      read -r reply <&3 || reply=""
      exec 3<&-
    else
      die "‘${DEST_APP}’ already exists and there is no terminal to ask on — re-run with INSTALL_YES=1 set for bash (curl ... | INSTALL_YES=1 bash)"
    fi
    case "$reply" in
      [yY]|[yY][eE][sS]) ;;
      *) die "install aborted — existing app left in place" ;;
    esac
  fi
  OLD_CDHASH="$(APP_CDHASH "$DEST_APP")"
  APP_IS_DEVID "$DEST_APP" && OLD_DEVID=1 || OLD_DEVID=0
  log "removing existing $DEST_APP"
  rm -rf "$DEST_APP"
fi

log "installing $(basename "$SRC_APP") to /Applications"
cp -R "$SRC_APP" "$DEST_APP"

if [ -n "$OLD_CDHASH" ]; then
  NEW_CDHASH="$(APP_CDHASH "$DEST_APP")"
  NEW_DEVID=0
  APP_IS_DEVID "$DEST_APP" && NEW_DEVID=1 || NEW_DEVID=0

  if [ "$OLD_DEVID" = "1" ] && [ "$NEW_DEVID" = "1" ]; then
    log "Developer ID signed on both sides — TCC pins by team, not cdhash; grants survive"
  elif [ -n "$NEW_CDHASH" ] && [ "$OLD_CDHASH" != "$NEW_CDHASH" ]; then
    BUNDLE_ID="$(defaults read "$DEST_APP/Contents/Info.plist" CFBundleIdentifier 2>/dev/null || echo com.vzt.flow)"
    log "code identity changed since the previous install — clearing the two grants that pin to it"
    for svc in Accessibility ListenEvent; do
      tccutil reset "$svc" "$BUNDLE_ID" >/dev/null 2>&1 || true
    done
    REGRANT_NEEDED=1
  fi
fi

unmount_dmg
trap cleanup EXIT

fi  # end NO_APP guard

# --- install the flow CLI --------------------------------------------------

log "extracting CLI tarball"
tar -xzf "$TARBALL_PATH" -C "$WORKDIR"
CLI_SRC_DIR="$(find "$WORKDIR" -maxdepth 1 -type d -name 'vzt-flow-cli-*' | head -n1)"
[ -n "$CLI_SRC_DIR" ] || die "CLI tarball did not contain the expected vzt-flow-cli-* directory"

# Prefer /usr/local/bin (already on PATH for most users); fall back to
# ~/.local/bin without sudo if it's not writable.
CLI_DEST_DIR="/usr/local/bin"
if [ ! -w "$CLI_DEST_DIR" ] 2>/dev/null; then
  CLI_DEST_DIR="$HOME/.local/bin"
  mkdir -p "$CLI_DEST_DIR"
fi

log "installing flow CLI to $CLI_DEST_DIR"
install -m 0755 "$CLI_SRC_DIR/bin/flow" "$CLI_DEST_DIR/flow"

if [[ ":$PATH:" != *":$CLI_DEST_DIR:"* ]]; then
  warn "$CLI_DEST_DIR is not on your PATH — add this to your shell profile:"
  warn "  export PATH=\"$CLI_DEST_DIR:\$PATH\""
fi

download_models "$CLI_DEST_DIR"

# --- install the MCP server -------------------------------------------------

MCP_DEST="$HOME/.vzt-flow/mcp"
log "installing MCP server to $MCP_DEST"
mkdir -p "$HOME/.vzt-flow"
rm -rf "$MCP_DEST"
# Flatten dist/'s contents directly into $MCP_DEST so the entry point is
# ~/.vzt-flow/mcp/index.js (not .../mcp/dist/index.js) — that's the path
# `claude mcp add` below registers.
cp -R "$CLI_SRC_DIR/mcp/dist" "$MCP_DEST"
# node_modules is bundled alongside dist/ in the release tarball — the
# compiled JS imports @modelcontextprotocol/sdk and zod at runtime, so it
# won't run standalone without them. Place it as a sibling of index.js so
# Node's module resolution finds it immediately.
[ -d "$CLI_SRC_DIR/mcp/node_modules" ] && cp -R "$CLI_SRC_DIR/mcp/node_modules" "$MCP_DEST/node_modules"
[ -f "$CLI_SRC_DIR/mcp/package.json" ] && cp "$CLI_SRC_DIR/mcp/package.json" "$MCP_DEST/package.json"
cp "$CLI_SRC_DIR/mcp/README-snippet.md" "$HOME/.vzt-flow/mcp-README.md" 2>/dev/null || true

MCP_ENTRY="$MCP_DEST/index.js"
if [ "$HAVE_NODE" != "1" ]; then
  warn "node not found — the flow CLI and app are installed and fully usable, but the MCP server needs node (>=${NODE_MIN_MAJOR}) to run. Skipping MCP registration."
elif [ -f "$MCP_ENTRY" ] && command -v claude >/dev/null 2>&1; then
  log "registering vzt-flow with claude mcp"
  claude mcp remove vzt-flow --scope user >/dev/null 2>&1 || true
  if claude mcp add vzt-flow --scope user -- node "$MCP_ENTRY"; then
    MCP_STATUS="MCP server: registered with claude mcp (node $(node -v 2>/dev/null))"
  else
    warn "failed to register MCP server via 'claude mcp add' — you can retry manually:\n  claude mcp add vzt-flow --scope user -- node \"$MCP_ENTRY\""
  fi
else
  [ -f "$MCP_ENTRY" ] || warn "MCP entry file not found at $MCP_ENTRY — skipping claude mcp registration"
  command -v claude >/dev/null 2>&1 || log "claude CLI not found — skipping MCP registration (install later with: claude mcp add vzt-flow --scope user -- node \"$MCP_ENTRY\")"
  MCP_STATUS="MCP server: skipped — claude CLI not found or entry missing (install later with: claude mcp add vzt-flow --scope user -- node \"$MCP_ENTRY\")"
fi

# --- launch + next steps -----------------------------------------------------

# `open -a` goes through LaunchServices, so the app gets its OWN TCC identity.
# Never exec the binary from this shell instead: a process launched from a
# terminal inherits the terminal as its TCC responsible process, so it borrows
# the terminal's microphone grant and never registers its own. That is exactly
# how the missing-purpose-string crash stayed invisible to the maintainer for
# two releases while every real user hit it on first launch.
if [ "$NO_APP" != "1" ] && [ "$NO_LAUNCH" != "1" ]; then
  log "launching VZT Flow"
  open -a "$DEST_APP" || warn "failed to launch $DEST_APP — open it manually from /Applications"
fi

if [ "$REGRANT_NEEDED" = "1" ]; then
  cat <<EOF

+---------------------------------------------------------------------+
| UPGRADE: you must re-grant 2 permissions before the hotkey works.    |
|                                                                     |
| This build has a new code signature, so the Accessibility and Input |
| Monitoring grants you gave the old one no longer apply. They have   |
| been cleared, so macOS will ask you again. Until you say yes, the   |
| hotkey does nothing -- silently, with no error.                     |
|                                                                     |
| Press the hotkey once: macOS prompts for Input Monitoring. Allow it,|
| reopen the app if macOS quits it, then dictate once and allow       |
| Accessibility when asked. Your microphone grant is unaffected.      |
+---------------------------------------------------------------------+
EOF
fi

cat <<EOF

VZT Flow is installed.

Grant these 3 permissions when macOS prompts (or in System Settings ->
Privacy & Security):
  1. Microphone       — required to record dictation audio
  2. Accessibility     — required for the hold-to-talk hotkey (Right Option)
  3. Input Monitoring   — required for the CGEventTap hotkey listener

CLI:  flow --help
MCP:  claude mcp list   (should show "vzt-flow")

$MCP_STATUS
EOF
print_models_next_steps "$CLI_DEST_DIR"
