#!/usr/bin/env bash
# Install (or update) the Naiad desktop entry so app launchers, window
# managers, and docks (KDE Plasma's task manager, Dash-to-Dock, …) can find
# an icon and a stable identity for the desktop shell -- see ADR 0029.
#
# There is no Tauri bundler wired up for Linux (deferred, like ADR 0011/0027
# for the other platforms): this script is the whole "packaging" story for
# now. It does three things:
#
#   1. Substitutes the absolute path to the naiad-desktop binary into
#      scripts/linux/app.naiad.desktop.desktop's Exec= line (the binary's
#      location is machine-specific, so the template is not checked in with
#      a real path) and installs the result to the user's applications dir.
#   2. Copies the 128x128 app icon into the matching hicolor icon-theme slot.
#   3. Refreshes the desktop database, if the tool for that is installed.
#
# Usage:
#     scripts/install-desktop-entry.sh [path-to-naiad-desktop-binary]
#
#   Defaults to ui/src-tauri/target/release/naiad-desktop (relative to the
#   repo root) -- the release build produced by `npm run tauri build` or
#   `cargo build --release -p naiad-desktop`.
set -euo pipefail

case "${1:-}" in
    -h|--help)
        cat <<'USAGE'
Usage: install-desktop-entry.sh [path-to-naiad-desktop-binary]

Installs (or updates) the Naiad .desktop entry and hicolor icon under
${XDG_DATA_HOME:-$HOME/.local/share}, and refreshes the desktop database
if update-desktop-database is on PATH.

  path-to-naiad-desktop-binary   defaults to
      ui/src-tauri/target/release/naiad-desktop (relative to the repo root)
USAGE
        exit 0
        ;;
esac

# --- Resolve the repo root from this script's location (run from anywhere) --
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd)

log()  { printf '%s\n' "$*"; }
step() { printf '==> %s\n' "$*"; }
die()  { printf 'install-desktop-entry: %s\n' "$*" >&2; exit 1; }

bin_path="${1:-$repo_root/ui/src-tauri/target/release/naiad-desktop}"

# --- Step 1: the binary must actually exist and be executable ----------------
[ -x "$bin_path" ] || die "binary not found or not executable: $bin_path
Build it first, e.g.:
  npm --prefix ui run tauri build -- --no-bundle
or pass its path explicitly:
  scripts/install-desktop-entry.sh /path/to/naiad-desktop"

# Absolute path: Exec= in an installed .desktop file cannot rely on the
# launcher's working directory or PATH.
bin_abs=$(CDPATH= cd -- "$(dirname -- "$bin_path")" && pwd)/$(basename -- "$bin_path")

data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
apps_dir="$data_home/applications"
icon_dir="$data_home/icons/hicolor/128x128/apps"
desktop_id="app.naiad.desktop.desktop"
desktop_dst="$apps_dir/$desktop_id"
icon_src="$repo_root/ui/src-tauri/icons/128x128.png"
icon_dst="$icon_dir/app.naiad.desktop.png"
template="$script_dir/linux/app.naiad.desktop.desktop"

[ -f "$template" ] || die "template not found: $template"
[ -f "$icon_src" ]  || die "icon not found: $icon_src"

# --- Step 2: render the .desktop file -----------------------------------------
step "installing desktop entry"
mkdir -p "$apps_dir"

# Desktop Entry spec: a quoted Exec argument must backslash-escape backslash
# and double-quote (backslash first, so an escaped quote isn't re-escaped).
# Always quoting -- rather than only when a "special" char is present -- is
# what keeps this correct for a path with a space, `&`, `|`, or anything else
# a shell (or an unquoted Exec parser) would otherwise split on.
exec_escaped=${bin_abs//\\/\\\\}
exec_escaped=${exec_escaped//\"/\\\"}
exec_value="\"$exec_escaped\""

# Split-and-concatenate, not sed and not `${var//pat/repl}`: sed's
# `s|old|new|` treats `&` (whole match) and its delimiter as special inside
# `new`, and bash's `//` substitution *also* expands a bare `&` in the
# replacement to the matched text -- both would corrupt a path containing
# `&`. Splitting the template on the placeholder and concatenating the parts
# as plain strings never re-interprets `$exec_value`, whatever it contains.
template_content=$(cat "$template")
before=${template_content%%__NAIAD_EXEC__*}
after=${template_content#*__NAIAD_EXEC__}
printf '%s\n' "${before}${exec_value}${after}" > "$desktop_dst"
log "  wrote $desktop_dst"
log "  Exec=$exec_value %U"

# --- Step 3: install the icon --------------------------------------------------
step "installing icon"
mkdir -p "$icon_dir"
cp "$icon_src" "$icon_dst"
log "  wrote $icon_dst"

# --- Step 4: refresh the desktop database (best effort) -----------------------
if command -v update-desktop-database >/dev/null 2>&1; then
    step "refreshing desktop database"
    update-desktop-database "$apps_dir" || log "  note: update-desktop-database failed; continuing"
else
    log "note: update-desktop-database not found; skipping (menus may lag until next login)"
fi

log ""
log "Done. Launch Naiad from your application menu."
log "If the icon does not show up: log out/in, or on Plasma run \`kbuildsycoca6\`."
