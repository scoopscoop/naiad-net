# Plugin Authoring Guide

A guide to writing external plugins for Naiad. Covers everything from directory
layout to the wire protocol to a minimal walkthrough. For the full design
rationale, see the
External Plugin System Design spec.

---

## Table of Contents

1. [What is an external plugin?](#1-what-is-an-external-plugin)
2. [Plugin directory layout](#2-plugin-directory-layout)
3. [Manifest reference (`plugin.toml`)](#3-manifest-reference-plugintoml)
4. [Wire protocol](#4-wire-protocol)
5. [Plugin lifecycle](#5-plugin-lifecycle)
6. [Settings delivery and `naiad plugin config`](#6-settings-delivery-and-naiad-plugin-config)
7. [Origin stamping](#7-origin-stamping)
8. [Testing your plugin](#8-testing-your-plugin)
9. [Walkthrough: a minimal Python tagger](#9-walkthrough-a-minimal-python-tagger)
10. [Reference plugins](#10-reference-plugins)
11. [Security and trust model](#11-security-and-trust-model)

---

## 1. What is an external plugin?

An **external plugin** is a directory containing a `plugin.toml` manifest and
an entrypoint executable in **any language**. The Naiad daemon spawns the
entrypoint as a long-running child process and communicates with it over
**newline-delimited JSON** on stdin/stdout. Stderr from the child is captured
and re-emitted by the daemon's logging system.

External plugins implement the same three capability traits as compiled-in
plugins — `Tagger`, `Processor`, and `Source` — so nothing else in Naiad
distinguishes them. The daemon's registry, HTTP API, and CLI treat all plugins
uniformly.

**What you can build:**

- **Tagger** — given a file hash, return tags. Suitable for API lookups,
  local ML models, rule-based taggers.
- **Processor** — receive a file's hashes and its current tags; perform a side
  effect. Returns an ack. (In protocol v1 the daemon passes only the file's
  `blake3`/`sha256`, not a filesystem path — see the `process` section below.)
- **Source** — stream bulk mapping/relation records into the library (e.g. an
  offline tag dump importer).

A plugin may implement any combination of the three.

---

## 2. Plugin directory layout

```
<plugins_dir>/
  my-tagger/
    plugin.toml            # manifest — required
    entry.py               # the entrypoint named in the manifest
    requirements.txt       # managed by you; Naiad never reads this
    README.md              # optional
  another-plugin/
    plugin.toml
    entry.sh
```

**Plugins directory resolution** (first-wins):

1. `--plugins-dir <path>` on `naiad daemon`
2. `NAIAD_PLUGINS_DIR` environment variable
3. `[plugins] dir = "…"` in `naiad.toml`
4. Default: `<db_dir>/plugins/` — beside the database and `naiad.toml`

The daemon discovers plugins by scanning this directory for subdirectories that
each contain a `plugin.toml`. A directory without a manifest is silently
ignored. A directory with a malformed manifest logs an error and is skipped;
the rest of the daemon is unaffected.

The daemon **never writes** into a plugin directory. All plugin-owned state
that Naiad manages (config values, secrets) lives in daemon-owned storage, not
in the plugin folder.

---

## 3. Manifest reference (`plugin.toml`)

```toml
# ── Identity ──────────────────────────────────────────────────────────────
[plugin]
id            = "my-tagger"            # unique; ^[a-z0-9][a-z0-9._-]{0,63}$
name          = "My Tagger"            # human label shown by `naiad plugin list`
version       = "1.0.0"               # your plugin's own version (semver, informational)
description   = "Tags files using the example API."
protocol      = 1                     # plugin protocol MAJOR this plugin speaks

# ── Entry ─────────────────────────────────────────────────────────────────
[entry]
# Preferred form: declare a runtime and let the host find a working
# interpreter. The host probes candidates (py -3 / python3 / python on
# Windows; python3 / python elsewhere) by
# actually executing a canary, so the same manifest works on every OS —
# including Windows, where "python3" is usually the Microsoft Store stub
# that spawns fine and then prints an install prompt.
runtime       = "python"
script        = "entry.py"
# args        = ["--flag"]            # optional extra args after the script
#
# Escape hatch for native binaries (mutually exclusive with runtime/script):
# an argv array; argv[0] is resolved relative to the plugin dir unless it
# contains no path separator (then PATH lookup). No shell is invoked — no
# shell injection surface. Bare python3/python/py argv0s are routed through
# the same verified resolver as `runtime = "python"`.
# exec        = ["my-tagger.exe", "--serve"]
# Optional extra environment for the child (non-secret only; use settings for secrets).
# env         = { PYTHONUNBUFFERED = "1" }

# ── Capabilities ──────────────────────────────────────────────────────────
# These must exactly match what the plugin declares in its handshake.
[capabilities]
tagger        = true
processor     = false
source        = false

# ── Origin (ADR 0026) ─────────────────────────────────────────────────────
# The daemon stamps this origin on every tag this plugin emits.
# For a multi-source plugin, also declare origins = ["a", "b"] below and
# include per-tag {"tag": "...", "origin": "a"} hints in tags_for responses.
origin        = "my-tagger"

# ── Settings schema ───────────────────────────────────────────────────────
# Naiad owns storage and renders a generic settings UI from this schema.
# The plugin receives resolved values at handshake; it never reads its own config files.

[[settings]]
key           = "api_key"
type          = "string"
secret        = true          # stored in keyring; shown in plaintext in the UI/CLI; never logged; delivered over pipe only
required      = false
description   = "API key for the example service."

[[settings]]
key           = "site"
type          = "enum"
values        = ["site-a", "site-b"]
default       = "site-a"
description   = "Which site to query."

[[settings]]
key           = "rate_limit_per_min"
type          = "int"
default       = 60
min           = 1
max           = 600
description   = "Max requests per minute."

[[settings]]
key           = "min_score"
type          = "int"
default       = 0
runtime       = true          # may be overridden per-invocation from the UI or CLI
description   = "Minimum post score to include tags from."
```

### Field reference

**`[plugin]`**

| Field | Required | Description |
|-------|----------|-------------|
| `id` | yes | Unique plugin id. Regex: `^[a-z0-9][a-z0-9._-]{0,63}$`. Must match the directory name and the id echoed in the handshake. |
| `name` | yes | Human-readable name for UI and `plugin list`. |
| `version` | yes | Plugin's own semantic version string (informational; not the protocol version). |
| `description` | no | One-line description. |
| `protocol` | yes | Major version of the **plugin wire protocol** this plugin speaks. Naiad speaks protocol major `1` (currently `1.1`). |
| `origin` | yes¹ | Origin string the daemon stamps on tags from this plugin. ≤128 UTF-8 bytes, non-blank, no control chars (ADR 0026). |
| `origins` | no | Array of origin strings for multi-source plugins (e.g. `["danbooru","gelbooru"]`). Per-tag origin hints from `tags_for` are accepted only if they appear in this set; others fall back to the manifest default. |
| `needs` | no | Array of extra data tokens the daemon must supply before each `tags_for` call. Currently recognized values are `"md5"` and `"filename"` (see below). Omit or leave empty for standard hash-only lookups. |
| `generated` | no | Set `true` when this plugin's tags are model/inference output rather than a lookup. Naiad leaves generated services unticked by default when pushing tags to a repo. Absent = `false` = scraped. |

¹ At least one of `origin` or `origins` is required. A plugin may declare
`origins` alone (as the bundled booru plugin does); the first entry then acts as
the default. The default origin is what a bare tag string is stamped with.

#### `needs = ["md5"]` — on-demand MD5 resolution

When a plugin declares `needs = ["md5"]` in `[plugin]`, the daemon computes the
MD5 hex digest of the file (by streaming it from disk) before each `tags_for`
call and populates `FileRef.md5` in the request.

```toml
[plugin]
id     = "rule34"
# …
needs  = ["md5"]
```

- **Plugins that omit `needs` incur zero extra file I/O** — the daemon skips the
  MD5 step entirely.
- If the file is missing or unreadable when the daemon tries to compute the hash,
  `FileRef.md5` is `null` (not an error). The plugin should handle this gracefully
  (e.g. return an empty tag list).
- MD5 is not stored in naiad's database; it is computed fresh on each call.
- Unknown `needs` tokens are rejected at manifest parse time so typos fail loud.

#### `needs = ["filename"]` — present-location basenames

When a plugin declares `needs = ["filename"]` in `[plugin]`, the daemon
populates `FileRef.filenames` with an **ordered, deduplicated array of
basenames** for the file's *present on-disk locations* (paths that exist at
call time). If no present location is found, the field is omitted from the
request.

```toml
[plugin]
id     = "fa-filename"
# …
needs  = ["filename"]
```

Wire example — the `file` object inside a `tags_for` params:

```json
{"blake3": "9f86d0…", "filenames": ["1466103868.artist_pic.jpg"]}
```

- **Cap:** at most **8** basenames are returned (order-preserving). Files with
  more than 8 present paths have the remainder silently dropped.
- **Present-only:** paths that exist on disk are included; offline or deleted
  paths (e.g. from a detached repository) are excluded.
- **Basenames only:** full paths are never sent — only the last component of
  each path.
- **Absent when empty:** if there are no present paths the `filenames` key is
  omitted from `file` entirely. Plugins should treat a missing or empty
  `filenames` array as "no usable filename" and return an empty tag list.
- The field is absent when the plugin does not declare `needs = ["filename"]`,
  even if the file has on-disk paths.

**`[entry]`**

| Field | Required | Description |
|-------|----------|-------------|
| `runtime` | one of runtime/exec | Declared runtime, currently `"python"`. The host resolves a verified interpreter at spawn time (`py -3` / `python3` / `python` on Windows, `python3` / `python` elsewhere — first one that actually runs Python 3), so the manifest stays host-agnostic. |
| `script` | with `runtime` | Script passed to the resolved interpreter, relative to the plugin dir. |
| `args` | no | Extra arguments after `script` (only valid with `runtime`). |
| `exec` | one of runtime/exec | Raw argv array for native binaries. `argv[0]` is resolved relative to the plugin directory unless it contains no path separator (then PATH lookup). Never a shell string. Mutually exclusive with `runtime`/`script`/`args`. Legacy bare `python3`/`python`/`py` argv0s are upgraded to the verified resolver automatically (they now require a working Python **3**; to run a literal local binary with one of those names, use a path-y argv0 like `./python`). |
| `env` | no | Extra environment variables for the child (non-secret only). |

**`[capabilities]`** — three booleans: `tagger`, `processor`, `source`. The
plugin's handshake must declare the identical set; a drift fails the handshake.

**`[[settings]]`** — array of setting descriptors. Each has:

| Field | Description |
|-------|-------------|
| `key` | Unique within the plugin. |
| `type` | One of `string`, `int`, `bool`, `enum`. |
| `secret` | `true` → stored in keyring; delivered over pipe only. Displayed in plaintext in the UI/CLI (spawn-time logging still redacts). |
| `required` | `true` → plugin refuses to start if no value is configured. |
| `default` | Value used when none is configured. |
| `runtime` | `true` → may be overridden per-invocation. |
| `description` | Shown in the settings UI. |
| `values` | Required for `type = "enum"`. Array of valid strings. |
| `min` / `max` | Optional inclusive bounds for `type = "int"`. |

---

## 4. Wire protocol

### Framing

All communication is **newline-delimited JSON (UTF-8)** over stdin/stdout.
One JSON object per line, LF-terminated. `serde_json` compact output guarantees
no embedded newlines.

- **stdout is the response channel only.** Stray non-JSON output (e.g. a debug
  `print`) is a protocol violation on that line and will get the plugin killed.
  Log to **stderr** instead — the daemon captures it and re-emits each line
  under the `plugin` tracing target at `debug` level, tagged with the plugin id.
- Lines longer than **1 MiB** are a protocol violation (kill).
- The daemon is the only requester in protocol v1.

### Message shapes

**Request** (daemon → plugin):

```json
{"id": 7, "method": "tags_for", "params": { ... }}
```

**Success response** (plugin → daemon):

```json
{"id": 7, "result": { ... }}
```

**Error response** (plugin → daemon):

```json
{"id": 7, "error": {"code": "lookup_failed", "message": "API 503", "retryable": true}}
```

- `error.code` — short snake_case machine string.
- `error.message` — human text.
- `error.retryable` — optional bool (default false). Set `true` on transient
  failures (HTTP 5xx, 429, network timeouts) so callers know a retry may help.

**Notification** (no `id`) — used for `bulk_import` streaming and plugin logs:

```json
{"method": "batch", "params": { ... }}
```

Unknown fields are ignored in both directions (forward compatibility).

### `initialize` — handshake

The first message the daemon sends on spawn. It carries the protocol version
and the plugin's resolved settings (including secrets). The plugin must reply
before the **handshake timeout** (default 10 s).

Daemon → plugin:

```json
{
  "id": 0,
  "method": "initialize",
  "params": {
    "protocol_major": 1,
    "protocol_minor": 1,
    "plugin_id": "my-tagger",
    "host": {"name": "naiad", "version": "0.3.83"},
    "settings": {
      "api_key": "sk-abc123",
      "site": "site-a",
      "rate_limit_per_min": 60,
      "min_score": 0
    }
  }
}
```

Plugin → daemon (`initialized`):

```json
{
  "id": 0,
  "result": {
    "protocol_major": 1,
    "protocol_minor": 1,
    "plugin_id": "my-tagger",
    "capabilities": {"tagger": true, "processor": false, "source": false}
  }
}
```

The daemon validates three things before marking the plugin `Ready`:

1. `protocol_major` matches the daemon's (currently `1`).
2. `plugin_id` matches the manifest id and directory name.
3. `capabilities` matches the manifest `[capabilities]` exactly.

Any mismatch → kill → `Failed`.

### `tags_for` (Tagger)

Daemon → plugin:

```json
{
  "id": 12,
  "method": "tags_for",
  "params": {
    "file": {"blake3": "9f86d0...", "sha256": "2c26b4..."},
    "runtime": {"min_score": 20}
  }
}
```

- `file.blake3` is always present.
- `file.sha256` is omitted when not yet computed (treat missing as `null`).
- `file.md5` is present only when the plugin declares `needs = ["md5"]` in its
  manifest AND the daemon could compute the hash. Treat missing as `null` and
  return an empty tag list rather than erroring.
- `runtime` carries per-invocation overrides for `runtime = true` settings.

Plugin → daemon:

```json
{
  "id": 12,
  "result": {
    "tags": [
      "character:samus_aran",
      "series:metroid",
      {"tag": "artist:sakimichan", "origin": "gelbooru"}
    ]
  }
}
```

Each element is either:

- A **bare tag string** — the plugin's manifest `origin` is stamped.
- An **object** `{"tag": "...", "origin": "..."}` — the daemon uses the hint
  origin if it is in the plugin's declared origin set; otherwise it falls back
  to the manifest default and logs a warning.

Unknown/unparseable tags are skipped with a warning, never fatal.

#### Optional: `urls` and `notes` arrays (protocol 1.1)

A tagger may also include `urls` and/or `notes` in its `tags_for` result.
Both fields are **optional** — a plugin that omits them is wire-identical to
protocol 1.0 and keeps working unchanged.

```json
{
  "id": 12,
  "result": {
    "tags": [
      "character:samus_aran",
      {"tag": "artist:sakimichan", "origin": "gelbooru"}
    ],
    "urls": [
      "https://danbooru.donmai.us/posts/12345",
      {"url": "https://twitter.com/sakimichan/status/9", "origin": "danbooru"}
    ],
    "notes": [
      {"key": "description", "body": "Commission piece, 2021. Painted in..."}
    ]
  }
}
```

**`urls`** — an array; each element is either:

- A **bare URL string** — the plugin's manifest `origin` is stamped.
- An object **`{"url": "…", "origin": "…"}`** — the `origin` is a hint,
  honored only if it is in the plugin's declared origin set (`manifest.origins`);
  otherwise the manifest default is used and a warning is logged. This is the
  same hint-validation rule as per-tag origin hints.

The daemon normalizes URLs: scheme and host are lowercased, fragments are
stripped, non-http(s) URLs are dropped, and URLs over 2048 bytes are dropped.
Unknown/malformed URL elements are skipped with a warning, never fatal.

**`notes`** — an array of `{"key": "…", "body": "…"}` objects:

- `key` — required, non-empty, ≤128 UTF-8 bytes (e.g. `"ocr"`, `"description"`,
  `"transcript"`). Notes with an empty or overlong key are skipped with a warning.
- `body` — required string; plain UTF-8 of any length within the 1 MiB per-line
  protocol cap (see below). An empty body is valid and clears a prior note on
  rewrite.
- **No per-note origin hint.** Notes are stamped with the plugin's manifest
  default origin. Unknown fields inside a note object are ignored.

**Line-size limit:** a `tags_for` result that includes a large `body` still
counts toward the **1 MiB per-line protocol cap**. A dense OCR page is a few
KiB — well within the cap — but a plugin producing very large note bodies must
split them or truncate to stay under the limit. A line over the cap is a
protocol violation and the plugin is killed, exactly as today.

**Security — never emit your own request URL.** A plugin's API requests include
an `api_key` in the URL query string or headers. The `urls` array must contain
**only upstream source URLs** (the booru post page, the artist's tweet, etc.),
never the plugin's own outgoing request URL. Emitting a request URL would store
the API key in the library database in plaintext. See the `scrub_secret` helper
in the bundled `booru`/`rule34` plugins for the pattern used to redact keys from
error messages — the same care applies to any URL you emit.

### `process` (Processor)

Daemon → plugin:

```json
{
  "id": 30,
  "method": "process",
  "params": {
    "file": {"blake3": "9f86d0...", "sha256": "2c26b4..."},
    "tags": ["character:samus_aran", "rating:safe"],
    "runtime": {}
  }
}
```

The `file` object carries `blake3` (always) and `sha256` (may be `null`) — the
same shape a tagger receives. Protocol v1 does **not** pass a filesystem `path`
to processors; a processor that needs the file bytes must resolve them itself
from the hash (e.g. via the library) or is not yet supportable. Result:

```json
{"id": 30, "result": {"ok": true}}
```

### `bulk_import` (Source) — streaming

The child streams records as `batch` notifications, optional `progress`
notifications, then one terminal response.

Daemon → plugin:

```json
{"id": 41, "method": "bulk_import", "params": {"runtime": {}}}
```

Plugin → daemon (stream of notifications, then the final response):

```json
{"method": "batch", "params": {"mappings": [
  {"sha256": "2c26b4...", "tag": "character:samus", "status": "current"},
  {"sha256": "2c26b4...", "tag": "meme:old",        "status": "deleted"}
]}}
{"method": "batch", "params": {"relations": [
  {"kind": "sibling", "from": "samus", "to": "character:samus", "status": "current"},
  {"kind": "parent",  "from": "character:samus", "to": "series:metroid", "status": "current"}
]}}
{"method": "progress", "params": {"done": 8192, "total": 614000}}
{"id": 41, "result": {"mappings": 120000, "siblings": 9000, "parents": 4000}}
```

- `status` is `"current"` or `"deleted"`.
- `kind` is `"sibling"` or `"parent"`.
- Batch size is your choice; **1000 records per batch** is recommended.
- `progress.total` may be `null` if you cannot count up front.
- On error, send a terminal error response instead of the result:
  `{"id": 41, "error": {"code": "import_failed", "message": "..."}}`.
  The daemon partial-commits what it received; a re-run converges (idempotent).
- If the child dies (EOF on stdout before the terminal response), the daemon
  treats it as a mid-stream error: partial commit + `PluginError` returned.
- Backpressure is natural: the daemon reads one line and feeds it to the DB
  before reading the next. A fast plugin blocks on the OS pipe buffer — no
  protocol-level windowing needed.

### `shutdown`

Daemon → plugin:

```json
{"id": 99, "method": "shutdown"}
```

Plugin → daemon:

```json
{"id": 99, "result": {"ok": true}}
```

Then flush, close stdout, and exit on stdin EOF. If the child has not exited
within the **shutdown grace period** (default 5 s after stdin close), the
daemon sends SIGTERM; after a further 2 s, SIGKILL.

### Plugin log notifications

Instead of writing to stderr, a plugin may send structured log notifications:

```json
{"method": "log", "params": {"level": "info", "message": "Fetched 512 results"}}
```

`level` is one of `error`, `warn`, `info`, or `debug`; any other value (including
`trace` or an omitted level) is emitted at `debug`. This is an alternative to
stderr — both channels work; stderr is simpler.

### Protocol versioning

- The plugin protocol is versioned **MAJOR.MINOR**, independent of Naiad's sync
  wire version and the plugin's own `version` field.
- Naiad currently speaks **protocol 1.1**.
- **Major** must match exactly. A mismatch fails the handshake.
- **Minor** is backward-compatible: the daemon may add fields and methods within
  a major. A plugin reporting minor `0` against a daemon running minor `1` is
  accepted — the protocol is backward-compatible within a major. Plugins should
  ignore unknown fields; unknown methods should return
  `{"error": {"code": "unsupported_method", "message": "..."}}`.

---

## 5. Plugin lifecycle

Each plugin has a state machine owned by the daemon:

```
Unspawned ──first use──► Spawning ──ok──► Handshaking ──ok──► Ready
    ▲                       │                  │                │
    │ respawn on next use   │ spawn err        │ bad handshake  │ request
    │                       ▼                  ▼                ▼
    └──────── Idle ◄─────────┴──────────────── Failed ─────► Busy
                │ idle timer                                    │  ok
                ▼                                               └──► Ready
            ShuttingDown
```

- **Unspawned** — known from discovery; no process running yet.
- **Spawning / Handshaking** — process started; `initialize` sent.
- **Ready** — warm, accepting requests; idle timer counting.
- **Busy** — one request in flight (serialized per plugin — no concurrency).
- **Idle** — idle timer fired; graceful shutdown. Transparent respawn on next request.
- **Failed** — last spawn/handshake/request failed. Next use retries (respawn).
- **Quarantined** — after N consecutive failures within 60 s (default N=3), the
  daemon stops auto-respawning for a cooldown (default 5 min). Run
  `naiad plugin reload` (which re-scans the plugins directory and clears every
  plugin's quarantine) to clear it immediately.

### Idle shutdown

After the idle timeout (default 300 s / 5 min with no requests), the daemon
shuts the plugin down gracefully. It respawns transparently on the next request.
There is no persistent state in the child process — all config is re-delivered
in the next `initialize`.

### Crash isolation

A plugin crash, hang, or protocol violation **never takes down the daemon**:

- The child is killed unconditionally (bounded grace ladder above).
- The daemon reaps the child, closes the pipes, and returns a `PluginError`
  from whatever trait method was in flight.
- Every other plugin and the entire rest of the daemon continue unaffected.
- The plugin transitions to `Failed` and respawns on the next request (unless quarantined).

### Timeouts

| Timeout | Default | On expiry |
|---------|---------|-----------|
| Handshake | 10 s | kill → `Failed` |
| `tags_for` / `process` request | 30 s | kill child; return `PluginError`; next request respawns |
| `bulk_import` inter-message idle | 120 s | kill; partial-commit + error |
| Idle-shutdown (no request) | 300 s | graceful shutdown; respawn on next use |
| Shutdown grace | 5 s (+2 s to SIGKILL) | force-kill |

A per-request timeout resets on any received line for that request
(including `bulk_import` batch/progress), so a long but productive import
does not trip the timeout — only genuine silence does.

---

## 6. Settings delivery and `naiad plugin config`

### Where settings live

- **Non-secret values** are stored in the daemon's own `plugin_settings` DB table.
- **Secret values** (`secret = true`, e.g. API keys) are stored in the OS
  keyring (Secret Service on Linux, Keychain on macOS, Credential Manager on
  Windows), under service `"naiad-plugin"`, account `"<plugin_id>/<key>"`.
  - **Headless / no-keyring fallback:** a `plugins.secrets` file beside the
    database (never in the plugins directory, never in `naiad.toml`), written
    `0600`, JSON. The daemon warns once at startup when it falls back to the
    file store. If your library directory is under version control, add
    `plugins.secrets` to `.gitignore` — it must never be synced.

> **Keyring note:** a secret written while the keyring was working is invisible
> if the keyring later becomes unavailable (e.g. the session keyring is not
> unlocked on a headless boot). This is by design — the daemon falls back to the
> file store, but a value stored *only* in the keyring is not automatically
> migrated. If you move between environments, re-set secrets explicitly.

### How settings reach the plugin

Settings are delivered **only in the `initialize` handshake**, over the pipe.
They are never placed on argv (visible in `ps`), never in the child's
environment (leaks to subprocesses), and never logged (the daemon redacts any
field marked `secret` before logging the handshake params).

Precedence per key: **configured value → manifest `default` → required-but-unset ⇒ plugin refuses to start**.

### Settings UI

Every discovered plugin appears in **Settings → Plugins** as a card showing its
kind and process state. External plugins get a settings form generated from this
schema (per-field save, server-side validation); secrets are edited in plaintext.

A failed save is reported by what actually failed: a `400` shows the daemon's own
validation message under the row (write a specific `msg` — the user reads it
verbatim), a `404` says the plugin is no longer registered, anything else asks
for a retry, and a request that never reached the daemon reports connectivity.
For a `secret = true` setting the daemon's body is never relayed to the panel,
so a rejected key cannot be echoed back on screen.

The field stays editable while its write is in flight, and the user's typing
always wins: after a successful save the row is re-read from the daemon, but the
stored value only replaces the field when it still holds exactly what was
submitted. Keep that in mind when normalising a value on write — a trim or a
canonical form is reflected back into an untouched field, and silently dropped
when the user has already moved on.

### CLI

```sh
naiad plugin config <id>               # show all settings (secrets in plaintext)
naiad plugin config <id> key=value     # set one value (routes secrets to keyring)
```

Type/range/enum validation happens on write, against the manifest schema, so a
bad value is rejected immediately rather than at the next handshake.

### Runtime overrides

A setting marked `runtime = true` may be overridden per-invocation from the
point of use (future UI, or a CLI flag). The daemon merges configured values
with caller overrides and sends the effective value in the request's `runtime`
object. The child always sees a complete value; it never needs to know a
default. Secret settings are **not** overridable at runtime.

---

## 7. Origin stamping

The daemon is the origin authority (ADR 0026). Plugins are not trusted to set
their own origin; the daemon stamps it for them.

**Resolution for each tag:**

1. Default: the manifest `[plugin].origin`.
2. If the `tags_for` result includes a per-tag `{"tag": "...", "origin": "..."}`,
   the daemon uses that origin **only if** it appears in the plugin's declared
   origin set (`origin` or `origins = [...]` in the manifest). A hint outside
   the set is ignored, the manifest default is used, and a warning is logged.
3. `bulk_import` mappings do **not** carry per-record origin in protocol v1.
   The per-plugin dedicated service origin covers all bulk records.

**Resolution for each URL (protocol 1.1):** identical to the tag rule above.
A bare URL string in `urls` is stamped with the manifest default origin. A
`{"url": "…", "origin": "…"}` object's hint is honored only if the origin
appears in the manifest's declared set; otherwise the manifest default is used
and a warning is logged.

**Resolution for each note (protocol 1.1):** notes are always stamped with the
plugin's manifest default origin (no per-note origin hint in v1).

The origin string is validated at manifest load time (≤128 UTF-8 bytes,
non-blank, no control chars per ADR 0026), so it is always valid before it
reaches the database.

**Multi-source plugins** (e.g. a tagger that queries both danbooru and
gelbooru) should declare `origins = ["danbooru", "gelbooru"]` in the manifest.
The daemon creates one dedicated local service per `(plugin_id, origin)` pair.

**Generated vs scraped.** `[plugin].generated` does not change stamping at all —
it changes what Naiad does with the stamped origin when the user pushes tags to
a repo (#292): every origin this plugin declares is treated as model output and
left unticked in the push dialog by default, while a scraped origin (the
default, and every bundled plugin) is ticked. Both are honest to publish —
origin is asserted, not proven (ADR 0026) — but only one should leave by
default.

---

## 8. Testing your plugin

### Running the fixture and conformance suite

The repo ships a **fixture plugin** at `crates/plugin-host/testdata/fixture/` —
a tiny Python script that implements all three capabilities with canned,
deterministic, no-network responses. It also accepts env flags to misbehave on
demand (see below). Studying the fixture is the fastest way to understand the
full protocol.

The conformance suite (in `crates/plugin-host/tests/`) spawns the fixture and
drives every code path: happy path, crash isolation, protocol violations,
quarantine, and idempotent re-run. Run it with:

```sh
cargo test -p naiad-plugin-host
```

> **Python gate:** the fixture and conformance tests silently skip when no
> working Python 3 is resolvable (verified probe, not a bare PATH check), so
> CI passes even on a Python-less runner. If you are developing a Python
> plugin, make sure a real Python 3 is installed (any of `py`, `python3`, or
> `python` will be found).

### Fixture misbehavior knobs

Set these environment variables before running the fixture to trigger specific
failure modes (useful as patterns for your own negative tests):

| Variable | Effect |
|----------|--------|
| `FIXTURE_CRASH_ON=handshake` | Exit during the handshake |
| `FIXTURE_CRASH_ON=tags_for` | Exit during a `tags_for` response |
| `FIXTURE_STRAY_STDOUT=1` | Print non-JSON to stdout (protocol violation) |
| `FIXTURE_HANG=1` | Sleep indefinitely (triggers timeout) |
| `FIXTURE_BAD_CAPS=1` | Declare capabilities that differ from the manifest |
| `FIXTURE_WRONG_ID=1` | Echo a wrong `plugin_id` in the handshake |

### Testing your own plugin

- Write a small test harness that spawns your plugin and exchanges raw JSON
  over its stdin/stdout pipes. The fixture is a good reference for the
  expected message shapes.
- Test the handshake, each capability, and at least one error/empty-result case.
- For Python plugins: use a local stub HTTP server (`http.server` or
  `unittest.mock`) to avoid network calls in CI.
- The booru plugin's hermetic integration test lives in the host crate at
  `crates/plugin-host/tests/booru_integration.rs`: it spins up an in-process
  HTTP stub server, points the plugin's `base_url` setting at it, and drives the
  real `plugins/booru/entry.py` over the wire with no network access (and skips
  cleanly when no working Python 3 is resolvable). Use it as a template for a stub-backed test.

---

## 9. Walkthrough: a minimal Python tagger

This section builds a complete, working plugin from scratch. It tags every
file with a fixed set of tags (not useful in production, but illustrates every
required piece).

### Step 1: create the plugin directory

```sh
mkdir -p ~/.local/share/naiad/plugins/hello-tagger
cd ~/.local/share/naiad/plugins/hello-tagger
```

(Or wherever your `<db_dir>/plugins/` is, or the path you set in `naiad.toml`.)

### Step 2: write the manifest

`plugin.toml`:

```toml
[plugin]
id          = "hello-tagger"
name        = "Hello Tagger"
version     = "0.1.0"
description = "Tags every file with a fixed set of example tags."
protocol    = 1
origin      = "hello-tagger"

[entry]
runtime     = "python"
script      = "entry.py"

[capabilities]
tagger      = true
processor   = false
source      = false

[[settings]]
key         = "fixed_tag"
type        = "string"
default     = "meta:example"
description = "The tag to attach to every file."
```

### Step 3: write the entrypoint

`entry.py`:

```python
#!/usr/bin/env python3
"""
Minimal Naiad external plugin (tagger).
Protocol: newline-delimited JSON over stdin/stdout.
"""

import json
import sys


def send(obj):
    """Write one JSON line to stdout and flush."""
    print(json.dumps(obj), flush=True)


def recv():
    """Read one JSON line from stdin. Returns None on EOF."""
    line = sys.stdin.readline()
    if not line:
        return None
    return json.loads(line)


def handle_initialize(req):
    params = req["params"]
    settings = params.get("settings", {})
    # Store the resolved settings for later use.
    global FIXED_TAG
    FIXED_TAG = settings.get("fixed_tag", "meta:example")

    send({
        "id": req["id"],
        "result": {
            "protocol_major": params["protocol_major"],
            "protocol_minor": params["protocol_minor"],
            "plugin_id": params["plugin_id"],
            "capabilities": {"tagger": True, "processor": False, "source": False},
        }
    })


def handle_tags_for(req):
    # Return the configured tag for every file.
    # You may also include optional "urls" and/or "notes" arrays here (protocol 1.1).
    send({"id": req["id"], "result": {"tags": [FIXED_TAG]}})


def handle_shutdown(req):
    send({"id": req["id"], "result": {"ok": True}})
    sys.exit(0)


FIXED_TAG = "meta:example"

for line in sys.stdin:
    try:
        req = json.loads(line)
    except json.JSONDecodeError as e:
        # Log to stderr — not stdout.
        print(f"[hello-tagger] JSON parse error: {e}", file=sys.stderr, flush=True)
        continue

    method = req.get("method")
    if method == "initialize":
        handle_initialize(req)
    elif method == "tags_for":
        handle_tags_for(req)
    elif method == "shutdown":
        handle_shutdown(req)
    else:
        send({"id": req.get("id"), "error": {
            "code": "unsupported_method",
            "message": f"unknown method: {method}"
        }})
```

### Step 4: install the plugin

The daemon discovers plugins on startup (or on `naiad plugin reload`). Point
the daemon at your plugins directory:

```sh
# Either set it in naiad.toml:
#   [plugins]
#   dir = "/home/you/.local/share/naiad/plugins"
#
# Or pass it on the command line:
naiad daemon --db ~/my-library.db --plugins-dir ~/.local/share/naiad/plugins
```

### Step 5: verify it loaded

```sh
naiad plugin list
# hello-tagger   Hello Tagger   tagger   Ready
```

### Step 6: tag a file

```sh
naiad plugin tag hello-tagger <blake3-hash>
# Returns: meta:example
```

### Step 7: configure a setting

```sh
naiad plugin config hello-tagger fixed_tag=character:my-character
naiad plugin config hello-tagger    # show current values
```

---

## 10. Reference plugins

Two plugins ship with the repository:

### Fixture plugin — `crates/plugin-host/testdata/fixture/`

A conformance-testing plugin. Implements all three capabilities with canned,
deterministic responses. Also accepts env-variable knobs to misbehave on demand
(crashes, hangs, protocol violations) — the basis for the crash-isolation tests.
Study `fixture/entry.py` and `fixture/plugin.toml` for a complete, minimal
example of every capability.

### Booru hash-lookup tagger — `plugins/booru/`

The flagship real-world plugin. Tags files by SHA-256 lookup on danbooru and
gelbooru. Exercises the full surface: networking, rate limiting, an optional
`api_key` setting, an `enum` setting, and per-record origin stamping within the
declared set. See `plugins/booru/README.md` for setup and usage.

> The shipped taggers (booru, rule34, e621) store their `api_key` as a plain
> setting, not a `secret` — the keys raise rate limits rather than guard
> anything sensitive. The `secret` schema flag (above) is still supported for
> plugins whose credentials genuinely warrant keyring storage.

### e621 hash-lookup tagger — `plugins/e621/`

Tags files by MD5 lookup on e621.net via `posts.json`. Like rule34 it declares
`needs = ["md5"]`, but it maps e621's **categorised** tags to naiad namespaces
(`copyright → series:`, plus `artist:`/`character:`/`species:`/`meta:`/`lore:`,
`invalid` dropped) and expands the `s/q/e` rating. It also shows the
User-Agent discipline e621 requires: a descriptive UA that embeds the
configured username (generic library UAs are blocked), and back-off on e621's
HTTP 503 rate-limit signal. See `plugins/e621/README.md`.

### FurAffinity offline artist tagger — `plugins/fa-filename/`

Tags files by recognising the **FurAffinity CDN filename pattern**
(`<unix-ts>.<artist-login>_<original-name>.<ext>`) and emitting an `artist:`
tag. The plugin is **fully offline** — no network, no settings, no rate limits.
It runs at machine speed and is the reference implementation for
`needs = ["filename"]`. When a file's present-location basenames do not match
the FA CDN pattern the plugin returns an empty tag list without spending any
resources.

### FuzzySearch.net lookup tagger — `plugins/fuzzysearch/`

Tags FA-sourced files by **FuzzySearch.net API lookup**, using the FA CDN
filename as the search key. Requires a FuzzySearch API key (request one from
the FuzzySearch developer). Self-throttles to `rate_limit_per_min` (default 30)
to stay polite to the free, one-person service, and retries once on HTTP 429.

Tag output: bare keywords (from `tags[]`), `artist:` (from the `artist` field),
`rating:` (general / mature / adult verbatim), `furaffinity id:<id>` (the FA
submission sequence number, not the CDN timestamp; aligns with the dump ingest),
and `posted:` (YYYY-MM-DD from `posted_at`). Files whose filename does not match
the FA CDN pattern return
empty tags immediately, without spending an API request — the polite-rate-limit
promise holds even in mixed libraries.

---

## 11. Security and trust model

**Explicit trust statement:** External plugins are **trusted local code the
user installed**. A plugin runs as a child of the daemon with the daemon's
full OS privileges — it can read/write the user's files, open network
connections, and consume CPU/RAM. **The process boundary is a stability
boundary, not a security sandbox.** Naiad does not sandbox, seccomp,
containerize, or drop privileges for plugins.

What the design does guarantee:

- **Stability isolation.** A crashing/hanging plugin cannot take down or corrupt
  the daemon.
- **Secret hygiene.** Secrets never enter argv, env, logs, the plugin
  directory, `naiad.toml`, or any synced file. **Author responsibility:** if
  your plugin puts a secret in a request URL (e.g. `?api_key=…`), scrub it out
  of any error text before returning it in an error envelope — an exception can
  embed the full URL (a scheme-less `base_url` makes `urllib` raise
  `ValueError("unknown url type: '<full url>'")`), and the query carries the key
  in `urlencode`d form, so redact the raw value *and* both percent-encoded
  spellings (`quote_plus`, `quote`). See `scrub_secret` in the bundled
  `booru`/`rule34` plugins.
- **Origin integrity.** The daemon, not the plugin, asserts origin. A plugin
  cannot forge `hydrus` provenance on tags it produced.
- **No shell injection.** `[entry].exec` is an argv array spawned directly —
  no shell is invoked.
- **No code execution on discovery.** Parsing `plugin.toml` never runs the
  entrypoint.

**Accepted residual risks (documented, not mitigated in v1):** a malicious
plugin can do anything the user can; a plugin can issue network requests;
a plugin can consume resources up to the timeout/quarantine limits. Capability
sandboxing and network allowlists are future manifest-declared, host-enforced
policy — the protocol does not need to change to add them.

For the full security rationale see the
design spec §Security.
