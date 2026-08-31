#!/usr/bin/env python3
"""
Naiad FuzzySearch.net FurAffinity filename-lookup tagger plugin.

Queries FuzzySearch.net for tags matching a file's FurAffinity CDN filename.
stdlib only — no pip dependencies. Requires Python 3.6+.

Protocol: newline-delimited JSON over stdin/stdout (Naiad plugin protocol v1).
Log to stderr via the `log` notification; never print non-JSON to stdout.

Lookup shape
------------
  GET <base>/v1/file/furaffinity?search=<filename>

  Sent with header x-api-key: <api_key> and a descriptive User-Agent.
  The api_key travels in a request HEADER, never in the URL, so no URL
  redaction is needed.

Response shape (success)
------------------------
  A JSON ARRAY of FurAffinityFile objects, e.g.:
    [{"id": 12345678, "artist": "artistname", "deleted": false,
      "filename": "1466103868.artistname_original.jpg",
      "posted_at": "2016-06-16T18:24:28Z", "rating": "adult",
      "tags": ["wolf", "male", "digital"]}]

  Empty array -> no results. Fields `artist`, `rating`, `posted_at`, and
  `filename` may be null. `deleted` entries count -- their tags remain valid
  for a local archive.

  Emitted naiad tag namespaces:
    bare keywords  (from tags[])
    artist:        (from artist field, lower-cased)
    rating:        (general / mature / adult verbatim)
    furaffinity id: (the FA submission id, matches the dump-ingest tag)
    posted:        (date part of posted_at RFC3339, YYYY-MM-DD)

Authentication
--------------
  FuzzySearch returns HTTP 401 for a bad or missing key. The key is sent only
  as a header and is NEVER echoed in logs or error envelopes.

Rate limiting
-------------
  FuzzySearch is a free, one-person service. This plugin self-throttles to
  rate_limit_per_min (default 30) and, on HTTP 429, backs off retry_sleep_s
  seconds and retries once.

Non-FA filename invariant
-------------------------
  Files whose filename does not match the FA CDN pattern return empty tags
  without spending an API request. This keeps the polite-rate-limit promise
  even in mixed libraries.
"""

import json
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

# ── Constants ──────────────────────────────────────────────────────────────────

MAX_LINE = 1024 * 1024  # 1 MiB per-line protocol cap

DEFAULT_BASE = "https://api-next.fuzzysearch.net"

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


# ── Secret scrubbing ───────────────────────────────────────────────────────────

def scrub_secret(text: str, secret: str) -> str:
    """Strip a secret value out of arbitrary text before it enters an error
    envelope or log line.

    Redacts the raw value and both percent-encoded spellings so that
    api_key characters that urlencode escapes (+ / = % ...) don't slip through.
    """
    if not secret or not text:
        return text
    for form in (secret, urllib.parse.quote_plus(secret),
                 urllib.parse.quote(secret, safe="")):
        if form:
            text = text.replace(form, "[REDACTED]")
    return text


# ── Rate limiter ───────────────────────────────────────────────────────────────

class RateLimiter:
    """Monotonic-clock rate limiter: ensures at least `interval` seconds between
    consecutive HTTP requests."""

    def __init__(self, per_min: int) -> None:
        self._interval = 60.0 / max(1, per_min)
        self._last = 0.0

    def wait(self) -> None:
        now = time.monotonic()
        elapsed = now - self._last
        if elapsed < self._interval:
            time.sleep(self._interval - elapsed)
        self._last = time.monotonic()

    def update_rate(self, per_min: int) -> None:
        self._interval = 60.0 / max(1, per_min)


# ── HTTP helpers ───────────────────────────────────────────────────────────────

def fetch_json(url: str, headers: dict, timeout: int):
    """
    Make a GET request and return (data, http_status_code, error_message, is_parse_error).

    On success:       (parsed_json, status, None,    False)
    On empty body:    ([],          status, None,    False) -- treated as no results
    On HTTP error:    (None,        status, message, False)
    On network error: (None,        0,      message, False)
    On non-JSON body: (None,        status, message, True)  -- caller must use parse_failed

    IMPORTANT: Status-based routing (429, 401/403) must be checked BEFORE
    is_parse_error so that e.g. a 429 with an HTML body still triggers the
    retry path rather than an immediate parse_failed.
    """
    try:
        req = urllib.request.Request(url, headers=headers)
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            status = resp.status
    except urllib.error.HTTPError as exc:
        return None, exc.code, str(exc), False
    except urllib.error.URLError as exc:
        return None, 0, str(exc.reason), False
    except Exception as exc:  # noqa: BLE001
        return None, 0, str(exc), False

    # Defensive: an empty body is not valid JSON. FuzzySearch should return []
    # for no results, but never let json.loads raise "Expecting value" and get
    # misreported -- treat empty as no results.
    if not raw.strip():
        return [], status, None, False

    try:
        return json.loads(raw), status, None, False
    except Exception as exc:  # noqa: BLE001
        # Non-empty but non-JSON body (e.g. an HTML error / Cloudflare page).
        # Signal is_parse_error=True so the caller can route to parse_failed.
        return None, status, f"non-JSON body ({len(raw)} bytes): {exc}", True


def build_url(base: str, search: str) -> str:
    return f"{base}/v1/file/furaffinity?{urllib.parse.urlencode({'search': search})}"


def request_headers(api_key: str) -> dict:
    return {
        "User-Agent": "naiad-fuzzysearch-plugin/1.0",
        "x-api-key": api_key,
    }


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


# ── Result helpers ─────────────────────────────────────────────────────────────

def pick_entries(items: list, canonical: str):
    """Choose which FurAffinityFile entries to merge.

    Prefer entries whose `filename` equals the canonical search string; if the
    surviving entries all share one submission `id`, use them; genuinely
    ambiguous (>=2 distinct ids) or empty -> None. `deleted` entries count:
    their tags remain valid for a local archive.
    """
    entries = [e for e in items if isinstance(e, dict)]
    exact = [e for e in entries if e.get("filename") == canonical]
    pool = exact or entries
    ids = {e.get("id") for e in pool if e.get("id") is not None}
    if not pool or len(ids) != 1:
        return None
    return pool


def extract_tags(pool: list) -> list:
    """Merge tag output across the chosen entries (all one submission)."""
    result, seen = [], set()

    def add(tag: str) -> None:
        if tag and tag not in seen:
            seen.add(tag)
            result.append(tag)

    for e in pool:
        for kw in e.get("tags") or []:
            if isinstance(kw, str) and kw.strip():
                add(kw.strip())
        artist = e.get("artist")
        if isinstance(artist, str) and artist.strip():
            add(f"artist:{artist.strip().lower()}")
        rating = e.get("rating")
        if isinstance(rating, str) and rating.strip():
            add(f"rating:{rating.strip()}")   # general/mature/adult verbatim
        sub_id = e.get("id")
        if isinstance(sub_id, int):
            add(f"furaffinity id:{sub_id}")
        posted = e.get("posted_at")
        if isinstance(posted, str) and len(posted) >= 10:
            add(f"posted:{posted[:10]}")      # date part of RFC3339
    return result


# ── Main ───────────────────────────────────────────────────────────────────────

def main() -> None:
    # ── Handshake ─────────────────────────────────────────────────────────────
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    if len(line) > MAX_LINE:
        sys.stderr.write("fuzzysearch: oversized line during handshake\n")
        sys.exit(1)

    try:
        req = json.loads(line)
    except json.JSONDecodeError as exc:
        sys.stderr.write(f"fuzzysearch: bad JSON during handshake: {exc}\n")
        sys.exit(1)

    if req.get("method") != "initialize":
        sys.stderr.write("fuzzysearch: expected initialize, got: {}\n".format(req.get("method")))
        sys.exit(1)

    req_id = req.get("id", 0)
    params = req.get("params", {}) or {}
    settings = params.get("settings", {}) or {}

    # Read settings — defaults must match plugin.toml. NEVER log api_key.
    api_key = str(settings.get("api_key", "") or "")
    rate_per_min = int(settings.get("rate_limit_per_min", 30) or 30)
    timeout_s = int(settings.get("timeout_s", 30) or 30)
    retry_sleep_s = float(settings.get("retry_sleep_s", 5) or 5)
    base_url_override = str(settings.get("base_url", "") or "")

    base_url = base_url_override.rstrip("/") if base_url_override else DEFAULT_BASE

    rate_limiter = RateLimiter(rate_per_min)

    write({
        "id": req_id,
        "result": {
            "protocol_major": 1,
            "protocol_minor": 1,
            "plugin_id": "fuzzysearch",
            "capabilities": {"tagger": True, "processor": False, "source": False},
        },
    })

    # ── Main request loop ─────────────────────────────────────────────────────
    while True:
        line = sys.stdin.readline()
        if not line:
            break  # stdin EOF — daemon closed the pipe; exit cleanly.

        if len(line) > MAX_LINE:
            sys.stderr.write("fuzzysearch: oversized line received\n")
            sys.exit(1)

        try:
            req = json.loads(line)
        except json.JSONDecodeError as exc:
            sys.stderr.write(f"fuzzysearch: bad JSON in request: {exc}\n")
            sys.exit(1)

        method = req.get("method")
        req_id = req.get("id")

        if method == "shutdown":
            write({"id": req_id, "result": {"ok": True}})
            break

        elif method == "tags_for":
            # Runtime-override coercion is defended so a malformed value fails
            # this one request rather than crashing the whole plugin process.
            try:
                params = req.get("params", {}) or {}
                runtime = params.get("runtime", {}) or {}
                file_ref = params.get("file", {}) or {}
                effective_rate = int(runtime.get("rate_limit_per_min", rate_per_min))
            except (TypeError, ValueError) as exc:
                err_response(
                    req_id,
                    "bad_request",
                    f"fuzzysearch: invalid request params: {type(exc).__name__}",
                    retryable=False,
                )
                continue

            rate_limiter.update_rate(effective_rate)

            parsed = first_fa_match(file_ref.get("filenames"))
            if not parsed:
                # Not an FA-pattern filename: succeed empty WITHOUT spending
                # an API request (politeness invariant, tested by the stub).
                write({"id": req_id, "result": {"tags": []}})
                continue
            ts, artist, rest = parsed
            canonical = f"{ts}.{artist}_{rest}"
            url = build_url(base_url, canonical)
            rate_limiter.wait()
            data, status, errmsg, is_parse_err = fetch_json(
                url, request_headers(api_key), timeout_s
            )
            if data is None and status == 429:
                log("info", f"fuzzysearch: HTTP 429; backing off {retry_sleep_s}s and retrying")
                time.sleep(retry_sleep_s)
                rate_limiter.wait()
                data, status, errmsg, is_parse_err = fetch_json(
                    url, request_headers(api_key), timeout_s
                )
            if data is None and status in (401, 403):
                err_response(req_id, "auth_failed",
                    "fuzzysearch: authentication failed - check your api_key setting "
                    "(request a key from the FuzzySearch developer)", retryable=False)
                continue
            if data is None and is_parse_err:
                err_response(req_id, "parse_failed",
                    f"fuzzysearch response parse error: {scrub_secret(errmsg or '', api_key)}",
                    retryable=False)
                continue
            if data is None:
                retryable = (status == 0 or status >= 500 or status == 429)
                err_response(req_id, "lookup_failed",
                    f"fuzzysearch HTTP {status}: {scrub_secret(errmsg or '', api_key)}",
                    retryable=retryable)
                continue
            try:
                items = data if isinstance(data, list) else []
                pool = pick_entries(items, canonical)
                if pool is None:
                    if items:
                        log("debug", "fuzzysearch: ambiguous multi-match, returning empty tags")
                    write({"id": req_id, "result": {"tags": []}})
                    continue
                tag_strings = extract_tags(pool)
                # Spec: if the API returned no artist, fall back to the artist
                # parsed from the filename.
                if not any(t.startswith("artist:") for t in tag_strings):
                    tag_strings.append(f"artist:{artist}")
                # Derive the FA submission view URL from the single resolved id.
                # pick_entries guarantees all pool entries share one id.
                fa_url = None
                sub_id = pool[0].get("id") if pool else None
                if isinstance(sub_id, int):
                    fa_url = f"https://www.furaffinity.net/view/{sub_id}/"
            except Exception as exc:  # noqa: BLE001
                err_response(req_id, "parse_failed",
                    f"fuzzysearch response parse error: {type(exc).__name__}: "
                    f"{scrub_secret(str(exc), api_key)}", retryable=False)
                continue
            result_out = {"tags": [{"tag": t, "origin": "fuzzysearch"} for t in tag_strings]}
            # Emit the derived FA view URL when a single submission id was resolved.
            if fa_url:
                result_out["urls"] = [fa_url]
            write({"id": req_id, "result": result_out})

        else:
            write({
                "id": req_id,
                "error": {
                    "code": "unsupported_method",
                    "message": f"fuzzysearch plugin does not support method: {method}",
                },
            })


if __name__ == "__main__":
    try:
        main()
    except BrokenPipeError:
        sys.exit(0)
    except KeyboardInterrupt:
        sys.exit(0)
