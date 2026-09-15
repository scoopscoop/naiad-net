use std::{env, fs, path::PathBuf};

/// Commands defined by this app (mirrors `generate_handler!` in `lib.rs`).
/// Declaring them autogenerates `allow-<command>` permissions that
/// `capabilities/default.json` grants. Without an app manifest Tauri denies
/// every app command on the daemon-served remote origin the main window loads
/// from, while still allowing them on the local loading page.
const APP_COMMANDS: &[&str] = &[
    "daemon_state",
    "load_view_state",
    "save_inspector_collapsed",
    "save_tile",
    "set_taskbar_progress",
];

fn main() {
    // Sidecar first: `tauri_build::try_build` panics outright when the
    // `externalBin` file is absent, and its message ("resource path
    // `binaries\naiad-...exe` doesn't exist") says nothing about what to run.
    // Staging before that call means a clean checkout either succeeds or fails
    // with the actionable message below (#304).
    stage_sidecar();
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(APP_COMMANDS)),
    )
    .expect("tauri-build");
}

/// Copy the workspace-built `naiad` binary to `binaries/naiad-<target-triple>`
/// (with the platform exe suffix) so Tauri can bundle it as a sidecar. The
/// workspace `target/<profile>/` dir is two levels up from this crate
/// (`ui/src-tauri/` -> repo root) because the shell crate is excluded from the
/// workspace and shares the repo-root target only by relative path.
///
/// Note this reads the repo-root `target/` by relative path and ignores
/// `CARGO_TARGET_DIR`; a caller that redirects the target dir must stage the
/// sidecar itself, as `scripts/package-windows.ps1` does.
///
/// Missing daemon is fatal, not a warning: `tauri_build::try_build` would panic
/// a moment later anyway, and it does so without saying what to build (#304).
fn stage_sidecar() {
    let triple = env::var("TARGET").expect("TARGET set by cargo");
    let profile = env::var("PROFILE").expect("PROFILE set by cargo"); // debug | release
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let exe = if cfg!(windows) { ".exe" } else { "" };

    let src = manifest
        .join("..")
        .join("..")
        .join("target")
        .join(&profile)
        .join(format!("naiad{exe}"));
    let bin_dir = manifest.join("binaries");
    let dst = bin_dir.join(format!("naiad-{triple}{exe}"));

    fs::create_dir_all(&bin_dir).expect("create binaries/ dir");
    if !src.exists() {
        let release_flag = if profile == "release" {
            " --release"
        } else {
            ""
        };
        panic!(
            "naiad sidecar not found at {}. Build the daemon at the repo root \
             first: `cargo build -p naiad-cli{}` (or run `just check-desktop`, \
             which stages this for you).",
            src.display(),
            release_flag,
        );
    }
    fs::copy(&src, &dst).expect("copy naiad sidecar");
    println!("cargo:rerun-if-changed={}", src.display());
}
