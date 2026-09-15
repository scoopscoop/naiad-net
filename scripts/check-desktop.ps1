<#
.SYNOPSIS
    Validate the Tauri desktop shell (ui/src-tauri) — fmt, clippy, compile.

.DESCRIPTION
    The shell is deliberately OUTSIDE the cargo workspace (root Cargo.toml
    `exclude = ["ui/src-tauri"]`), so `cargo clippy --workspace` and
    `cargo test --workspace` never see it. Before this script existed, a Rust
    error confined to ui/src-tauri/src could reach a release candidate: the
    only thing that compiled the shell was scripts/package-windows.ps1, which
    runs after a release tag (#304).

    Two artefacts must be staged before the shell will compile at all, and both
    directories are gitignored:

      ui/dist                       tauri.conf.json `frontendDist`. Missing it is
                                    a hard error from generate_context!, not a
                                    warning.
      target/<profile>/naiad.exe    the daemon. ui/src-tauri/build.rs copies it
                                    to binaries/naiad-<triple>.exe for
                                    `externalBin`; absent, it only prints a
                                    cargo:warning, so this script asserts the
                                    staged copy afterwards and fails hard. That
                                    is the same staging scripts/package-windows.ps1
                                    performs, by the same build.rs.

    Note build.rs reads the repo-root `target/<profile>/` by relative path, NOT
    $env:CARGO_TARGET_DIR. Overriding CARGO_TARGET_DIR makes the sidecar step
    silently miss; this script therefore builds and looks in the default location.

.PARAMETER Release
    Stage a --release daemon instead of a debug one, matching the packaging
    path exactly. Slower; the shell's own compilation does not depend on the
    sidecar's optimisation level, only on its presence at the expected path.

.PARAMETER SkipFrontend
    Reuse an existing ui/dist instead of rebuilding it. For callers that have
    just run `npm --prefix ui run build` themselves.

.NOTES
    Repo PowerShell conventions: $ErrorActionPreference = 'Stop'; native exe
    failures are detected via $LASTEXITCODE, not 2>&1.
#>

param(
    [switch]$Release,
    [switch]$SkipFrontend
)

$ErrorActionPreference = 'Stop'

$RepoRoot  = Split-Path -Parent $PSScriptRoot
$UiDir     = Join-Path $RepoRoot 'ui'
$ShellDir  = Join-Path $UiDir 'src-tauri'
$profileName = if ($Release) { 'release' } else { 'debug' }

if ($env:CARGO_TARGET_DIR) {
    Write-Host "WARNING: CARGO_TARGET_DIR is set ($env:CARGO_TARGET_DIR)." -ForegroundColor Yellow
    Write-Host '  ui/src-tauri/build.rs stages the sidecar from the repo-root target/ by' -ForegroundColor Yellow
    Write-Host '  relative path and will not see it there. Unset it for this check.' -ForegroundColor Yellow
}

# --- Stage the frontend bundle ----------------------------------------------

$dist = Join-Path $UiDir 'dist'
if ($SkipFrontend -and (Test-Path -LiteralPath $dist)) {
    Write-Host "==> reusing $dist" -ForegroundColor Cyan
} else {
    Write-Host '==> npm --prefix ui run build' -ForegroundColor Cyan
    & npm --prefix $UiDir run build
    if ($LASTEXITCODE -ne 0) { throw "ui build failed (exit $LASTEXITCODE)" }
}
if (-not (Test-Path -LiteralPath $dist)) { throw "frontendDist missing after build: $dist" }

# --- Stage the daemon sidecar -----------------------------------------------

$daemonExe = Join-Path $RepoRoot "target/$profileName/naiad.exe"
$buildArgs = @('build', '-p', 'naiad-cli')
if ($Release) { $buildArgs += '--release' }

Write-Host "==> cargo $($buildArgs -join ' ')" -ForegroundColor Cyan
Push-Location $RepoRoot
try {
    & cargo @buildArgs
    if ($LASTEXITCODE -ne 0) { throw "daemon build failed (exit $LASTEXITCODE)" }
} finally {
    Pop-Location
}
if (-not (Test-Path -LiteralPath $daemonExe)) { throw "daemon binary missing: $daemonExe" }

# --- fmt + clippy + compile the shell ---------------------------------------

Push-Location $ShellDir
try {
    Write-Host '==> cargo fmt --check (ui/src-tauri)' -ForegroundColor Cyan
    & cargo fmt --check
    if ($LASTEXITCODE -ne 0) { throw "desktop shell is not rustfmt-clean (exit $LASTEXITCODE)" }

    # clippy compiles, so this is the build coverage the issue asks for as well
    # as the lint. --all-targets picks up the lib, the bin and the build script.
    Write-Host '==> cargo clippy --all-targets -- -D warnings (ui/src-tauri)' -ForegroundColor Cyan
    & cargo clippy --all-targets -- -D warnings
    if ($LASTEXITCODE -ne 0) { throw "desktop shell failed clippy/compile (exit $LASTEXITCODE)" }
} finally {
    Pop-Location
}

# --- Assert the sidecar actually landed -------------------------------------
# build.rs only warns when the daemon is missing, and a cargo:warning does not
# fail a build. The packaging path needs this file to exist, so turn it into a
# hard failure here rather than at release time.

$triple  = 'x86_64-pc-windows-msvc'
$sidecar = Join-Path $ShellDir "binaries/naiad-$triple.exe"
if (-not (Test-Path -LiteralPath $sidecar)) {
    throw "sidecar was not staged at $sidecar - build.rs could not find $daemonExe"
}

Write-Host ''
Write-Host "Desktop shell OK: fmt, clippy (-D warnings) and compile clean; sidecar staged ($profileName)." -ForegroundColor Green
