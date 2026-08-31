#!/usr/bin/env python3
"""
Naiad fixture plugin — stdlib only, no network.

Misbehaviour knobs (env vars):

  FIXTURE_CRASH_ON=handshake   crash (sys.exit(1)) before responding to initialize
  FIXTURE_CRASH_ON=tags_for    crash when a tags_for request arrives
  FIXTURE_HANG=1               hang immediately (before reading stdin at all)
  FIXTURE_HANG_TAGS_FOR=1      hang when a tags_for request arrives
  FIXTURE_STRAY_STDOUT=1       emit a non-JSON line to stdout before anything else
  FIXTURE_OVERSIZE_LINE=1      send a line larger than 1 MiB after the handshake
  FIXTURE_BAD_JSON=1           send malformed JSON after the handshake
  FIXTURE_BAD_CAPS=1           declare wrong capabilities in the handshake response
  FIXTURE_WRONG_ID=1           declare wrong plugin_id in the handshake response
  FIXTURE_WRONG_PROTOCOL=1     declare protocol_major=99 in the handshake response
  FIXTURE_BULK_ERROR=1         in bulk_import, emit one batch then a terminal error
  FIXTURE_BULK_DIE=1           in bulk_import, emit one batch then exit (die mid-stream)
  FIXTURE_IGNORE_SHUTDOWN=1    never exit: ignore the shutdown request AND stdin EOF
                               (drives the SIGTERM→SIGKILL force-kill ladder)
  FIXTURE_EXIT_AFTER_TAGS_FOR=1  answer one tags_for normally, then exit — so the
                               host holds a `Live` handle to an already-dead child
  FIXTURE_ECHO_SETTINGS=1      on tags_for, return the settings received in the
                               initialize handshake as `setting_<key>_<value>`
                               tags — lets a test assert resolved settings and
                               secrets actually reach the child over the pipe
"""

import json
import os
import sys
import time

MAX_LINE = 1024 * 1024  # 1 MiB


def write(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def main():
    # ── Immediate knobs (before reading any stdin) ────────────────────────────
    if os.environ.get("FIXTURE_HANG") == "1":
        time.sleep(9999)
        return

    if os.environ.get("FIXTURE_STRAY_STDOUT") == "1":
        # Emit non-JSON garbage to stdout — protocol violation.
        sys.stdout.write("this is not json and will confuse the host\n")
        sys.stdout.flush()
        time.sleep(9999)
        return

    if os.environ.get("FIXTURE_CRASH_ON") == "handshake":
        sys.exit(1)

    # ── Read initialize request ───────────────────────────────────────────────
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)

    try:
        req = json.loads(line)
    except json.JSONDecodeError:
        sys.exit(1)

    if req.get("method") != "initialize":
        sys.exit(1)

    req_id = req.get("id", 0)

    # Capture the settings delivered in the handshake so FIXTURE_ECHO_SETTINGS
    # can reflect them back on tags_for.
    received_settings = req.get("params", {}).get("settings", {}) or {}

    # Build handshake response, applying misbehaviour knobs.
    plugin_id = "fixture"
    if os.environ.get("FIXTURE_WRONG_ID") == "1":
        plugin_id = "totally-wrong-id"

    caps = {"tagger": True, "processor": True, "source": True}
    if os.environ.get("FIXTURE_BAD_CAPS") == "1":
        caps = {"tagger": True, "processor": False, "source": False}

    protocol_major = 1
    if os.environ.get("FIXTURE_WRONG_PROTOCOL") == "1":
        protocol_major = 99

    resp = {
        "id": req_id,
        "result": {
            "protocol_major": protocol_major,
            "protocol_minor": 0,
            "plugin_id": plugin_id,
            "capabilities": caps,
        },
    }
    write(resp)

    # ── Post-handshake misbehaviour knobs ─────────────────────────────────────
    if os.environ.get("FIXTURE_OVERSIZE_LINE") == "1":
        # Send a line longer than MAX_LINE_BYTES — protocol violation.
        sys.stdout.write("x" * (MAX_LINE + 1) + "\n")
        sys.stdout.flush()
        time.sleep(9999)
        return

    if os.environ.get("FIXTURE_BAD_JSON") == "1":
        sys.stdout.write("{this is not valid json\n")
        sys.stdout.flush()
        time.sleep(9999)
        return

    ignore_shutdown = os.environ.get("FIXTURE_IGNORE_SHUTDOWN") == "1"

    # ── Main request loop ─────────────────────────────────────────────────────
    while True:
        line = sys.stdin.readline()
        if not line:
            # stdin EOF.  A cooperative plugin exits here; the uncooperative
            # knob keeps the process alive so the host must escalate to a kill.
            if ignore_shutdown:
                time.sleep(9999)
                continue
            break

        try:
            req = json.loads(line)
        except json.JSONDecodeError:
            break

        method = req.get("method")
        req_id = req.get("id")

        if method == "shutdown":
            if ignore_shutdown:
                # Deliberately do not respond and do not exit.
                continue
            write({"id": req_id, "result": {"ok": True}})
            break

        elif method == "tags_for":
            if os.environ.get("FIXTURE_CRASH_ON") == "tags_for":
                sys.exit(1)
            if os.environ.get("FIXTURE_HANG_TAGS_FOR") == "1":
                time.sleep(9999)
                return

            params = req.get("params", {})
            sha256 = params.get("file", {}).get("sha256")

            if os.environ.get("FIXTURE_ECHO_SETTINGS") == "1":
                echoed = [
                    f"setting_{k}_{received_settings[k]}"
                    for k in sorted(received_settings)
                ]
                write({"id": req_id, "result": {"tags": echoed}})
                continue

            # Return a fixed tag set for the well-known sha256.
            if sha256 == "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899":
                tags = ["character:test", "meta:fixture"]
                urls = ["https://fixture.example.com/posts/1"]
                notes = [{"key": "description", "body": "Fixture file description for testing."}]
            else:
                tags = []
                urls = []
                notes = []

            write({"id": req_id, "result": {"tags": tags, "urls": urls, "notes": notes}})

            if os.environ.get("FIXTURE_EXIT_AFTER_TAGS_FOR") == "1":
                sys.exit(0)

        elif method == "process":
            write({"id": req_id, "result": {"ok": True}})

        elif method == "bulk_import":
            # Always emit one mapping batch first so partial-commit semantics
            # can be asserted by the error / die knobs below.
            write({
                "method": "batch",
                "params": {
                    "mappings": [
                        {
                            "sha256": "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899",
                            "tag": "character:test",
                            "status": "current",
                        }
                    ]
                },
            })
            if os.environ.get("FIXTURE_BULK_DIE") == "1":
                # Child death mid-stream (EOF before the terminal response).
                sys.exit(1)
            if os.environ.get("FIXTURE_BULK_ERROR") == "1":
                # Terminal error response instead of a result.
                write({
                    "id": req_id,
                    "error": {
                        "code": "import_failed",
                        "message": "simulated mid-stream failure",
                        "retryable": True,
                    },
                })
                continue
            write({
                "method": "batch",
                "params": {
                    "relations": [
                        {
                            "kind": "sibling",
                            "from": "test",
                            "to": "character:test",
                            "status": "current",
                        }
                    ]
                },
            })
            write({"method": "progress", "params": {"done": 1, "total": 1}})
            write({"id": req_id, "result": {"mappings": 1, "siblings": 1, "parents": 0}})

        else:
            write({
                "id": req_id,
                "error": {
                    "code": "unsupported_method",
                    "message": f"unknown method: {method}",
                },
            })


if __name__ == "__main__":
    main()
