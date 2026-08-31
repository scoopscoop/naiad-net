#!/usr/bin/env python3
"""
Naiad rule34.xxx MD5-lookup tagger plugin.

Queries rule34.xxx for tags matching a file's MD5 hash via the authenticated dapi.
stdlib only — no pip dependencies. Requires Python 3.6+.

Protocol: newline-delimited JSON over stdin/stdout (Naiad plugin protocol v1).
Log to stderr via the `log` notification; never print non-JSON to stdout.

Lookup shape
------------
  GET <base>/index.php?page=dapi&s=post&q=index&json=1&limit=3
                      &tags=md5:<md5>&user_id=<user_id>&api_key=<api_key>

Response shape (success)
------------------------
  A JSON array of post objects, e.g.:
    [{"id": 12345, "tags": "tag_a tag_b", "rating": "explicit", "hash": "<md5>", ...}]

  `tags`   — space-separated bare tag string (no category info in rule34 dapi).
  `rating` — "explicit", "questionable", or "safe"; emitted as `rating:<value>`.
  `hash`   — md5 hex of the matched file.

Authentication failure response
--------------------------------
  The API returns the bare JSON string (not an array) when credentials are wrong:
    "Missing authentication. Go to api.rule34.xxx for more information"
  Detected by isinstance(data, str) and reported as a clear error without
  echoing the api_key.

Rate limiting
-------------
  rule34.xxx enforces ~60 requests/60s and returns HTTP 429 above that.
  This plugin self-throttles to min_interval seconds between requests
  (monotonic clock), and on HTTP 429 backs off with a fixed sleep then
  retries once before failing the single lookup.
"""

import json
import sys
import time
import urllib.request
import urllib.error
import urllib.parse

# ── Constants ──────────────────────────────────────────────────────────────────

MAX_LINE = 1024 * 1024  # 1 MiB per-line protocol cap

# Default base URL — overridden by the `base_url` setting in tests.
DEFAULT_BASE = "https://api.rule34.xxx"

# Seconds to sleep on HTTP 429 before retrying once.
RETRY_429_SLEEP = 5.0


# ── Wire helpers ───────────────────────────────────────────────────────────────

def write(obj: dict) -> None:
    """Emit one JSON object to stdout (the response channel). Never use print()."""
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def log(level: str, message: str) -> None:
    """Emit a structured log notification to stdout.

    The daemon maps this to the `plugin` tracing target at the named level.
    Do NOT send log messages to stderr directly inside this function — the
    daemon captures stderr and re-emits it, but the `log` notification path
    lets the daemon label the line with the plugin id automatically.
    """
    write({"method": "log", "params": {"level": level, "message": message}})


def err_response(req_id: int, code: str, message: str, retryable: bool = False) -> None:
    write({
        "id": req_id,
        "error": {"code": code, "message": message, "retryable": retryable},
    })


# ── HTTP lookup ────────────────────────────────────────────────────────────────

def build_url(base: str, md5: str, user_id: str, api_key: str) -> str:
    """Build the rule34 dapi URL. api_key is never logged — only sent over the wire."""
    params = {
        "page": "dapi",
        "s": "post",
        "q": "index",
        "json": "1",
        "limit": "3",
        "tags": f"md5:{md5}",
        "user_id": user_id,
        "api_key": api_key,
    }
    return f"{base}/index.php?{urllib.parse.urlencode(params)}"


def redact_url(url: str) -> str:
    """Return a URL safe to log: api_key value replaced with [REDACTED]."""
    try:
        parsed = urllib.parse.urlparse(url)
        qs = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
        if "api_key" in qs:
            qs["api_key"] = ["[REDACTED]"]
        new_query = urllib.parse.urlencode(qs, doseq=True)
        return urllib.parse.urlunparse(parsed._replace(query=new_query))
    except Exception:  # noqa: BLE001
        return "<url redacted>"


def scrub_secret(text: str, secret: str) -> str:
    """Strip a secret value out of arbitrary text before it enters an error
    envelope or log line.

    Belt-and-suspenders for cases where an exception string embeds the request
    URL — e.g. a scheme-less `base_url` makes urllib raise
    ``ValueError("unknown url type: '<full url with api_key>'")``, which would
    otherwise carry the api_key into the `lookup_failed` message the daemon logs.

    The URL carries the key in its ``urlencode``d form, so a raw substring
    replace is not enough: an api_key containing characters urlencode escapes
    (``+ / = %`` …) would slip through. Redact the raw value *and* both
    percent-encoded spellings (`quote_plus`, used by `urlencode`, and `quote`).
    """
    if not secret or not text:
        return text
    for form in (secret, urllib.parse.quote_plus(secret),
                 urllib.parse.quote(secret, safe="")):
        if form:
            text = text.replace(form, "[REDACTED]")
    return text


def fetch_json(url: str, timeout: int):
    """
    Make a GET request and return the parsed JSON body.

    Returns (data, http_status_code, error_message).
    On success: (data, 200, None).
    On empty body (no matching post): ([], status, None) — see note below.
    On HTTP error: (None, status_code, message).
    On network error: (None, 0, message).
    """
    try:
        req = urllib.request.Request(
            url, headers={"User-Agent": "naiad-rule34-plugin/1.0"}
        )
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            status = resp.status
    except urllib.error.HTTPError as exc:
        return None, exc.code, str(exc)
    except urllib.error.URLError as exc:
        return None, 0, str(exc.reason)
    except Exception as exc:  # noqa: BLE001
        return None, 0, str(exc)

    # rule34's dapi returns an EMPTY body (HTTP 200, Content-Length: 0) when no
    # post matches the query — a "no results" signal, not a failure. Parsing it
    # with json.loads would raise "Expecting value: line 1 column 1 (char 0)"
    # and get misreported as `HTTP 0`. Treat an empty body as an empty result
    # set so the caller emits empty tags.
    if not raw.strip():
        return [], status, None

    try:
        return json.loads(raw), status, None
    except Exception as exc:  # noqa: BLE001
        # Non-empty but non-JSON body (e.g. an HTML error page). Report with the
        # real HTTP status so retry logic doesn't treat it as a network drop.
        return None, status, f"non-JSON body ({len(raw)} bytes): {exc}"


# ── Tag extraction ─────────────────────────────────────────────────────────────

def extract_tags(post: dict) -> list:
    """
    Extract tags from a rule34 dapi post object.

    rule34's dapi carries only a flat space-separated `tags` string — there is
    no per-category breakdown (unlike danbooru's tag_string_artist etc.), so all
    content tags are emitted as bare strings.  The `rating` field (when present)
    is emitted as `rating:<value>`.
    """
    result = []

    # Flat tag string — bare tags, no category info available.
    flat = post.get("tags", "") or ""
    for tag in flat.split():
        tag = tag.strip()
        if tag:
            result.append(tag)

    # Emit rating as a namespaced tag when present.
    rating = post.get("rating") or ""
    rating = rating.strip()
    if rating:
        result.append(f"rating:{rating}")

    return result


def extract_urls(post: dict) -> list:
    """Extract source URLs from a rule34 dapi post object.

    The `source` field is a single string, often empty.  Emit it as a bare
    URL string when non-empty (after stripping whitespace); the daemon applies
    the http(s) filter and normalization — this function only gates on emptiness.
    Never emit the plugin's own request URL (which carries the api_key).
    """
    source = post.get("source") or ""
    if isinstance(source, str):
        source = source.strip()
        if source:
            return [source]
    return []


# ── Rate limiter ───────────────────────────────────────────────────────────────

class RateLimiter:
    """Monotonic-clock rate limiter: ensures at least `interval` seconds between
    consecutive HTTP requests to rule34.xxx."""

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


# ── Main ───────────────────────────────────────────────────────────────────────

def main() -> None:
    # ── Handshake ─────────────────────────────────────────────────────────────
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    if len(line) > MAX_LINE:
        sys.stderr.write("rule34: oversized line during handshake\n")
        sys.exit(1)

    try:
        req = json.loads(line)
    except json.JSONDecodeError as exc:
        sys.stderr.write(f"rule34: bad JSON during handshake: {exc}\n")
        sys.exit(1)

    if req.get("method") != "initialize":
        sys.stderr.write(
            "rule34: expected initialize, got: {}\n".format(req.get("method"))
        )
        sys.exit(1)

    req_id = req.get("id", 0)
    params = req.get("params", {}) or {}
    settings = params.get("settings", {}) or {}

    # Read settings — defaults must match plugin.toml.
    # NEVER log api_key — it is secret.
    api_key = str(settings.get("api_key", "") or "")
    user_id = str(settings.get("user_id", "") or "")
    rate_per_min = int(settings.get("rate_limit_per_min", 55) or 55)
    timeout_s = int(settings.get("timeout_s", 30) or 30)
    retry_sleep_s = float(settings.get("retry_sleep_s", RETRY_429_SLEEP) or RETRY_429_SLEEP)
    base_url_override = str(settings.get("base_url", "") or "")

    base_url = base_url_override.rstrip("/") if base_url_override else DEFAULT_BASE

    rate_limiter = RateLimiter(rate_per_min)

    # Reply with the initialized response.
    write({
        "id": req_id,
        "result": {
            "protocol_major": 1,
            "protocol_minor": 1,
            "plugin_id": "rule34",
            "capabilities": {"tagger": True, "processor": False, "source": False},
        },
    })

    # ── Main request loop ─────────────────────────────────────────────────────
    while True:
        line = sys.stdin.readline()
        if not line:
            break  # stdin EOF — daemon closed the pipe; exit cleanly.

        if len(line) > MAX_LINE:
            sys.stderr.write("rule34: oversized line received\n")
            sys.exit(1)

        try:
            req = json.loads(line)
        except json.JSONDecodeError as exc:
            sys.stderr.write(f"rule34: bad JSON in request: {exc}\n")
            sys.exit(1)

        method = req.get("method")
        req_id = req.get("id")

        if method == "shutdown":
            write({"id": req_id, "result": {"ok": True}})
            break

        elif method == "tags_for":
            params = req.get("params", {}) or {}
            runtime = params.get("runtime", {}) or {}
            file_ref = params.get("file", {}) or {}
            md5 = file_ref.get("md5") or None

            # Apply runtime overrides.
            effective_rate = int(runtime.get("rate_limit_per_min", rate_per_min))
            rate_limiter.update_rate(effective_rate)

            if not md5:
                # No md5 available for this file — return empty without hitting the network.
                log("debug", "rule34: no md5 in FileRef, returning empty tags")
                write({"id": req_id, "result": {"tags": []}})
                continue

            url = build_url(base_url, md5, user_id, api_key)
            safe_url = redact_url(url)

            # Rate-limit before issuing the HTTP request.
            rate_limiter.wait()

            data, status, errmsg = fetch_json(url, timeout_s)

            # Handle HTTP 429: back off and retry once.
            if data is None and status == 429:
                log("info", f"rule34: HTTP 429 rate limit; backing off {retry_sleep_s}s and retrying")
                time.sleep(retry_sleep_s)
                data, status, errmsg = fetch_json(url, timeout_s)

            if data is None:
                retryable = (status == 0 or status >= 500 or status == 429)
                err_response(
                    req_id,
                    "lookup_failed",
                    f"rule34 HTTP {status}: {scrub_secret(errmsg or '', api_key)} (url: {safe_url})",
                    retryable=retryable,
                )
                continue

            # Detect missing-auth sentinel: the API returns a bare string (not an
            # array) when credentials are wrong or missing.  Never echo the api_key.
            if isinstance(data, str):
                err_response(
                    req_id,
                    "auth_failed",
                    "rule34: authentication failed — check your api_key and user_id settings "
                    "(rule34.xxx Account → Options → API)",
                    retryable=False,
                )
                continue

            # Parse posts from the response body.  Any unexpected body shape must
            # degrade to a per-request error envelope — never crash the whole plugin
            # process (which would drop this request AND every subsequent one).
            # NOTE: exception messages deliberately exclude `url` to avoid leaking
            # the secret api_key.
            try:
                if isinstance(data, list):
                    posts = data
                elif isinstance(data, dict):
                    # Some API wrappers nest under a key.
                    posts = data.get("post") or data.get("posts") or []
                    if isinstance(posts, dict):
                        posts = [posts]
                else:
                    posts = []

                if not posts:
                    write({"id": req_id, "result": {"tags": []}})
                    continue

                post = posts[0]
                if not isinstance(post, dict):
                    raise TypeError(f"post element is {type(post).__name__}, expected object")

                tag_strings = extract_tags(post)
                url_strings = extract_urls(post)

            except Exception as exc:  # noqa: BLE001
                err_response(
                    req_id,
                    "parse_failed",
                    f"rule34 response parse error: {type(exc).__name__}: "
                    f"{scrub_secret(str(exc), api_key)}",
                    retryable=False,
                )
                continue

            # Emit tags as bare strings (no per-record origin hint needed — rule34
            # is the only declared origin for this plugin).
            tags_out = [{"tag": t, "origin": "rule34"} for t in tag_strings]
            result_out = {"tags": tags_out}
            # Emit source URLs when present; daemon applies http(s) filter + normalization.
            # Never includes the plugin's own request URL (which carries api_key).
            if url_strings:
                result_out["urls"] = url_strings
            write({"id": req_id, "result": result_out})

        else:
            write({
                "id": req_id,
                "error": {
                    "code": "unsupported_method",
                    "message": f"rule34 plugin does not support method: {method}",
                },
            })


if __name__ == "__main__":
    try:
        main()
    except BrokenPipeError:
        # Daemon closed stdin/stdout — exit cleanly.
        sys.exit(0)
    except KeyboardInterrupt:
        sys.exit(0)
