#!/usr/bin/env python3
"""
Naiad e621.net MD5-lookup tagger plugin.

Queries e621.net for categorised tags matching a file's MD5 hash via posts.json.
stdlib only — no pip dependencies. Requires Python 3.6+.

Protocol: newline-delimited JSON over stdin/stdout (Naiad plugin protocol v1).
Log to stderr via the `log` notification; never print non-JSON to stdout.

Lookup shape
------------
  GET <base>/posts.json?tags=md5:<md5>&limit=1&login=<username>&api_key=<api_key>

  Sent with a descriptive User-Agent that identifies the app and the configured
  username — e621 blocks generic library user-agents.

Response shape (success)
------------------------
  An object with a `posts` array, e.g.:
    {"posts": [{"file": {"md5": "..."},
                "tags": {"general": [...], "artist": [...], "copyright": [...],
                         "character": [...], "species": [...], "meta": [...],
                         "lore": [...], "invalid": [...]},
                "rating": "e", "score": {"total": 200}}]}

  No matching post → {"posts": []}. Tags are grouped by category and mapped to
  naiad namespaces (copyright → series:, invalid dropped). `rating` is the single
  char s/q/e, expanded to rating:safe/questionable/explicit.

Authentication failure
----------------------
  e621 returns HTTP 401/403 for bad or missing credentials. Reported as a clear
  error pointing at the username/api_key settings — the key is never echoed.

Rate limiting
-------------
  e621 hard-caps at 2 requests/second and asks for ~1/s sustained, returning
  HTTP 503 when exceeded. This plugin self-throttles to min_interval seconds
  between requests (monotonic clock) and, on HTTP 503 or 429, backs off with a
  fixed sleep then retries once before failing the single lookup.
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
DEFAULT_BASE = "https://e621.net"

# Seconds to sleep on HTTP 503/429 before retrying once.
RETRY_SLEEP = 5.0

# e621 tag-category (object key) → naiad namespace prefix. Empty = bare tag.
# `invalid` is intentionally absent: invalid tags must not be applied.
CATEGORY_NS = {
    "general": "",
    "artist": "artist:",
    "copyright": "series:",   # naiad convention: copyright → series
    "character": "character:",
    "species": "species:",
    "meta": "meta:",
    "lore": "lore:",
}

# e621 rating code → naiad rating value.
RATING_EXPAND = {"s": "safe", "q": "questionable", "e": "explicit"}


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


# ── HTTP lookup ────────────────────────────────────────────────────────────────

def build_url(base: str, md5: str, username: str, api_key: str) -> str:
    """Build the e621 posts.json URL. api_key is never logged — only sent."""
    params = {"tags": f"md5:{md5}", "limit": "1"}
    if username:
        params["login"] = username
    if api_key:
        params["api_key"] = api_key
    return f"{base}/posts.json?{urllib.parse.urlencode(params)}"


def user_agent(username: str) -> str:
    """Descriptive User-Agent per e621 policy: identify the app and the user.

    e621 blocks generic/default library user-agents, so a bare
    "python-urllib/x" would be rejected. Including the username lets e621 admins
    contact the operator if the integration misbehaves.
    """
    who = username.strip() if username else "anonymous"
    return f"naiad-e621-plugin/1.0 (by {who} on e621)"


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

    A scheme-less `base_url` makes urllib raise
    ``ValueError("unknown url type: '<full url with api_key>'")``, which would
    otherwise carry the api_key into the `lookup_failed` message the daemon logs
    and shows in the UI. The URL carries the key in its ``urlencode``d form, so a
    raw substring replace is not enough: an api_key containing characters
    urlencode escapes (``+ / = %`` …) would slip through. Redact the raw value
    *and* both percent-encoded spellings (`quote_plus`, `quote`).
    """
    if not secret or not text:
        return text
    for form in (secret, urllib.parse.quote_plus(secret),
                 urllib.parse.quote(secret, safe="")):
        if form:
            text = text.replace(form, "[REDACTED]")
    return text


def fetch_json(url: str, ua: str, timeout: int):
    """
    Make a GET request and return (data, http_status_code, error_message).
    On success: (parsed_json, 200, None).
    On empty body: ([], status, None) — treated as no results.
    On HTTP error: (None, status_code, message).
    On network error: (None, 0, message).
    """
    try:
        req = urllib.request.Request(url, headers={"User-Agent": ua})
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            status = resp.status
    except urllib.error.HTTPError as exc:
        return None, exc.code, str(exc)
    except urllib.error.URLError as exc:
        return None, 0, str(exc.reason)
    except Exception as exc:  # noqa: BLE001
        return None, 0, str(exc)

    # Defensive: an empty body is not valid JSON. e621 returns {"posts": []}
    # rather than an empty body for no-results, but never let json.loads raise
    # "Expecting value" and get misreported — treat empty as no results.
    if not raw.strip():
        return [], status, None

    try:
        return json.loads(raw), status, None
    except Exception as exc:  # noqa: BLE001
        # Non-empty but non-JSON body (e.g. an HTML error / Cloudflare page).
        # Report with the real HTTP status so retry logic sees it correctly.
        return None, status, f"non-JSON body ({len(raw)} bytes): {exc}"


# ── Tag extraction ─────────────────────────────────────────────────────────────

def extract_sources(post: dict) -> list:
    """Extract source URLs from an e621 post object.

    e621 posts carry a `sources` array of strings; entries may be empty strings
    (e621 pads the array with them).  Emit each non-empty entry, deduped,
    preserving order.  The daemon applies http(s) filtering and normalization.
    Never emit the plugin's own request URL (which carries the api_key).
    """
    sources_raw = post.get("sources")
    if not isinstance(sources_raw, list):
        return []
    seen = set()
    result = []
    for s in sources_raw:
        if not isinstance(s, str):
            continue
        s = s.strip()
        if s and s not in seen:
            seen.add(s)
            result.append(s)
    return result


def extract_tags(post: dict) -> list:
    """
    Extract namespaced tags from an e621 post object.

    e621 groups tags by category under `tags`: {general, artist, copyright,
    character, species, meta, lore, invalid}. Each maps to a naiad namespace via
    CATEGORY_NS (copyright → series:; invalid dropped). The single-char `rating`
    is expanded to rating:safe/questionable/explicit.
    """
    result = []

    tags_obj = post.get("tags")
    if isinstance(tags_obj, dict):
        for category, prefix in CATEGORY_NS.items():
            values = tags_obj.get(category)
            if not isinstance(values, list):
                continue
            for tag in values:
                if not isinstance(tag, str):
                    continue
                tag = tag.strip()
                if tag:
                    result.append(f"{prefix}{tag}")

    # Expand the rating code; emit unknown codes verbatim rather than dropping.
    rating = post.get("rating")
    if isinstance(rating, str):
        rating = rating.strip()
        if rating:
            result.append(f"rating:{RATING_EXPAND.get(rating, rating)}")

    return result


# ── Rate limiter ───────────────────────────────────────────────────────────────

class RateLimiter:
    """Monotonic-clock rate limiter: ensures at least `interval` seconds between
    consecutive HTTP requests to e621."""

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
        sys.stderr.write("e621: oversized line during handshake\n")
        sys.exit(1)

    try:
        req = json.loads(line)
    except json.JSONDecodeError as exc:
        sys.stderr.write(f"e621: bad JSON during handshake: {exc}\n")
        sys.exit(1)

    if req.get("method") != "initialize":
        sys.stderr.write("e621: expected initialize, got: {}\n".format(req.get("method")))
        sys.exit(1)

    req_id = req.get("id", 0)
    params = req.get("params", {}) or {}
    settings = params.get("settings", {}) or {}

    # Read settings — defaults must match plugin.toml. NEVER log api_key.
    username = str(settings.get("username", "") or "")
    api_key = str(settings.get("api_key", "") or "")
    rate_per_min = int(settings.get("rate_limit_per_min", 60) or 60)
    timeout_s = int(settings.get("timeout_s", 30) or 30)
    retry_sleep_s = float(settings.get("retry_sleep_s", RETRY_SLEEP) or RETRY_SLEEP)
    base_url_override = str(settings.get("base_url", "") or "")

    base_url = base_url_override.rstrip("/") if base_url_override else DEFAULT_BASE
    ua = user_agent(username)

    rate_limiter = RateLimiter(rate_per_min)

    write({
        "id": req_id,
        "result": {
            "protocol_major": 1,
            "protocol_minor": 1,
            "plugin_id": "e621",
            "capabilities": {"tagger": True, "processor": False, "source": False},
        },
    })

    # ── Main request loop ─────────────────────────────────────────────────────
    while True:
        line = sys.stdin.readline()
        if not line:
            break  # stdin EOF — daemon closed the pipe; exit cleanly.

        if len(line) > MAX_LINE:
            sys.stderr.write("e621: oversized line received\n")
            sys.exit(1)

        try:
            req = json.loads(line)
        except json.JSONDecodeError as exc:
            sys.stderr.write(f"e621: bad JSON in request: {exc}\n")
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
                md5 = file_ref.get("md5") or None
                effective_rate = int(runtime.get("rate_limit_per_min", rate_per_min))
            except (TypeError, ValueError) as exc:
                err_response(
                    req_id,
                    "bad_request",
                    f"e621: invalid request params: {type(exc).__name__}",
                    retryable=False,
                )
                continue

            rate_limiter.update_rate(effective_rate)

            if not md5:
                log("debug", "e621: no md5 in FileRef, returning empty tags")
                write({"id": req_id, "result": {"tags": []}})
                continue

            url = build_url(base_url, md5, username, api_key)
            safe_url = redact_url(url)

            rate_limiter.wait()
            data, status, errmsg = fetch_json(url, ua, timeout_s)

            # HTTP 503 (e621 rate-limit) or 429: back off and retry once.
            if data is None and status in (503, 429):
                log("info", f"e621: HTTP {status}; backing off {retry_sleep_s}s and retrying")
                time.sleep(retry_sleep_s)
                rate_limiter.wait()
                data, status, errmsg = fetch_json(url, ua, timeout_s)

            # Auth failures get a clear, credential-pointing message (no key echo).
            if data is None and status in (401, 403):
                err_response(
                    req_id,
                    "auth_failed",
                    "e621: authentication failed — check your username and api_key "
                    "settings (e621.net → Account → Manage API Access)",
                    retryable=False,
                )
                continue

            if data is None:
                retryable = (status == 0 or status >= 500 or status == 429)
                err_response(
                    req_id,
                    "lookup_failed",
                    f"e621 HTTP {status}: {scrub_secret(errmsg or '', api_key)} (url: {safe_url})",
                    retryable=retryable,
                )
                continue

            # Parse posts from the response body. Any unexpected shape degrades to
            # a per-request error envelope — never crash the whole process.
            # NOTE: exception messages exclude `url` to avoid leaking the api_key.
            try:
                if isinstance(data, dict):
                    posts = data.get("posts")
                    if isinstance(posts, dict):
                        posts = [posts]
                    elif not isinstance(posts, list):
                        posts = []
                elif isinstance(data, list):
                    posts = data
                else:
                    posts = []

                if not posts:
                    write({"id": req_id, "result": {"tags": []}})
                    continue

                post = posts[0]
                if not isinstance(post, dict):
                    raise TypeError(f"post element is {type(post).__name__}, expected object")

                tag_strings = extract_tags(post)
                source_urls = extract_sources(post)

            except Exception as exc:  # noqa: BLE001
                err_response(
                    req_id,
                    "parse_failed",
                    f"e621 response parse error: {type(exc).__name__}: "
                    f"{scrub_secret(str(exc), api_key)}",
                    retryable=False,
                )
                continue

            tags_out = [{"tag": t, "origin": "e621"} for t in tag_strings]
            result_out = {"tags": tags_out}
            # Emit sources array (filtered, deduped) when present.
            # Daemon applies http(s) filter and normalization.
            if source_urls:
                result_out["urls"] = source_urls
            write({"id": req_id, "result": result_out})

        else:
            write({
                "id": req_id,
                "error": {
                    "code": "unsupported_method",
                    "message": f"e621 plugin does not support method: {method}",
                },
            })


if __name__ == "__main__":
    try:
        main()
    except BrokenPipeError:
        sys.exit(0)
    except KeyboardInterrupt:
        sys.exit(0)
