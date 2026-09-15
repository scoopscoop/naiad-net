//! Integration test for `naiad_taskbar::unity::emit_update` (#289): a private
//! `dbus-daemon` stands in for the session bus, a listener subscribes with the
//! same match rule a dock would use, `emit_update` sends, and the test asserts
//! the signal that arrives is the real `com.canonical.Unity.LauncherEntry`
//! `Update` wire shape.
//!
//! Linux-only: the whole file is a no-op elsewhere.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use naiad_taskbar::{APP_URI, ProgressState, launcher_entry};
use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator, connection::Builder};
use zbus::message::Type as MessageType;
use zbus::zvariant::OwnedValue;

/// Owns the private `dbus-daemon` child process; kills it on drop so a
/// panicking assertion still cleans up the bus rather than leaking it.
struct PrivateBus {
    child: Child,
    address: String,
}

impl PrivateBus {
    /// Spawn a private session bus in `dir` and return once its address line
    /// has been read from stdout.
    fn spawn(dir: &std::path::Path) -> Self {
        let sock_path = dir.join("bus");
        let child = Command::new("dbus-daemon")
            .arg("--session")
            .arg("--nofork")
            .arg("--nopidfile")
            .arg("--print-address=1")
            .arg(format!(
                "--address=unix:path={}",
                sock_path.to_str().expect("tmp path is valid UTF-8")
            ))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon is on PATH (probed by caller before spawning)");

        // Wrap the child into `Self` immediately, before anything that can
        // panic (the address read below): `Child::drop` does not kill the
        // process, so a bare local here would leak a live dbus-daemon on a
        // failed read or an empty address line. From this point on, `Drop`
        // covers it.
        let mut bus = Self {
            child,
            address: String::new(),
        };

        use std::io::{BufRead, BufReader};
        let stdout = bus.child.stdout.take().expect("stdout was piped");
        let mut reader = BufReader::new(stdout);
        let mut address = String::new();
        reader
            .read_line(&mut address)
            .expect("dbus-daemon printed its address line");
        let address = address.trim().to_string();
        assert!(
            !address.is_empty(),
            "dbus-daemon did not print a bus address"
        );

        bus.address = address;
        bus
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Read exactly one message from `iter`, bounded to 5s so a broken bus (or a
/// bug that never sends) fails the test instead of hanging the suite.
fn recv_one(iter: MessageIterator) -> zbus::Result<zbus::message::Message> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut iter = iter;
        let msg = iter.next().expect("stream did not end");
        let _ = tx.send(msg);
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("no LauncherEntry Update arrived within 5s")
}

fn listener_iterator(conn: &Connection) -> MessageIterator {
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("com.canonical.Unity.LauncherEntry")
        .expect("interface name is valid")
        .member("Update")
        .expect("member name is valid")
        .build();
    MessageIterator::for_match_rule(rule, conn, None).expect("match rule registration succeeds")
}

type UpdateBody = (String, HashMap<String, OwnedValue>);

fn deserialize_update(msg: &zbus::message::Message) -> UpdateBody {
    msg.body()
        .deserialize::<UpdateBody>()
        .expect("Update body deserializes as (s, a{sv})")
}

fn f64_of(props: &HashMap<String, OwnedValue>, key: &str) -> f64 {
    f64::try_from(
        props
            .get(key)
            .unwrap_or_else(|| panic!("missing {key}"))
            .clone(),
    )
    .unwrap_or_else(|_| panic!("{key} is not a double"))
}

fn bool_of(props: &HashMap<String, OwnedValue>, key: &str) -> bool {
    bool::try_from(
        props
            .get(key)
            .unwrap_or_else(|| panic!("missing {key}"))
            .clone(),
    )
    .unwrap_or_else(|_| panic!("{key} is not a bool"))
}

#[test]
fn emit_update_round_trips_over_a_real_bus() {
    if Command::new("dbus-daemon")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_err()
    {
        println!("skipping: dbus-daemon not found");
        return;
    }

    let tmp = tempfile::tempdir().expect("can create a scratch dir for the private bus socket");
    let bus = PrivateBus::spawn(tmp.path());

    let listener = Builder::address(bus.address.as_str())
        .expect("valid address")
        .build()
        .expect("listener connects to the private bus");
    let sender = Builder::address(bus.address.as_str())
        .expect("valid address")
        .build()
        .expect("sender connects to the private bus");

    // Case 1: Normal, 0.25 -> progress on, urgent off.
    {
        let iter = listener_iterator(&listener);
        naiad_taskbar::unity::emit_update(
            &sender,
            launcher_entry(ProgressState::Normal, Some(0.25)),
        )
        .expect("emit_update succeeds");
        let msg = recv_one(iter).expect("message received without error");
        let (app_uri, props) = deserialize_update(&msg);
        assert_eq!(app_uri, APP_URI);
        assert_eq!(props.len(), 3, "exactly the three driven keys: {props:?}");
        assert_eq!(f64_of(&props, "progress"), 0.25);
        assert!(bool_of(&props, "progress-visible"));
        assert!(!bool_of(&props, "urgent"));
    }

    // Case 2: Error, no fraction -> full bar, urgent.
    {
        let iter = listener_iterator(&listener);
        naiad_taskbar::unity::emit_update(&sender, launcher_entry(ProgressState::Error, None))
            .expect("emit_update succeeds");
        let msg = recv_one(iter).expect("message received without error");
        let (app_uri, props) = deserialize_update(&msg);
        assert_eq!(app_uri, APP_URI);
        assert_eq!(f64_of(&props, "progress"), 1.0);
        assert!(bool_of(&props, "progress-visible"));
        assert!(bool_of(&props, "urgent"));
    }

    // Case 3: None -> everything back off.
    {
        let iter = listener_iterator(&listener);
        naiad_taskbar::unity::emit_update(&sender, launcher_entry(ProgressState::None, None))
            .expect("emit_update succeeds");
        let msg = recv_one(iter).expect("message received without error");
        let (app_uri, props) = deserialize_update(&msg);
        assert_eq!(app_uri, APP_URI);
        assert_eq!(f64_of(&props, "progress"), 0.0);
        assert!(!bool_of(&props, "progress-visible"));
        assert!(!bool_of(&props, "urgent"));
    }
}
