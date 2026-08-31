#!/usr/bin/env python3
"""
Naiad booru hash-lookup tagger plugin.

Queries danbooru or gelbooru for tags matching a file's SHA-256 hash.
stdlib only — no pip dependencies. Requires Python 3.6+.

Protocol: newline-delimited JSON over stdin/stdout (Naiad plugin protocol v1).
Log to stderr; never print non-JSON to stdout.

Lookup shapes
-------------
  danbooru : GET <base>/posts.json?tags=sha256:<sha256>[&login=<u>&api_key=<k>]&limit=1
  gelbooru : GET <base>/index.php?page=dapi&s=post&q=index&json=1&tags=sha256:<sha256>&limit=1

Gelbooru normally indexes by MD5 rather than SHA-256; sha256 tag search is
best-effort (may return empty results when the post isn't indexed by sha256).

Category → namespace mapping
----------------------------
  0  general   →  (bare, no namespace)
  1  artist    →  artist:
  3  copyright →  series:   (naiad convention — copyright → series)
  4  character →  character:
  5  meta      →  meta:

danbooru supplies per-category tag fields (tag_string_artist, …), so its tags
are fully namespaced.  gelbooru's dapi `json=1` response, by contrast, carries
only a FLAT space-separated `tags` string with no per-tag category — so in v1
gelbooru tags are emitted BARE (unnamespaced).  The category map above is
applied to gelbooru only if a response happens to include an extended per-tag
list (`tags` as [{name,type}, …]); the standard dapi response does not.
"""

import json
import sys
import time
import urllib.request
import urllib.error
import urllib.parse

# ── Constants ──────────────────────────────────────────────────────────────────

MAX_LINE = 1024 * 1024  # 1 MiB per-line protocol cap

# Booru tag-category id → naiad namespace prefix (empty = bare tag).
CATEGORY_NS = {
    0: "",           # general
    1: "artist",
    3: "series",     # copyright → series (naiad convention)
    4: "character",
    5: "meta",
}

# Default base URLs — overridden by the `base_url` setting in tests.
SITE_DEFAULTS = {
    "danbooru": "https://danbooru.donmai.us",
    "gelbooru": "https://gelbooru.com",
}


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

def scrub_secret(text: str, secret: str) -> str:
    """Strip a secret value out of arbitrary text before it enters an error
    envelope or log line.

    A scheme-less `base_url` makes urllib raise
    ``ValueError("unknown url type: '<full url with api_key>'")``, which would
    otherwise carry the api_key into the `lookup_failed` message the daemon logs
    and shows in the UI. The URL carries the key in its ``urlencode``d form, so
    a raw substring replace is not enough: an api_key containing characters
    urlencode escapes (``+ / = %`` …) would slip through. Redact the raw value
    *and* both percent-encoded spellings (`quote_plus`, used by `urlencode`, and
    `quote`).
    """
    if not secret or not text:
        return text
    for form in (secret, urllib.parse.quote_plus(secret),
                 urllib.parse.quote(secret, safe="")):
        if form:
            text = text.replace(form, "[REDACTED]")
    return text


def build_danbooru_url(base: str, sha256: str, username: str, api_key: str) -> str:
    params = {"tags": f"sha256:{sha256}", "limit": "1"}
    if username:
        params["login"] = username
    if api_key:
        params["api_key"] = api_key
    return f"{base}/posts.json?{urllib.parse.urlencode(params)}"


def build_gelbooru_url(base: str, sha256: str, username: str, api_key: str) -> str:
    params = {
        "page": "dapi",
        "s": "post",
        "q": "index",
        "json": "1",
        "tags": f"sha256:{sha256}",
        "limit": "1",
    }
    if api_key:
        params["api_key"] = api_key
    if username:
        params["user_id"] = username
    return f"{base}/index.php?{urllib.parse.urlencode(params)}"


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
        req = urllib.request.Request(url, headers={"User-Agent": "naiad-booru-plugin/1.0"})
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            status = resp.status
    except urllib.error.HTTPError as exc:
        return None, exc.code, str(exc)
    except urllib.error.URLError as exc:
        return None, 0, str(exc.reason)
    except Exception as exc:  # noqa: BLE001
        return None, 0, str(exc)

    # Gelbooru-family dapi (like rule34) returns an EMPTY body (HTTP 200,
    # Content-Length: 0) when no post matches — a "no results" signal, not a
    # failure. json.loads would raise "Expecting value: line 1 column 1
    # (char 0)" and get misreported as `HTTP 0`. Treat an empty body as an
    # empty result set so the caller emits empty tags.
    if not raw.strip():
        return [], status, None

    try:
        return json.loads(raw), status, None
    except Exception as exc:  # noqa: BLE001
        # Non-empty but non-JSON body (e.g. an HTML error page). Report with the
        # real HTTP status so retry logic doesn't treat it as a network drop.
        return None, status, f"non-JSON body ({len(raw)} bytes): {exc}"


def extract_post(site: str, data):
    """Pull the first post object out of a danbooru/gelbooru response body.

    Tolerates the shape variations seen across sites, mirrors, and API
    versions, returning `None` when there is no usable post (empty results).
    Returns the post dict, or `None`. Raises only if a post is present but is
    not a JSON object (caller converts that to a per-request error envelope).
    """
    if site == "gelbooru":
        # Gelbooru dapi wraps posts under "post" (json=1) or returns them at
        # the top level (older/plain).  "post" may be a list OR — on some
        # mirrors and single-result responses — a bare object.
        if isinstance(data, dict):
            posts = data.get("post")
        else:
            posts = data
    else:
        # Danbooru returns a JSON array; some proxies wrap in {"posts": [...]}.
        if isinstance(data, dict):
            posts = data.get("posts")
        else:
            posts = data

    if posts is None:
        return None
    if isinstance(posts, dict):
        # A single post object rather than a one-element list.
        return posts
    if isinstance(posts, list):
        if not posts:
            return None
        first = posts[0]
        if not isinstance(first, dict):
            raise TypeError(f"post element is {type(first).__name__}, expected object")
        return first
    raise TypeError(f"unexpected posts container: {type(posts).__name__}")


def parse_tags_danbooru(post: dict, min_score: int) -> list:
    """Extract canonical tag strings from a danbooru post JSON object."""
    try:
        score = int(post.get("score", 0) or 0)
    except (TypeError, ValueError):
        score = 0
    if score < min_score:
        return []

    # danbooru provides tags grouped by category in string fields:
    #   tag_string_general, tag_string_artist, tag_string_character,
    #   tag_string_copyright, tag_string_meta
    # and a flat tag_string. We iterate the grouped fields for namespace mapping.
    result = []

    category_fields = [
        ("tag_string_artist",    "artist"),
        ("tag_string_character", "character"),
        ("tag_string_copyright", "series"),   # copyright → series
        ("tag_string_meta",      "meta"),
        ("tag_string_general",   ""),
    ]
    for field, ns in category_fields:
        raw = post.get(field, "") or ""
        for tag in raw.split():
            tag = tag.strip()
            if not tag:
                continue
            if ns:
                result.append(f"{ns}:{tag}")
            else:
                result.append(tag)
    return result


def extract_source_urls(site: str, post: dict) -> list:
    """Extract source URLs from a danbooru/gelbooru post object.

    Returns a list of URL objects with a per-site origin hint, or an empty list.
    The `source` field is normally a single string (often empty for posts with
    no known source).  Some danbooru mirrors return `source` as an array —
    both shapes are handled defensively.  Emit each non-empty entry; the daemon
    applies http(s) filtering and normalization.  Never emit the plugin's own
    request URL (which carries the api_key).
    """
    raw = post.get("source")
    # Normalise to a list for unified processing.
    if isinstance(raw, str):
        candidates = [raw]
    elif isinstance(raw, list):
        candidates = raw
    else:
        candidates = []

    urls = []
    for s in candidates:
        if not isinstance(s, str):
            continue
        s = s.strip()
        if s:
            urls.append({"url": s, "origin": site})
    return urls


def parse_tags_gelbooru(post: dict, min_score: int) -> list:
    """Extract canonical tag strings from a gelbooru post JSON object."""
    try:
        score = int(post.get("score", 0) or 0)
    except (TypeError, ValueError):
        score = 0
    if score < min_score:
        return []

    # gelbooru returns tags in a flat `tags` string with no category info
    # in the standard search endpoint. Use the `tag` list when available
    # (API v2 with extended response), otherwise fall back to the flat string.
    if "tags" in post and isinstance(post["tags"], list):
        # Extended API response: each element has {name, type}
        result = []
        for t in post["tags"]:
            name = (t.get("name") or "").strip()
            if not name:
                continue
            cat = t.get("type", 0) or 0
            ns = CATEGORY_NS.get(int(cat), "")
            result.append(f"{ns}:{name}" if ns else name)
        return result

    # Flat tag string — no category info available; emit as bare tags.
    flat = post.get("tags", "") or ""
    return [t for t in flat.split() if t]


# ── Rate limiter ───────────────────────────────────────────────────────────────

class RateLimiter:
    """Token-bucket rate limiter using monotonic clock."""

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
        sys.stderr.write("booru: oversized line during handshake\n")
        sys.exit(1)

    try:
        req = json.loads(line)
    except json.JSONDecodeError as exc:
        sys.stderr.write(f"booru: bad JSON during handshake: {exc}\n")
        sys.exit(1)

    if req.get("method") != "initialize":
        sys.stderr.write("booru: expected initialize, got: {}\n".format(req.get("method")))
        sys.exit(1)

    req_id = req.get("id", 0)
    params = req.get("params", {}) or {}
    settings = params.get("settings", {}) or {}

    # Read settings — defaults must match plugin.toml.
    site = str(settings.get("site", "danbooru") or "danbooru")
    api_key = str(settings.get("api_key", "") or "")
    username = str(settings.get("username", "") or "")
    rate_per_min = int(settings.get("rate_limit_per_min", 60) or 60)
    min_score = int(settings.get("min_score", 0) or 0)
    timeout_s = int(settings.get("timeout_s", 30) or 30)
    base_url_override = str(settings.get("base_url", "") or "")

    # NEVER log api_key — it is secret.

    # Resolve the base URL for the chosen site.
    if base_url_override:
        base_url = base_url_override.rstrip("/")
    else:
        base_url = SITE_DEFAULTS.get(site, SITE_DEFAULTS["danbooru"])

    # Determine per-record origin based on the chosen site.
    origin = site  # "danbooru" or "gelbooru"

    rate_limiter = RateLimiter(rate_per_min)

    # Reply with the initialized response.
    write({
        "id": req_id,
        "result": {
            "protocol_major": 1,
            "protocol_minor": 1,
            "plugin_id": "booru",
            "capabilities": {"tagger": True, "processor": False, "source": False},
        },
    })

    # ── Main request loop ─────────────────────────────────────────────────────
    while True:
        line = sys.stdin.readline()
        if not line:
            break  # stdin EOF — daemon closed the pipe; exit cleanly.

        if len(line) > MAX_LINE:
            sys.stderr.write("booru: oversized line received\n")
            sys.exit(1)

        try:
            req = json.loads(line)
        except json.JSONDecodeError as exc:
            sys.stderr.write(f"booru: bad JSON in request: {exc}\n")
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
            sha256 = file_ref.get("sha256") or None

            # Apply runtime overrides.
            effective_rate = int(runtime.get("rate_limit_per_min", rate_per_min))
            effective_min_score = int(runtime.get("min_score", min_score))
            rate_limiter.update_rate(effective_rate)

            if not sha256:
                # No sha256 available for this file — return empty.
                write({"id": req_id, "result": {"tags": []}})
                continue

            # Build the lookup URL for the chosen site.
            if site == "gelbooru":
                url = build_gelbooru_url(base_url, sha256, username, api_key)
            else:
                url = build_danbooru_url(base_url, sha256, username, api_key)

            # Rate-limit before issuing the HTTP request.
            rate_limiter.wait()

            data, status, errmsg = fetch_json(url, timeout_s)

            if data is None:
                # Determine retryability: 5xx / network errors are retryable;
                # 4xx (except 429) are not.
                retryable = (status == 0 or status >= 500 or status == 429)
                err_response(
                    req_id,
                    "lookup_failed",
                    f"{site} HTTP {status}: {scrub_secret(errmsg or '', api_key)}",
                    retryable=retryable,
                )
                continue

            # Parse posts from the response body.  Any unexpected body shape
            # must degrade to a per-request error envelope — never crash the
            # whole plugin process (which would drop this request AND every
            # subsequent one for the tagging session).  NOTE: the exception
            # message deliberately excludes `url`, which carries the secret
            # api_key/login query params.
            try:
                post = extract_post(site, data)

                if post is None:
                    # No matching post — return empty tags (not an error).
                    write({"id": req_id, "result": {"tags": []}})
                    continue

                # Map category → naiad namespace.
                if site == "gelbooru":
                    tag_strings = parse_tags_gelbooru(post, effective_min_score)
                else:
                    tag_strings = parse_tags_danbooru(post, effective_min_score)
                url_objects = extract_source_urls(site, post)
            except Exception as exc:  # noqa: BLE001
                # Redaction-safe: report the exception type/value only, never
                # the request URL (which contains the secret api_key).
                err_response(
                    req_id,
                    "parse_failed",
                    f"{site} response parse error: {type(exc).__name__}: "
                    f"{scrub_secret(str(exc), api_key)}",
                    retryable=False,
                )
                continue

            # Emit each tag with a per-record origin hint (within the declared
            # set ["danbooru", "gelbooru"]).  The daemon validates the hint and
            # falls back to the manifest default on mismatch.
            tags_out = [{"tag": t, "origin": origin} for t in tag_strings]
            result_out = {"tags": tags_out}
            # Emit source URLs with per-site origin hints when present.
            # Daemon applies http(s) filter and normalization.
            if url_objects:
                result_out["urls"] = url_objects
            write({"id": req_id, "result": result_out})

        else:
            write({
                "id": req_id,
                "error": {
                    "code": "unsupported_method",
                    "message": f"booru plugin does not support method: {method}",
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
