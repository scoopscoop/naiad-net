# Naiad task runner — the frequent build/package commands, from the repo root.
#
#   Install just:  cargo install just   (or: winget install Casey.Just)
#   List recipes:  just                 (or: just --list)
#
# Naming is symmetrical: `fe` = the Svelte frontend (→ ui/dist), `be` = the Rust
# daemon backend. Test recipes will follow the same shape (test-fe / test-be).

# PowerShell is the dev-box default shell. The recipes call npm / cargo / the
# packaging script, all of which are on PATH regardless of shell.
set windows-shell := ["powershell.exe", "-NoProfile", "-Command"]

# Default: list available recipes.
default:
    @just --list

# Build the Svelte frontend → ui/dist (svelte-check + vite build).
build-fe:
    npm --prefix ui run build

# Build the Rust daemon (debug) → target/debug/naiad. A debug daemon reads
# ui/dist live, so re-running `build-fe` alone refreshes the UI without recompiling.
build-be:
    cargo build

# Build both halves: frontend, then backend.
build: build-fe build-be

# Build and zip the Windows portable release → dist/Naiad-<version>-...zip.
# Rebuilds the frontend and a --release daemon internally (see scripts/package-windows.ps1).
package:
    powershell -ExecutionPolicy Bypass -File scripts/package-windows.ps1

# Build and zip the Windows portable server release → dist/Naiad-repo-<version>-...zip.
# Rebuilds a --release naiad-repo internally (see scripts/package-server.ps1).
package-server:
    powershell -ExecutionPolicy Bypass -File scripts/package-server.ps1

# Build and tar.gz a Linux/macOS naiad-repo release → dist/naiad-repo-<version>-<target>.tar.gz.
# TARGET defaults to the container-friendly static musl triple; pass another to
# override (e.g. `just package-server-tar aarch64-apple-darwin`). The bash script
# runs everywhere git-bash/sh is on PATH, and is what a CI release job calls.
package-server-tar target='x86_64-unknown-linux-musl':
    bash scripts/package-server.sh {{target}}

# Run the latest packaged desktop build already present in dist/ — no rebuild.
# Picks the highest-versioned Naiad-<ver>-windows-x64 payload (the desktop app,
# not the naiad-repo server), preferring the extracted dist/staging/ folder and
# falling back to extracting its portable .zip if staging was cleaned, then
# launches naiad-desktop.exe (which spawns the naiad.exe sidecar beside it).
run-dist:
    $ErrorActionPreference = 'Stop'; \
    $dist = Join-Path $PWD 'dist'; \
    $rx = '^Naiad-(\d+\.\d+\.\d+)-windows-x64-portable\.zip$'; \
    $latest = Get-ChildItem -LiteralPath $dist -Filter 'Naiad-*-portable.zip' -File | Where-Object { $_.Name -match $rx } | Sort-Object { [version]($_.Name -replace $rx, '$1') } | Select-Object -Last 1; \
    if (-not $latest) { throw "No Naiad-<ver>-windows-x64-portable.zip found in $dist" }; \
    $ver = [regex]::Match($latest.Name, $rx).Groups[1].Value; \
    $folder = "Naiad-$ver-windows-x64"; \
    $stage = Join-Path $dist "staging/$folder"; \
    $exe = Join-Path $stage 'naiad-desktop.exe'; \
    if (-not (Test-Path -LiteralPath $exe)) { Write-Host "Extracting $($latest.Name) -> dist/staging/" -ForegroundColor Cyan; Expand-Archive -LiteralPath $latest.FullName -DestinationPath (Join-Path $dist 'staging') -Force }; \
    if (-not (Test-Path -LiteralPath $exe)) { throw "naiad-desktop.exe not found at $exe" }; \
    Write-Host "Launching Naiad v$ver desktop from dist/staging/$folder" -ForegroundColor Green; \
    & $exe

# Assert all four version sites agree with the workspace version. They drifted
# apart before (#155) and the UI badge reads tauri.conf.json, so a partial bump
# ships an app that misreports its own version.
#
# Two implementations because `set windows-shell := powershell` above makes the
# dev box PowerShell, while naiad-repo's CI and deploy targets are Linux — a
# PowerShell-only recipe would make `just test` unrunnable there.
[windows]
check-versions:
    powershell -ExecutionPolicy Bypass -File scripts/check-versions.ps1

[unix]
check-versions:
    sh scripts/check-versions.sh

# Validate the Tauri desktop shell: fmt, clippy (deny warnings) and compile
# (#304). The shell lives OUTSIDE the cargo workspace (root Cargo.toml
# `exclude = ["ui/src-tauri"]`), so `cargo clippy --workspace` and
# `cargo test --workspace` never see it — before this recipe, the only thing
# that compiled it was `just package`, which runs after a release tag.
#
# The script stages what tauri-build demands and both of whose dirs are
# gitignored: `ui/dist` (frontendDist — a hard error when absent) and a
# repo-root `target/debug/naiad.exe` (which build.rs copies to
# `binaries/naiad-<triple>.exe` for externalBin). Pass `-Release` to stage an
# optimised daemon exactly as `just package` does.
#
# NB: unset CARGO_TARGET_DIR before running. build.rs reads the repo-root
# `target/` by relative path and does not honour the override.
[windows]
check-desktop:
    powershell -ExecutionPolicy Bypass -File scripts/check-desktop.ps1

# The shell is validated on Windows only: it is the Windows portable release,
# and a Linux box has neither the MSVC target nor the WebView2 stack. Say so
# loudly rather than passing silently — an inert check is worse than none.
[unix]
check-desktop:
    @echo "SKIPPED: desktop-shell validation is Windows-only (see scripts/check-desktop.ps1)."
    @echo "         Coverage comes from 'just test' on the Windows dev box and the"
    @echo "         desktop-shell job in .github/workflows/ci.yml (windows-latest)."

# Run the workspace test suite the local convention runs before every push:
# version consistency, fmt check, clippy (deny warnings), all tests, then the
# desktop shell — which the workspace commands above cannot reach (#304).
test: check-versions
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace
    just check-desktop

# Cross-check the Windows-only taskbar code (#281) from a Linux box. NOT part
# of `just test`: it needs the x86_64-pc-windows-gnu target installed, which
# the Windows dev box neither has nor needs. `naiad-taskbar` is deliberately
# Tauri-free precisely so it can be checked this way — the desktop shell
# itself cannot be cross-checked (tauri-build's winres step needs mingw
# windres). The real end-to-end check is manual, on Windows: start a tag pull,
# minimize, watch the taskbar button.
check-taskbar-windows:
    cargo check -p naiad-taskbar --target x86_64-pc-windows-gnu
    cargo clippy -p naiad-taskbar --target x86_64-pc-windows-gnu -- -D warnings

# Run every criterion benchmark. Full runs are slow (the 1M-mapping db bench
# builds its fixture first); `just bench-quick` for a fast smoke pass.
# `--benches` auto-selects every [[bench]] target in the workspace, so a newly
# added bench is picked up without editing this recipe (fixes #79). Every lib
# and bin target sets `bench = false` in its Cargo.toml so `--benches` selects
# only the real criterion benches — libtest lib/bin harnesses would otherwise
# reject criterion's `--quick` (see #37). Note: a NEW crate added to the
# workspace must also set `bench = false` on its [lib]/[[bin]], or `bench-quick`
# will error loudly here.
bench:
    cargo bench --workspace --benches

# Smoke-pass benchmarks with criterion --quick.
# Note: --quick only shortens the measured loop; both fixture databases
# (search_scale ~1 min, pull ~10s) are still built in full.
bench-quick:
    cargo bench --workspace --benches -- --quick
