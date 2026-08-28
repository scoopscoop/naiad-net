//! Interpreter runtime resolution for `[entry].runtime` manifests.
//!
//! A manifest that declares `runtime = "python"` does not name an interpreter
//! command — the host resolves one. Resolution *verifies* each candidate by
//! actually executing a canary snippet, because mere spawn success proves
//! nothing: on Windows, `python3` frequently resolves to the Microsoft Store
//! alias stub, which spawns fine, prints an install prompt, and exits non-zero.
//! A candidate only counts if it runs the canary and reports Python 3.
//!
//! The first working interpreter is cached for the life of the process
//! (failures are not cached, so installing Python takes effect on the next
//! spawn attempt without a daemon restart).
//!
//! The `runtime` string is designed to grow: a future `"python@3.12"` form can
//! add version pinning (and eventually a managed interpreter) without another
//! manifest migration.

use std::process::Command;
use std::sync::OnceLock;

/// A runtime a plugin can declare in `[entry].runtime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runtime {
    /// CPython 3.x, resolved from the host at spawn time.
    Python,
}

impl Runtime {
    /// Parse a manifest `runtime` string. Returns `None` for unknown values.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "python" => Some(Self::Python),
            _ => None,
        }
    }

    /// The manifest spelling of this runtime.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Python => "python",
        }
    }

    /// Map a legacy bare `exec` argv0 to the runtime it names, so existing
    /// manifests written as `exec = ["python3", "entry.py"]` get the same
    /// verified resolution as `runtime = "python"` without being edited.
    #[must_use]
    pub fn from_legacy_argv0(argv0: &str) -> Option<Self> {
        match argv0 {
            "python3" | "python" | "py" => Some(Self::Python),
            _ => None,
        }
    }
}

/// Canary executed to verify a candidate is a real Python 3. The marker string
/// guards against lookalikes that exit 0 without being Python (and against
/// Python 2, which would print a `2.x` version).
const PY_CANARY: &str = "import sys; print('naiad-runtime-ok %d.%d' % sys.version_info[:2])";
const PY_MARKER: &str = "naiad-runtime-ok 3.";

/// Candidate argv prefixes for Python, in preference order. On Windows the
/// `py` launcher goes first: it is the one entry point the python.org
/// installer always provides, and it is never shadowed by the Store stub.
fn python_candidates() -> Vec<Vec<String>> {
    let mut v: Vec<Vec<String>> = Vec::new();
    if cfg!(windows) {
        v.push(vec!["py".into(), "-3".into()]);
    }
    v.push(vec!["python3".into()]);
    v.push(vec!["python".into()]);
    v
}

/// Run `candidate -c <canary>` and return the reported `major.minor` version
/// if it is a working Python 3.
fn verify_python(candidate: &[String]) -> Option<String> {
    let out = Command::new(&candidate[0])
        .args(&candidate[1..])
        .arg("-c")
        .arg(PY_CANARY)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().find(|l| l.starts_with(PY_MARKER))?;
    Some(
        line.trim_start_matches("naiad-runtime-ok ")
            .trim()
            .to_owned(),
    )
}

/// Probe `candidates` in order; first verified interpreter wins.
fn probe_first(candidates: &[Vec<String>]) -> Option<(Vec<String>, String)> {
    candidates
        .iter()
        .find_map(|c| verify_python(c).map(|v| (c.clone(), v)))
}

/// The cached working Python interpreter (argv prefix, version). Success only:
/// a failed probe is retried on the next call.
static PYTHON_OK: OnceLock<(Vec<String>, String)> = OnceLock::new();

/// Resolve a working interpreter argv prefix for `rt`.
///
/// # Errors
/// Returns a human-readable message naming every candidate tried when no
/// working interpreter is found.
pub fn resolve(rt: Runtime) -> Result<(Vec<String>, String), String> {
    match rt {
        Runtime::Python => {
            if let Some(hit) = PYTHON_OK.get() {
                return Ok(hit.clone());
            }
            let candidates = python_candidates();
            match probe_first(&candidates) {
                Some(hit) => {
                    tracing::info!(
                        target: "plugin",
                        interpreter = ?hit.0,
                        version = %hit.1,
                        "resolved python runtime"
                    );
                    let _ = PYTHON_OK.set(hit.clone());
                    Ok(hit)
                }
                None => Err(format!(
                    "no working Python 3 interpreter found (tried: {}); install \
                     Python or set an explicit `[entry].exec` in the manifest",
                    candidates
                        .iter()
                        .map(|c| c.join(" "))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }
    }
}

/// True when a working Python 3 interpreter is resolvable on this host.
///
/// Test suites with Python-based fixtures should gate on this rather than
/// spawning `python3 --version` themselves: the Store stub passes a bare
/// spawn check and then fails every fixture.
#[must_use]
pub fn python_available() -> bool {
    resolve(Runtime::Python).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_known_and_unknown() {
        assert_eq!(Runtime::parse("python"), Some(Runtime::Python));
        assert_eq!(Runtime::parse("python3"), None);
        assert_eq!(Runtime::parse("node"), None);
        assert_eq!(Runtime::parse(""), None);
    }

    #[test]
    fn legacy_argv0_mapping() {
        for a in ["python3", "python", "py"] {
            assert_eq!(Runtime::from_legacy_argv0(a), Some(Runtime::Python), "{a}");
        }
        assert_eq!(Runtime::from_legacy_argv0("node"), None);
        assert_eq!(Runtime::from_legacy_argv0("./python3"), None);
    }

    #[test]
    fn candidate_order_prefers_launcher_on_windows() {
        let c = python_candidates();
        if cfg!(windows) {
            assert_eq!(c[0], vec!["py".to_string(), "-3".to_string()]);
        } else {
            assert_eq!(c[0], vec!["python3".to_string()]);
        }
        // `python` is always the last resort.
        assert_eq!(c.last().unwrap(), &vec!["python".to_string()]);
    }

    #[test]
    fn verify_rejects_missing_binary() {
        assert_eq!(
            verify_python(&["definitely-not-a-python-1b2c3".into()]),
            None
        );
    }

    #[test]
    fn probe_first_skips_broken_candidates() {
        // All-bogus list resolves to nothing (and must not panic).
        let bogus = vec![
            vec!["no-such-interp-a".to_string()],
            vec!["no-such-interp-b".to_string()],
        ];
        assert_eq!(probe_first(&bogus), None);
    }

    #[test]
    fn resolve_matches_probe_of_real_candidates() {
        // Whatever the host has, resolve() and a direct probe must agree; when
        // a real Python exists the resolved version is 3.x.
        match resolve(Runtime::Python) {
            Ok((argv, version)) => {
                assert!(!argv.is_empty());
                assert!(version.starts_with('3'), "version {version:?}");
                assert!(python_available());
            }
            Err(msg) => {
                assert!(msg.contains("no working Python 3"), "{msg}");
                assert!(!python_available());
            }
        }
    }
}
