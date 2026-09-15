//! Push long-operation progress onto the OS taskbar button (#281, #289).
//!
//! One job (maxim 17): turn a `(state, fraction)` pair into whatever the
//! platform's taskbar wants. Two real backends, one no-op:
//!
//! - **Windows** (`mod win`): `ITaskbarList3` over COM, cached per UI thread.
//! - **Linux** (`mod unity`): a `com.canonical.Unity.LauncherEntry` `Update`
//!   signal on the session bus (`zbus`), consumed by KDE Plasma's task
//!   manager and Dash-to-Dock-style docks. Identity is the desktop-file id
//!   (`APP_URI`, see `scripts/linux/`, ADR 0029), not a window handle.
//! - Every other platform: a no-op `Ok(())`.
//!
//! This crate exists separately from `ui/src-tauri` for a practical reason:
//! the Tauri shell cannot be compiled on the Linux dev box (gtk/webkit2gtk
//! dev libs, and mingw `windres` for a cross-check, are unavailable). This
//! crate has no Tauri dependency, so it both unit-tests natively and
//! cross-checks with:
//!
//! ```text
//! cargo check  -p naiad-taskbar --target x86_64-pc-windows-gnu
//! cargo clippy -p naiad-taskbar --target x86_64-pc-windows-gnu -- -D warnings
//! ```
//!
//! The Windows end-to-end check is manual, on Windows: start a tag pull,
//! minimize, watch the taskbar button. The Linux backend is verified here,
//! on this dev box, with real D-Bus traffic:
//!
//! ```text
//! cargo test -p naiad-taskbar                          # unit + tests/unity_bus.rs
//! cargo clippy -p naiad-taskbar --all-targets -- -D warnings
//! ```
//!
//! and manually end-to-end on a Plasma/GNOME session: `scripts/install-
//! desktop-entry.sh`, launch Naiad from the app menu (not `cargo run` — the
//! dock matches windows to the installed `.desktop` file), start a pull,
//! minimize, watch the task-manager/dock icon.

/// What the taskbar button should show. Mirrors the four `TBPF_*` states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    /// No bar at all.
    None,
    /// The "working, duration unknown" animation.
    Indeterminate,
    /// A real fraction.
    Normal,
    /// Red. Something failed and has not been acknowledged.
    Error,
}

/// Denominator handed to `SetProgressValue`. 1000 matches the UI's 3-decimal
/// quantisation of the fraction (`ui/src/lib/taskbar.ts`), so a value the UI
/// deduplicated is a value that would have painted the same pixel.
pub const PROGRESS_SCALE: u64 = 1000;

/// The Windows `TBPFLAG` code for a state.
///
/// `const fn` on purpose: `#[cfg(windows)]` const assertions pin these to
/// `windows_sys`' real `TBPF_*` values, which is what makes the Linux-only
/// unit tests below authoritative about the Windows constants.
pub const fn tbpf_code(state: ProgressState) -> i32 {
    match state {
        ProgressState::None => 0,          // TBPF_NOPROGRESS
        ProgressState::Indeterminate => 1, // TBPF_INDETERMINATE
        ProgressState::Normal => 2,        // TBPF_NORMAL
        ProgressState::Error => 4,         // TBPF_ERROR
    }
}

/// Parse the wire word the UI sends (`ui/src/lib/taskbar.ts`'s
/// `TaskbarState` union). Lives here rather than in the Tauri command so it
/// can be unit-tested; the shell crate does not compile on the dev box.
pub fn parse_state(s: &str) -> Option<ProgressState> {
    match s {
        "none" => Some(ProgressState::None),
        "indeterminate" => Some(ProgressState::Indeterminate),
        "normal" => Some(ProgressState::Normal),
        "error" => Some(ProgressState::Error),
        _ => None,
    }
}

/// Clamp to `0.0..=1.0`; non-finite input becomes `0.0`.
///
/// Not `f.clamp(0.0, 1.0)` alone: `clamp` would send `+inf` to `1.0`
/// instead of `0.0`, so non-finite values are filtered out first.
fn clamp01(f: f64) -> f64 {
    if !f.is_finite() {
        0.0
    } else {
        f.clamp(0.0, 1.0)
    }
}

/// `(completed, total)` for `SetProgressValue`, or `None` when the state
/// carries no value.
///
/// `Error` with no fraction yields a *full* bar — the conventional Windows
/// look for "this failed" — rather than an empty red sliver. That default
/// only applies when the caller omits the fraction: `Error` with an
/// explicit but non-finite fraction (e.g. `Some(f64::NAN)`) still goes
/// through `clamp01`, so it clamps to `0.0` (an empty bar), not `1.0`.
pub fn progress_units(state: ProgressState, fraction: Option<f64>) -> Option<(u64, u64)> {
    let f = match state {
        ProgressState::None | ProgressState::Indeterminate => return None,
        ProgressState::Normal => clamp01(fraction.unwrap_or(0.0)),
        ProgressState::Error => clamp01(fraction.unwrap_or(1.0)),
    };
    Some(((f * PROGRESS_SCALE as f64).round() as u64, PROGRESS_SCALE))
}

/// The three `LauncherEntry` keys Naiad drives. Always all three: a dock
/// keeps the last value it saw per key, so clearing must send every key
/// back to off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LauncherEntry {
    pub progress: f64,
    pub progress_visible: bool,
    pub urgent: bool,
}

/// `application://<desktop-file-id>` — must match the `.desktop` file the
/// dock matched to the window (see `scripts/linux/`, ADR 0029).
pub const APP_URI: &str = "application://app.naiad.desktop.desktop";

/// Map a `(state, fraction)` pair to the three `LauncherEntry` keys.
///
/// `Indeterminate` hides the bar (no partial-progress concept in the Unity
/// protocol) rather than pinning it at some fake fraction. `Error` with no
/// fraction is a full, urgent bar — the same "this failed" convention as the
/// Windows `TBPF_ERROR` default in [`progress_units`]. Reuses [`clamp01`],
/// so a non-finite fraction under `Normal`/`Error` becomes `0.0`, same rule.
pub fn launcher_entry(state: ProgressState, fraction: Option<f64>) -> LauncherEntry {
    match state {
        ProgressState::None | ProgressState::Indeterminate => LauncherEntry {
            progress: 0.0,
            progress_visible: false,
            urgent: false,
        },
        ProgressState::Normal => LauncherEntry {
            progress: clamp01(fraction.unwrap_or(0.0)),
            progress_visible: true,
            urgent: false,
        },
        ProgressState::Error => LauncherEntry {
            progress: clamp01(fraction.unwrap_or(1.0)),
            progress_visible: true,
            urgent: true,
        },
    }
}

/// Neither Windows nor Linux: nothing to talk to, so nothing to do.
/// Deliberately still `Ok(())` — callers must not treat "no taskbar" as an
/// error worth surfacing.
#[cfg(not(any(windows, target_os = "linux")))]
pub fn set_progress(
    _hwnd: isize,
    _state: ProgressState,
    _fraction: Option<f64>,
) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
pub use win::set_progress;

#[cfg(target_os = "linux")]
pub use unity::set_progress;

/// `com.canonical.Unity.LauncherEntry` `Update` signal emission (#289).
///
/// Public — not because the shell reaches into it (it only ever calls the
/// crate-level [`set_progress`]) but for the integration test
/// (`tests/unity_bus.rs`, which drives [`emit_update`] directly against a
/// private bus) and for diagnostics.
#[cfg(target_os = "linux")]
#[deny(unsafe_code)]
pub mod unity {
    use super::{LauncherEntry, ProgressState, launcher_entry};
    use std::collections::HashMap;
    use std::sync::OnceLock;
    use zbus::blocking::Connection;
    use zbus::zvariant::Value;

    /// No destination and no fixed sender: any object path is spec-legal for
    /// this signal (docks match on interface + member only), so one constant
    /// object path is fine.
    const OBJECT_PATH: &str = "/com/canonical/unity/launcherentry/naiad";
    const INTERFACE: &str = "com.canonical.Unity.LauncherEntry";
    const MEMBER: &str = "Update";

    /// Build the `sa{sv}` body and send the `Update` signal on `conn`.
    ///
    /// Takes the connection as a parameter (rather than reaching for the
    /// cached one) so the integration test can drive it against a private
    /// bus without going through [`connection`]'s process-wide cache.
    pub fn emit_update(conn: &Connection, entry: LauncherEntry) -> Result<(), String> {
        let mut props: HashMap<&str, Value<'_>> = HashMap::with_capacity(3);
        props.insert("progress", Value::F64(entry.progress));
        props.insert("progress-visible", Value::Bool(entry.progress_visible));
        props.insert("urgent", Value::Bool(entry.urgent));

        conn.emit_signal(
            None::<zbus::names::BusName<'_>>,
            OBJECT_PATH,
            INTERFACE,
            MEMBER,
            &(super::APP_URI, props),
        )
        .map_err(|e| format!("LauncherEntry Update failed: {e}"))
    }

    /// Sticky per-process connection cache — mirrors the Windows `Slot`: a
    /// missing session bus is a per-process fact, and the shell calls
    /// `set_progress` up to ~5 times a second, so a failed connect must not
    /// be retried on every call.
    static CONN: OnceLock<Result<Connection, String>> = OnceLock::new();

    fn connection() -> Result<&'static Connection, String> {
        CONN.get_or_init(|| Connection::session().map_err(|e| format!("session bus: {e}")))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Push `state`/`fraction` at the dock via a `LauncherEntry` `Update`
    /// signal on the session bus.
    ///
    /// `_handle` is unused on Linux: identity here is the desktop-file id
    /// baked into [`super::APP_URI`], not a window handle — a dock matches
    /// the signal's `app_uri` to the `.desktop` file it already associated
    /// with the window (see `scripts/linux/`, ADR 0029), not to any
    /// per-window identifier.
    pub fn set_progress(
        _handle: isize,
        state: ProgressState,
        fraction: Option<f64>,
    ) -> Result<(), String> {
        emit_update(connection()?, launcher_entry(state, fraction))
    }
}

#[cfg(windows)]
mod win {
    use super::{ProgressState, progress_units, tbpf_code};
    use core::ffi::c_void;
    use std::cell::RefCell;

    use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows_sys::Win32::UI::Shell::{
        TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TaskbarList,
    };
    use windows_sys::core::{GUID, HRESULT, IUnknown_Vtbl};

    // The platform-neutral codes in `tbpf_code` are what the Linux unit tests
    // assert. These four lines are what make those assertions mean something:
    // a mismatch fails `cargo check --target x86_64-pc-windows-gnu`.
    const _: () = assert!(tbpf_code(ProgressState::None) == TBPF_NOPROGRESS);
    const _: () = assert!(tbpf_code(ProgressState::Indeterminate) == TBPF_INDETERMINATE);
    const _: () = assert!(tbpf_code(ProgressState::Normal) == TBPF_NORMAL);
    const _: () = assert!(tbpf_code(ProgressState::Error) == TBPF_ERROR);

    /// `IID_ITaskbarList3` — {ea1afb91-9e28-4b86-90e9-9e9f8a5eefaf}.
    /// Hand-declared: windows-sys ships no COM interfaces, so there is no
    /// vendor constant to borrow. Transcribed from `shobjidl_core.h` (and
    /// cross-checked against the `windows` crate's `define_interface!`).
    const IID_ITASKBARLIST3: GUID = GUID::from_u128(0xea1afb91_9e28_4b86_90e9_9e9f8a5eefaf);

    /// The first eleven slots of `ITaskbarList3`'s vtable, in ABI order:
    ///
    /// ```text
    ///   IUnknown      0 QueryInterface  1 AddRef  2 Release
    ///   ITaskbarList  3 HrInit  4 AddTab  5 DeleteTab  6 ActivateTab  7 SetActiveAlt
    ///   ITaskbarList2 8 MarkFullscreenWindow
    ///   ITaskbarList3 9 SetProgressValue  10 SetProgressState  (…12 more, unused)
    /// ```
    ///
    /// Slots we never call are `usize` placeholders — the same technique the
    /// `windows` crate uses for feature-gated-out slots. The struct stops at
    /// slot 10; the later slots are never read, so its being short of the
    /// real vtable is fine.
    #[repr(C)]
    #[allow(dead_code)] // placeholder slots exist for ABI layout only, never read
    struct ITaskbarList3Vtbl {
        base: IUnknown_Vtbl,
        hr_init: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        add_tab: usize,
        delete_tab: usize,
        activate_tab: usize,
        set_active_alt: usize,
        mark_fullscreen_window: usize,
        set_progress_value:
            unsafe extern "system" fn(*mut c_void, *mut c_void, u64, u64) -> HRESULT,
        set_progress_state: unsafe extern "system" fn(*mut c_void, *mut c_void, i32) -> HRESULT,
    }

    /// An owned `ITaskbarList3`. Holds a raw pointer, so it is `!Send`/`!Sync`
    /// — the type system enforces the "UI thread only" rule the module doc
    /// claims (see the `TASKBAR` thread-local below).
    struct Taskbar(*mut c_void);

    impl Taskbar {
        fn vtbl(&self) -> &ITaskbarList3Vtbl {
            // SAFETY: `self.0` is a live ITaskbarList3 from CoCreateInstance;
            // the first word of a COM object is its vtable pointer.
            unsafe { &**(self.0 as *mut *mut ITaskbarList3Vtbl) }
        }

        fn set_state(&self, hwnd: *mut c_void, code: i32) -> HRESULT {
            // SAFETY: live interface, valid slot, `hwnd` is opaque to us.
            unsafe { (self.vtbl().set_progress_state)(self.0, hwnd, code) }
        }

        fn set_value(&self, hwnd: *mut c_void, completed: u64, total: u64) -> HRESULT {
            // SAFETY: as above.
            unsafe { (self.vtbl().set_progress_value)(self.0, hwnd, completed, total) }
        }
    }

    impl Drop for Taskbar {
        fn drop(&mut self) {
            // SAFETY: balanced against the implicit AddRef from CoCreateInstance.
            unsafe { (self.vtbl().base.Release)(self.0) };
        }
    }

    enum Slot {
        Untried,
        /// Sticky. A machine where the shell object cannot be created must not
        /// retry `CoCreateInstance` five times a second, forever.
        Unavailable,
        Ready(Taskbar),
    }

    thread_local! {
        static TASKBAR: RefCell<Slot> = const { RefCell::new(Slot::Untried) };
    }

    fn create() -> Result<Taskbar, String> {
        // The main (event-loop) thread is already an STA — tao/wry put it
        // there for WebView2 — so this is normally S_FALSE. S_OK means we
        // initialised it; RPC_E_CHANGED_MODE means the thread is an MTA,
        // which an in-proc shell object tolerates. All three: carry on.
        //
        // There is deliberately NO CoUninitialize anywhere in this module.
        // The process's main apartment belongs to tao/wry for the lifetime of
        // the app; tearing it down would break the webview. The interface is
        // released by `Drop` and the apartment dies with the process.
        // SAFETY: no pointers in, return value inspected.
        let hr = unsafe { CoInitializeEx(core::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        if hr != S_OK && hr != S_FALSE && hr != RPC_E_CHANGED_MODE {
            return Err(format!("CoInitializeEx failed: 0x{hr:08x}"));
        }

        let mut ptr: *mut c_void = core::ptr::null_mut();
        // SAFETY: CLSID/IID are valid statics; `ptr` is a valid out-param.
        let hr = unsafe {
            CoCreateInstance(
                &TaskbarList,
                core::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_ITASKBARLIST3,
                &mut ptr,
            )
        };
        if hr != S_OK || ptr.is_null() {
            return Err(format!("CoCreateInstance(TaskbarList) failed: 0x{hr:08x}"));
        }

        let tb = Taskbar(ptr);
        // Required by the interface contract: HrInit must be the first call.
        // SAFETY: live interface, slot 3.
        let hr = unsafe { (tb.vtbl().hr_init)(tb.0) };
        if hr != S_OK {
            return Err(format!("ITaskbarList3::HrInit failed: 0x{hr:08x}"));
        }
        Ok(tb)
    }

    /// Push `state`/`fraction` at the taskbar button for `hwnd`.
    ///
    /// **Must be called on the UI (event-loop) thread.** The `ITaskbarList3`
    /// is cached per thread; calling from elsewhere is memory-safe but would
    /// create a second instance in a second apartment.
    pub fn set_progress(
        hwnd: isize,
        state: ProgressState,
        fraction: Option<f64>,
    ) -> Result<(), String> {
        // `try_with`, not `with`: during thread-local-storage teardown (the
        // thread is exiting) `with` would panic with `AccessError`. There is
        // nothing useful to do with a progress update on a dying thread, so
        // that case is silently `Ok(())` too.
        TASKBAR
            .try_with(|cell| {
                // `try_borrow_mut`, not `borrow_mut`: the COM calls below can
                // pump sent messages (`SetProgressValue` blocks in
                // `SendMessage` to explorer's tray window). If the window
                // proc re-enters `set_progress` on this same thread while
                // that wait is outstanding (e.g. a sent `WM_CLOSE`), a plain
                // `borrow_mut` would panic with `BorrowMutError` inside an
                // `extern "system"` callback — which aborts the process. A
                // failed re-entrant borrow is instead reported as an `Err`
                // and dropped; the outer call still owns the borrow and will
                // finish normally.
                let Ok(mut slot) = cell.try_borrow_mut() else {
                    return Err("taskbar progress: re-entered".to_string());
                };
                if matches!(*slot, Slot::Untried) {
                    *slot = match create() {
                        Ok(tb) => Slot::Ready(tb),
                        Err(e) => {
                            // One attempt, one message, then silence: this
                            // call returns the Err (logged once by the
                            // caller); every later call on this thread finds
                            // `Slot::Unavailable` and returns `Ok(())`
                            // rather than re-logging at the caller's ~5/s
                            // rate forever.
                            *slot = Slot::Unavailable;
                            return Err(e);
                        }
                    };
                }
                let tb = match &*slot {
                    Slot::Ready(tb) => tb,
                    Slot::Unavailable => return Ok(()),
                    Slot::Untried => unreachable!("just set above"),
                };

                let hwnd = hwnd as *mut c_void;

                // State FIRST, then value. `SetProgressValue` forces the
                // state to TBPF_NORMAL unless the current state is ERROR or
                // PAUSED, so setting ERROR first is what keeps the bar red.
                let hr = tb.set_state(hwnd, tbpf_code(state));
                if hr != S_OK {
                    return Err(format!("SetProgressState failed: 0x{hr:08x}"));
                }
                if let Some((completed, total)) = progress_units(state, fraction) {
                    let hr = tb.set_value(hwnd, completed, total);
                    if hr != S_OK {
                        return Err(format!("SetProgressValue failed: 0x{hr:08x}"));
                    }
                }
                Ok(())
            })
            .unwrap_or(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_state_accepts_the_four_wire_words() {
        assert_eq!(parse_state("none"), Some(ProgressState::None));
        assert_eq!(
            parse_state("indeterminate"),
            Some(ProgressState::Indeterminate)
        );
        assert_eq!(parse_state("normal"), Some(ProgressState::Normal));
        assert_eq!(parse_state("error"), Some(ProgressState::Error));
    }

    #[test]
    fn parse_state_rejects_anything_else() {
        for bad in ["", "NORMAL", "Normal", "paused", "nope", " normal"] {
            assert_eq!(parse_state(bad), None, "{bad:?} must not parse");
        }
    }

    /// Pinned to the real `TBPF_*` values by `const _: () = assert!(…)` in
    /// the `#[cfg(windows)]` module — see Task 2 / spec §7.6.
    #[test]
    fn tbpf_codes_match_the_windows_constants() {
        assert_eq!(tbpf_code(ProgressState::None), 0);
        assert_eq!(tbpf_code(ProgressState::Indeterminate), 1);
        assert_eq!(tbpf_code(ProgressState::Normal), 2);
        assert_eq!(tbpf_code(ProgressState::Error), 4);
    }

    #[test]
    fn valueless_states_produce_no_units() {
        assert_eq!(progress_units(ProgressState::None, Some(0.5)), None);
        assert_eq!(
            progress_units(ProgressState::Indeterminate, Some(0.5)),
            None
        );
    }

    #[test]
    fn normal_scales_the_fraction_to_the_progress_scale() {
        assert_eq!(
            progress_units(ProgressState::Normal, Some(0.0)),
            Some((0, 1000))
        );
        assert_eq!(
            progress_units(ProgressState::Normal, Some(0.5)),
            Some((500, 1000))
        );
        assert_eq!(
            progress_units(ProgressState::Normal, Some(1.0)),
            Some((1000, 1000))
        );
        // The UI quantises to 3dp; 0.267 is what example 4 of spec §3.3 sends.
        assert_eq!(
            progress_units(ProgressState::Normal, Some(0.267)),
            Some((267, 1000))
        );
        // spec §10.2: rounding is half-away-from-zero, not banker's/half-to-
        // even — 0.2665 * 1000 == 266.5 exactly, which must round to 267.
        assert_eq!(
            progress_units(ProgressState::Normal, Some(0.2665)),
            Some((267, 1000))
        );
    }

    #[test]
    fn normal_without_a_fraction_is_empty_not_full() {
        assert_eq!(progress_units(ProgressState::Normal, None), Some((0, 1000)));
    }

    #[test]
    fn error_without_a_fraction_is_a_full_red_bar() {
        assert_eq!(
            progress_units(ProgressState::Error, None),
            Some((1000, 1000))
        );
    }

    #[test]
    fn error_honours_a_fraction_when_it_has_one() {
        assert_eq!(
            progress_units(ProgressState::Error, Some(0.25)),
            Some((250, 1000))
        );
    }

    /// `Error + None` defaults to a full bar (see the doc comment on
    /// `progress_units`); `Error + Some(NaN)` is an *explicit* non-finite
    /// fraction, which `clamp01` sends to `0.0`, not `1.0`. The two must not
    /// be conflated.
    #[test]
    fn error_with_an_explicit_nan_is_empty_not_full() {
        assert_eq!(
            progress_units(ProgressState::Error, Some(f64::NAN)),
            Some((0, 1000))
        );
        assert_eq!(
            progress_units(ProgressState::Error, None),
            Some((1000, 1000))
        );
    }

    #[test]
    fn out_of_range_and_non_finite_fractions_are_clamped() {
        assert_eq!(
            progress_units(ProgressState::Normal, Some(-1.0)),
            Some((0, 1000))
        );
        assert_eq!(
            progress_units(ProgressState::Normal, Some(2.0)),
            Some((1000, 1000))
        );
        assert_eq!(
            progress_units(ProgressState::Normal, Some(f64::NAN)),
            Some((0, 1000))
        );
        assert_eq!(
            progress_units(ProgressState::Normal, Some(f64::INFINITY)),
            Some((0, 1000))
        );
        assert_eq!(
            progress_units(ProgressState::Normal, Some(f64::NEG_INFINITY)),
            Some((0, 1000))
        );
    }

    /// The scale is one decision recorded in two places (here and the UI's
    /// 3dp rounding). Pin it so a change has to be deliberate.
    #[test]
    fn progress_scale_matches_the_uis_quantisation() {
        assert_eq!(PROGRESS_SCALE, 1000);
    }

    #[test]
    fn launcher_entry_none_is_off() {
        assert_eq!(
            launcher_entry(ProgressState::None, Some(0.5)),
            LauncherEntry {
                progress: 0.0,
                progress_visible: false,
                urgent: false,
            }
        );
    }

    /// User decision: indeterminate hides the bar rather than pinning it at
    /// a fake fraction — the Unity protocol has no "unknown duration" state.
    #[test]
    fn launcher_entry_indeterminate_hides_the_bar() {
        assert_eq!(
            launcher_entry(ProgressState::Indeterminate, Some(0.5)),
            LauncherEntry {
                progress: 0.0,
                progress_visible: false,
                urgent: false,
            }
        );
    }

    #[test]
    fn launcher_entry_normal_shows_the_fraction() {
        assert_eq!(
            launcher_entry(ProgressState::Normal, Some(0.25)),
            LauncherEntry {
                progress: 0.25,
                progress_visible: true,
                urgent: false,
            }
        );
    }

    #[test]
    fn launcher_entry_normal_without_a_fraction_is_empty_not_full() {
        assert_eq!(
            launcher_entry(ProgressState::Normal, None),
            LauncherEntry {
                progress: 0.0,
                progress_visible: true,
                urgent: false,
            }
        );
    }

    #[test]
    fn launcher_entry_error_without_a_fraction_is_a_full_urgent_bar() {
        assert_eq!(
            launcher_entry(ProgressState::Error, None),
            LauncherEntry {
                progress: 1.0,
                progress_visible: true,
                urgent: true,
            }
        );
    }

    #[test]
    fn launcher_entry_error_honours_a_fraction_when_it_has_one() {
        assert_eq!(
            launcher_entry(ProgressState::Error, Some(0.75)),
            LauncherEntry {
                progress: 0.75,
                progress_visible: true,
                urgent: true,
            }
        );
    }

    /// Mirrors `progress_units`' NaN rule: NaN is filtered to `0.0` by
    /// `clamp01`, not defaulted to the "no fraction" behaviour.
    #[test]
    fn launcher_entry_nan_clamps_to_zero_under_normal_and_error() {
        assert_eq!(
            launcher_entry(ProgressState::Normal, Some(f64::NAN)),
            LauncherEntry {
                progress: 0.0,
                progress_visible: true,
                urgent: false,
            }
        );
        assert_eq!(
            launcher_entry(ProgressState::Error, Some(f64::NAN)),
            LauncherEntry {
                progress: 0.0,
                progress_visible: true,
                urgent: true,
            }
        );
    }

    #[test]
    fn launcher_entry_overshoot_clamps_to_the_unit_range() {
        assert_eq!(
            launcher_entry(ProgressState::Normal, Some(-1.0)),
            LauncherEntry {
                progress: 0.0,
                progress_visible: true,
                urgent: false,
            }
        );
        assert_eq!(
            launcher_entry(ProgressState::Normal, Some(2.0)),
            LauncherEntry {
                progress: 1.0,
                progress_visible: true,
                urgent: false,
            }
        );
    }

    /// #281 G5: builds with no taskbar backend at all must be inert. Linux
    /// has a real backend now (`mod unity`), so it is excluded here — its
    /// mapping is covered by the `launcher_entry` tests above and its wire
    /// behaviour by `tests/unity_bus.rs`.
    #[cfg(not(any(windows, target_os = "linux")))]
    #[test]
    fn set_progress_is_a_no_op_off_windows() {
        for state in [
            ProgressState::None,
            ProgressState::Indeterminate,
            ProgressState::Normal,
            ProgressState::Error,
        ] {
            assert!(set_progress(0, state, Some(0.5)).is_ok());
            assert!(set_progress(12345, state, None).is_ok());
        }
    }
}
