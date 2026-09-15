# Logging in naiad

naiad uses the `tracing` facade across the workspace. Library crates (`db`,
`indexer`, `netproto`) take the facade only — they install no subscriber, so
under tests/benches every macro is a no-op. The `core` crate is deliberately
silent (no `tracing` dependency). Subscribers are installed by the binaries:
the daemon (`init_tracing`), the repo server (`init_tracing`), and the CLI
(a `RUST_LOG`-gated stderr subscriber in the client subcommands only).

## Targets

Every event picks exactly one target from this closed set. New work reuses an
existing target, or the set is amended here and in
`crates/daemon/src/lib.rs` together.

| Target | Covers |
| --- | --- |
| `startup` | boot sequence, phase milestones, cache-warmup / catch-up completion |
| `db` | schema open/migrate, batch writers, search, relation graph, caches, vacuum, repo store reads/writes |
| `scan` | filesystem walk, hashing, metadata extraction, scan orchestration |
| `tags` | tag interning, sibling/parent merges, mapping merges |
| `watch` | file watcher lifecycle and events |
| `thumb` | thumbnail generation / serving |
| `search` | query execution surfaced to the user |
| `sync` | repo pull/submit orchestration, caps cache, all `RepoClient` round-trips |
| `http` | inbound HTTP request/response spans (both daemon and repo server) |
| `settings` | settings load / scaffold / migrate / reconcile |
| `hydrus` | Hydrus import paths: the daemon import driver, plus the `plugin-hydrus` source-read events (per-service relation/mapping boundaries, seed index-order checks) |
| `bridge` | PTR bridge subsystem: upstream PTR round-trips (session/metadata/update fetch in `ptr_client`), seed + sidecar ingest, both sync paths' per-index apply lines — the follow-loop (`sync.rs`) and the sidecar freshness path (`sidecar_sync.rs`), each `info` on a clean index and `warn` ("possible PTR format drift") on unknown content/def kinds, carrying `siblings`/`parents` counts (now the number of bridged relation rows **applied** to the RepoStore this index, #225, not skipped), `dropped_relations` (relation rows dropped for an unparseable/unknown endpoint) and `dropped_tags` — the seed relations phase's start/end `info` (`streamed`/`applied`/`siblings`/`parents`) — and the single-writer lock (#193) acquire/release (`debug`). Also `crates/server/src/bridge/fuzzysearch_ingest.rs`'s one-shot FuzzySearch-dump ingest into the attribution sidecar (`run_inner`: start/rate+eta progress/done `info` lines). Store-level relation writes (`apply_bridge_relations`) log one `debug` under `db` carrying `applied`/`unchanged`/`author`, mirroring `apply_relation` |
| `repo` | repo-store caps handler fallbacks (distinct-hash-count / store-generation reads in `http.rs`) |
| `cli` | CLI→daemon local-API round-trips: the blocking `ureq` client in `crates/cli/src/client.rs` (one `debug` line per request: `method`/`path`/`status`/`elapsed_ms`) |
| `stats` | repo-server stats subsystem: sampler, hourly rollup / prune, count recompute, stats HTTP queries |
| `mod` | repo-server moderation HTTP surface: report list, moderate, batch delete |
| `plugin` | External plugin lifecycle (spawn, handshake, quarantine, idle-shutdown, respawn), per-request errors and timeouts, protocol violations, and child stderr re-emitted line-by-line (tagged with `plugin = %id`). Also the **tagger-session dispatch envelope** for `POST /api/tagger/session/stream`, `.../apply`, and `.../unapply` (the Undo of an apply), across all tagger backends (hydrus, repo, external): a `warn` on each cannot-begin rejection (no hashes, no tagger capability, empty repo set), an `info` `tag session started`/`tag session apply started`/`tag session unapply started` (carrying `plugin`/`files`), and a terminal `info` `tag session finished`/`tag session apply finished`/`tag session unapply finished` (carrying `plugin`/`files`/result counts — `mappings_applied`/`skipped` on apply, `mappings_removed`/`skipped` on unapply — and `elapsed_ms`) — plus `tag session cancelled` when the client disconnects mid-run and `tag session apply failed`/`tag session unapply failed` (`warn`) on a rejected apply/unapply. Distinct from `hydrus`, which covers the compiled-in Hydrus plugin. The dispatch envelope itself (the `warn`/`info` lines listed above) is emitted from the HTTP handlers in `crates/daemon/src/server.rs`, not `plugins.rs` — `plugins.rs` holds the per-session `apply_session`/`unapply_session` worker loops and their own per-256-file progress ticks, called by those handlers. |

## Levels

| Level | Contract |
| --- | --- |
| `error` | a failure that currently returns silently or aborts an operation |
| `warn` | a degradation the user should know about but that does not abort (dropped error arms, guard re-fetches, repo rejections, auth/ban denials) |
| `info` | one line per user-meaningful operation, carrying counts + elapsed |
| `debug` | per-branch and per-batch detail (which pull mode, per-merge-batch counts) |
| `trace` | per-item hot paths (per file, per row, per HTTP request) |

`error!` is live in the daemon on the double-failure rollback paths in
`server.rs` (repo subscribe and unsubscribe): when the `naiad.toml` write fails
*and* its DB rollback (detach / re-attach) also fails, persisted DB and toml
state diverge and the operation aborts — the one class of daemon failure that
leaves inconsistent state rather than degrading cleanly. The daemon's
`internal()` funnel (`server.rs`) additionally emits one `error!` under target
`http` (`request failed: internal server error (500)`, carrying the `error`
message) whenever any `.map_err(internal)` maps an unexpected error to a
`500`, so a daemon 500 that previously returned silently is now logged.

**Hard rule:** nothing above `trace` may be emitted from inside a per-item loop.
A loop is summarised once, at its boundary, with the aggregate count and
duration. This keeps default output bounded by the number of *operations*, not
the number of *items*, and keeps per-item instrumentation free when `trace` is
disabled.

**Progress ticks are boundaries, not items.** `CLAUDE.md` ("Progress & logging
for long / bulk work") requires that anything running longer than a beat shows
periodic progress in `naiad.log` at the default level. A tick emitted on a fixed
cadence — every N items, where N is large enough that a full run produces tens
of lines, not thousands — counts as a batch boundary and is `info`. Cadences in
use: 256 files (tagger apply/unapply), 1 000 files (scan), 4 096 rows
(`plugin-hydrus` source reads), 50 000 rows (migration 0031, bridge sync apply,
bridge seed relation flushes are 10 000 rows), 250 000 rows (bridge seed defs),
100 000 rows (store replay), 1 M rows (PTR streaming reads). A tick carries
`done` and, when known, `total`; the done line carries `elapsed_ms`. The
preferred shape is a pure cadence helper next to the loop
(`is_session_write_progress_tick`, `is_migration_progress_tick`,
`is_import_progress_tick`) so the boundary is unit-tested and never fires on
`0`; the bridge and store ticks predate that pattern and use an inline chunk
check. The 2026-09 audit (`docs/perf/2026-09-progress-audit.md`) lists every
operation and the lines it now emits: tagger apply/unapply (`plugin`), Hydrus
library/relations import and `plugin-hydrus` source reads (`hydrus`), watch
root registration (`watch`), cache warmup (`startup`), whole-repo / per-file
pull and relation merges (`sync`, `db`), startup catch-up rescan (`scan`),
post-scan reconcile and session GC (`db`), mid-session relation-graph rebuilds
(`db`: `relation graph rebuild started` / `relation graph merged; building
completion overlay` / `relation graph built`, all `info`, carrying `services`
and `relation_version`, the progress and done lines `elapsed_ms`; the
same rebuild is reported live in `GET /api/health` under `relations` so the UI
can show it — every mapping write invalidates the cached graph and the next
search rebuilds it inline), migration 0031 (`db`), bridge sync /
seed / sidecar seed (`bridge`), server store bulk writers (`db`), stats jobs
(`stats`, moderator batch delete under `mod`), and PTR streaming reads
(`hydrus`).

Fields: durations as `elapsed_ms`; counts as structured fields (`rows`,
`files`, `mappings`, `edges`, `matched`), never interpolated into the message,
so a JSON subscriber can consume them.

### Desktop shell (`naiad-desktop`)

The shell uses the `log` facade (not `tracing`), installed via
`tauri-plugin-log`, registered first among plugins so it is live before the
rest of `setup` runs. Targets: stderr, plus a rotating `naiad-desktop.log`
beside `naiad.db` (1 MiB, keep-one; stderr-only if the db path can't be
resolved). Level ladder (ADR 0023, first-set-wins): `RUST_LOG` (a plain level
word only, e.g. `debug`) → `naiad.toml` `[log].level` → `info`. A
`RUST_LOG` filter directive (e.g. `sync=debug`) isn't a single level, so it's
skipped with one `warn` line and the ladder falls through. The resolved level
applies only to naiad's own crates (`app_lib`, `naiad_taskbar`); third-party
crates (tauri, wry, ...) stay at `info` regardless, so `RUST_LOG=off` quiets
our own logging but does not stop the file from growing. A browser-served UI
session has no shell log — the daemon's `naiad.log` is the record there.

## HTTP request tracing

Both the daemon and the repo server attach a `tower-http` `TraceLayer`
outermost, emitting request spans at `trace` under target `http` with
`method` / `path` / `status` / `latency_ms`. At the default `info` level this is
off, so there is no measurable per-request overhead in production.

Above that `trace` span, the repo server emits one `debug` line under `http` per
*successful* anonymous read (`served snapshot`/`served caps`/`served buckets`),
carrying the client IP (bare address, no port — a local debug aid, off at the
default `info`), the requested `domain` and bucket count, and the returned byte
size plus hash/tag or change counts. On the write path the repo server also emits one `warn` line under `http` when a signed submission or relation is rejected for a bad signature (`submission signature rejected` / `relation signature rejected`, carrying `author` and `error`), mirroring the existing `auth failed` warning. The read path likewise emits one `warn` line under `http` (`bucket request rejected: unsupported protocol version`, carrying `client`/`version`/`error`) when a bucket request's protocol version falls outside the server's supported range. The same handler additionally emits a `warn` under `http` on each of its other bucket-request validation rejections — since-length mismatch, a sha256 prefix-bits floor violation, an unsupported `since` on a snapshot-mode domain, and a malformed bucket key (`bucket request rejected: ...`, each carrying `client`) — so no bucket-read 400 is silent. The repo server also emits one fieldless `warn` line under `http` when a write handler (`submit`/`relations submit`/`report`/`moderate`) is refused because the repo is serving read-only (#202), messages `submit rejected: repo is read-only` / `relation submit rejected: repo is read-only` / `report rejected: repo is read-only` / `moderate rejected: repo is read-only`. The three authenticated write handlers that parse their body by hand (`submit`/`report`/`moderate`) each also emit one `warn` line under `http` when that body is malformed JSON (`submission body rejected: malformed JSON` / `report body rejected: malformed JSON` / `moderate action body rejected: malformed JSON`, carrying the authenticated `key` and the parse `error`), so a post-auth 400 on a bad body is no longer silent. On the daemon side, the two request-guard middlewares now each emit one `warn` line under `http` when they reject a request: the cross-origin/CSRF guard (`request rejected: cross-origin (CSRF guard)`, carrying `method`/`path`/`sec_fetch_site`/`origin`) and the non-local connection guard (`connection rejected: non-local peer`, carrying `peer`/`method`/`path`), so a daemon 403 from either guard is no longer silent. The daemon's `GET /file/{hash}` handler additionally logs its failure paths under `http` (previously silent, unlike the sibling thumbnail handler): a `debug` line (`file request: no present location`, carrying `hash`) when the hash has no present location, and a `warn` line (`file read failed for present location`, carrying `hash` and the IO `error`) when the on-disk read fails despite the DB reporting the location present — a genuine degradation that was invisible. The repo server's `relations_handler` now also logs its 500 funnel under `http` at `error`: `"relations: store error"` (carrying `error`) when the store call fails, and `"relations: task join error"` (carrying `error`) when the blocking task panics — mirroring `snapshot_handler` exactly and closing the last silent read-handler 500 in the repo server. On the client side the `sync` round-trip
lines now also carry `tags` (all of them) and `body_len` (`fetched snapshot` and
the per-chunk `fetched bucket chunk` line), and the daemon's incremental
`pull_domain_delta` logs a `debug` boundary summary
(`keys`/`since_zero`/`changes`/`mappings`/`cursor`). The `RepoClient` write/relation/report methods (`submit`/`submit_relation`/`fetch_relations`/`fetch_relations_since`/`report`/`fetch_reports`/`moderate`) already emit a `warn` under `sync` when the repo rejects a request (`repo rejected submission` / `repo rejected relation` / `repo rejected report` / `repo rejected report fetch` / `repo rejected moderation`, carrying `url`/`code`/`reason`); they now also emit a `warn` under `sync` when the repo is unreachable (a transport failure such as connection refused, DNS failure, or timeout, carrying `url`/`error`), mirroring those repo-rejection warns so a repo-unreachable failure is no longer silent while a repo-rejection is logged. Additionally, the daemon
emits one `debug` line per request window during bucketed pulls at level `debug`
under target `sync`, message `pull window`, with fields `repo`/`domain`/`window`/`done`/`total`/`chunk_bytes`/`cumulative`/`hashes`/`tags`/`request_ms` — one line per window request, satisfying the same per-operation boundedness contract as the `#172` lines above.
On a window-level retry (#177) one additional `debug` line is emitted per shrink attempt under the same target `sync`, message `pull window retry`, with fields `repo`/`domain`/`done`/`total`/`old_window`/`new_window`/`attempt`/`reason`/`retries` — one line per retry, greppable to observe a cold-region shrink-retry recovery.
Before the first window of each domain pull (#178) one `debug` line is emitted under target `sync`, message `first-window seed`, with fields `domain`/`advertised`/`requested_bits`/`hint_bits`/`seed_ms` — one line per domain per pull, recording which width-normalised hint (or bootstrap default) was used to size the opening window.
The apply phase of a pull (#270) is no longer silent: the merge emits one `debug` boundary line per 512 files under target `db`, message `applying pulled mappings`, with fields `service_id`/`domain`/`done`/`total`/`work_done`/`work_total` (#284, bar-only summed per-leg work)/`mappings`/`sub` (`interning`|`writing`) and `elapsed_ms` — on both the per-file and full-repo merge paths, so a multi-minute apply shows periodic progress in the log (`db` was chosen over `sync` to match the existing merge-done line's target). A 429 rate-limit wait (#270) emits one `debug` line per wait under target `sync` (`429 rate-limited; waiting before retry`, fields `retry_after_ms`/`attempt`; the `pull window retry` line's `reason` field also gains a `RateLimited` value). The per-file resume path (#270/#274) adds three `sync` lines: an `info` `resuming per-file pull from checkpoint` (repo + per-leg cursors) once per resumed pull, a `debug` `resume token stale; pulling from zero` when a token's key-list fingerprint no longer matches, and a `warn` `per-file pull failed after partial apply` (fields `repo`/`windows_done`/`windows_total`/`applied_files`/`applied_mappings`/`elapsed_ms`) once per repo whose pull failed after applying a partial.
The client push job (#292) adds eight lines under target `sync`, all emitted by
the job's single driver thread — never from inside a worker's per-row loop, so
the "nothing above `trace` from inside a per-item loop" rule holds by
construction (a worker that has to wait out a 429 reports it down the same
channel it reports results on, and the driver logs it). One `info`
`push started` (fields `repo`/`files`/`services`/`rows`/`skipped`) and one
`info` `push finished` (`repo`/`pushed`/`failed`/`skipped`/`aborted`/
`elapsed_ms`) bracket every job; one `debug` `push progress`
(`repo`/`done`/`total`/`pushed`/`failed`/`elapsed_ms`) fires every 64 rows; a
rate-limit wait emits one `debug` line **per wait** reusing the pull's exact
message `429 rate-limited; waiting before retry`, with `repo`/`retry_after_ms`
(the delay actually slept — the server's own `Retry-After` verbatim, or the
capped fallback backoff) and `attempt`, so one grep finds both the pull's and
the push's rate-limit behaviour and both report the same fields; a per-row
refusal emits `warn` `repo refused a submission`
(`repo`/`file`/`tag`/`reason`), capped at 20 per job and then replaced by a
single `warn` `further refusals not logged`; the consecutive-failure breaker
emits `warn` `push abandoned after consecutive failures`
(`repo`/`done`/`total`/`failures`) exactly **once** per job, not once per
remaining drained failure; and a swallowed ledger write emits `warn`
`submitted, but could not record the push` (`repo`/`error`) on the single-tag
path or `warn` `could not record pushed rows` (`repo`/`rows`/`error`) on the
batch path — two texts so one grep tells a one-row miss from a 128-row one,
and the one place a successful submission's bookkeeping failure is logged
rather than propagated, because the tags really are upstream.
Manual tags use `POST /api/tags/add-batch` with `{hashes, tag}` (1–256 hashes
per request). Each batch validates all files before an atomic local write.
The `tags` target logs `manual tag batch: start` with the file count and tag,
then `manual tag batch: done` with the unique file and new-mapping counts,
or `manual tag batch: failed`. A large selection sends sequential batches;
these lines show continued progress while the UI reports the overall count.

The CLI's own client (`crates/cli/src/client.rs`) emits one `debug` line per daemon round-trip under target `cli`, off at the default `warn` filter and surfaced with `RUST_LOG=cli=debug`.

## Startup progress protocol

While it boots, the daemon prints five machine-parseable lines to **stderr**
via plain `eprintln!` (deliberately not `tracing`, so they are immune to
`RUST_LOG` and format-stable). Grammar:

```
naiad-startup <step>/<total> <label>
```

- `<step>` and `<total>` are decimal integers; `<total>` is always `5`.
- `<label>` is free human text (may contain spaces and parentheticals).
- Produced by the single shared function `startup_progress_line` in
  `crates/daemon/src/lib.rs`, pinned by a format test so it cannot drift.

| Step | Label | Phase |
| --- | --- | --- |
| 1/5 | `opening database (migrations may take a while)` | opening + migrating the library DB |
| 2/5 | `loading settings` | scaffold / trust-floor migrate / repo reconcile |
| 3/5 | `opening read pool` | read-only connection pool |
| 4/5 | `preparing file watcher` (or `file watching off` with `--no-watch`) | build the (empty) watcher; roots register in the background |
| 5/5 | `binding server address` | bind the HTTP listener |

The stdout handshake `naiad daemon on http://{bound}` remains the **sole
readiness signal**; progress lines are stderr. The Tauri shell parses the
progress lines (`parse_startup_progress`) into a `daemon://progress` event and
the loading page draws a determinate bar; an old daemon (no lines) or an old
shell both degrade cleanly to the previous indeterminate behaviour.

## RUST_LOG / `[log].level` precedence

The filter directive resolves `RUST_LOG` (when set and non-blank) over
`naiad.toml` `[log].level` over the built-in default. The full precedence
ladder and TOML control surface are documented in
`docs/superpowers/specs/2026-07-06-expanded-logging-toml-control-design.md`.
Per-target tuning works as usual, e.g. `RUST_LOG=sync=debug,http=trace`.

On `naiad-repo`, the ladder is extended: `RUST_LOG` → `NAIAD_REPO_LOG_LEVEL`
→ `[log].level` → `info` (ADR 0025). `RUST_LOG` stays on top so existing
debugging habits and supervisor snippets work unchanged; `NAIAD_REPO_LOG_LEVEL`
is the deployment-shaped knob for container and service deployments.
