#!/usr/bin/env python3
"""
Naiad FurAffinity filename → artist tagger plugin.

Recognizes FurAffinity CDN filenames and emits an artist: tag. Fully offline —
no network, no settings, no rate limits. Runs at machine speed.
stdlib only — no pip dependencies. Requires Python 3.6+.

Protocol: newline-delimited JSON over stdin/stdout (Naiad plugin protocol v1).
Log to stderr via the `log` notification; never print non-JSON to stdout.

FA CDN filename pattern
-----------------------
  <unix-timestamp>.<artist-login>_<original-filename>.<ext>

  The unix timestamp is the upload time — NOT the submission id (those are
  a separate incrementing sequence). The artist segment is the FA login
  lowercased with underscores stripped by FA's CDN pipeline, which is what
  makes "split at the first underscore" unambiguous: the artist segment
  never contains an underscore, so the first `_` is always the delimiter.

  Downloader tools often prefix or suffix additional metadata; the pattern
  is searched (not anchored) so it survives those additions.

  Example:
    1466103868.someartist_their_original_title.jpg
    → artist:someartist

  The companion `fuzzysearch` plugin does full-tag API lookup by hash for
  files where the filename alone is insufficient.
"""

import json
import re
import sys
import time

# ── Constants ──────────────────────────────────────────────────────────────────

MAX_LINE = 1024 * 1024  # 1 MiB per-line protocol cap


# ── Wire helpers ───────────────────────────────────────────────────────────────

def write(obj: dict) -> None:
    """Emit one JSON object to stdout (the response channel). Never use print()."""
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def log(level: str, message: str) -> None:
    """Emit a structured log notification (daemon maps it to the `plugin` target)."""
    write({"method": "log", "params": {"level": level, "message": message}})


def err_response(req_id: int, code: str, message: str, retryable: bool = False) -> None:
    write({
        "id": req_id,
        "error": {"code": code, "message": message, "retryable": retryable},
    })


# ── FA filename recognition ────────────────────────────────────────────────────

# FA CDN pattern: <unix-ts>.<artist>_<original-name>. Searched, not anchored,
# so downloader prefixes/suffixes survive. The artist segment is the FA login
# lowercased with underscores stripped (FA does this in CDN names), which is
# what makes "split at the first underscore" unambiguous.
FA_PATTERN = re.compile(r"(?<!\d)(\d{9,10})\.([a-z0-9~.\-]{2,})_(.*)", re.IGNORECASE)

FA_EPOCH_MIN = 1104537600  # 2005-01-01: before FA existed → not an FA name


def parse_fa_filename(name: str):
    """Return (timestamp:int, artist:str, rest:str) or None.

    Timestamp is sanity-gated to [2005-01-01, now+1d] so arbitrary
    `digits.word_word` strings don't false-positive.
    """
    if not name:
        return None
    m = FA_PATTERN.search(name)
    if not m:
        return None
    ts = int(m.group(1))
    if ts < FA_EPOCH_MIN or ts > time.time() + 86400:
        return None
    return ts, m.group(2).lower(), m.group(3)


def first_fa_match(filenames):
    """First (ts, artist, rest) across candidate filenames, or None."""
    for name in filenames or []:
        if not isinstance(name, str):
            continue
        parsed = parse_fa_filename(name)
        if parsed:
            return parsed
    return None


# ── Main ───────────────────────────────────────────────────────────────────────

def main() -> None:
    # ── Handshake ─────────────────────────────────────────────────────────────
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    if len(line) > MAX_LINE:
        sys.stderr.write("fa-filename: oversized line during handshake\n")
        sys.exit(1)

    try:
        req = json.loads(line)
    except json.JSONDecodeError as exc:
        sys.stderr.write(f"fa-filename: bad JSON during handshake: {exc}\n")
        sys.exit(1)

    if req.get("method") != "initialize":
        sys.stderr.write("fa-filename: expected initialize, got: {}\n".format(req.get("method")))
        sys.exit(1)

    req_id = req.get("id", 0)

    write({
        "id": req_id,
        "result": {
            "protocol_major": 1,
            "protocol_minor": 1,
            "plugin_id": "fa-filename",
            "capabilities": {"tagger": True, "processor": False, "source": False},
        },
    })

    # ── Main request loop ─────────────────────────────────────────────────────
    while True:
        line = sys.stdin.readline()
        if not line:
            break  # stdin EOF — daemon closed the pipe; exit cleanly.

        if len(line) > MAX_LINE:
            sys.stderr.write("fa-filename: oversized line received\n")
            sys.exit(1)

        try:
            req = json.loads(line)
        except json.JSONDecodeError as exc:
            sys.stderr.write(f"fa-filename: bad JSON in request: {exc}\n")
            sys.exit(1)

        method = req.get("method")
        req_id = req.get("id")

        if method == "shutdown":
            write({"id": req_id, "result": {"ok": True}})
            break

        elif method == "tags_for":
            file_ref = (req.get("params", {}) or {}).get("file", {}) or {}
            parsed = first_fa_match(file_ref.get("filenames"))
            if not parsed:
                write({"id": req_id, "result": {"tags": []}})
                continue
            _ts, artist, _rest = parsed
            write({"id": req_id, "result": {
                "tags": [{"tag": f"artist:{artist}", "origin": "fa-filename"}]}})

        else:
            write({
                "id": req_id,
                "error": {
                    "code": "unsupported_method",
                    "message": f"fa-filename plugin does not support method: {method}",
                },
            })


if __name__ == "__main__":
    try:
        main()
    except BrokenPipeError:
        sys.exit(0)
    except KeyboardInterrupt:
        sys.exit(0)
