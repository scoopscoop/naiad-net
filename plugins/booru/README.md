# Booru Hash-Lookup Tagger

Looks up a file's tags on danbooru or gelbooru using its SHA-256 hash.

**Requires:** Python 3.6+, no pip dependencies.

---

## Installation

Copy the `booru/` directory into your library's plugins folder:

```sh
cp -r plugins/booru/ /path/to/library/plugins/booru/
```

Restart the daemon (or run `naiad plugin reload booru`) to discover the plugin.

---

## Settings

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `site` | enum | `danbooru` | Which booru to query: `danbooru` or `gelbooru` |
| `api_key` | string | — | API key for the selected site (optional; raises rate limits) |
| `username` | string | — | Username for the selected site (danbooru auth requires both `login` and `api_key`) |
| `rate_limit_per_min` | int | 60 | Max HTTP requests per minute (runtime-overridable) |
| `min_score` | int | 0 | Skip tags from posts below this score (runtime-overridable) |
| `timeout_s` | int | 30 | HTTP request timeout in seconds |

### Setting values via CLI

```sh
# Set which site to query
naiad plugin config booru site=gelbooru

# Set an API key (stored in the daemon DB in plaintext, like any other setting)
naiad plugin config booru api_key=YOUR_KEY_HERE

# Set username (danbooru requires both login + api_key for authenticated access)
naiad plugin config booru username=YOUR_USERNAME

# Adjust the rate limit
naiad plugin config booru rate_limit_per_min=10
```

All settings, including `api_key`, are stored in the daemon's own
`plugin_settings` table in plaintext — the booru key is a convenience for
higher rate limits, not a sensitive credential, so it is not routed to the OS
keyring. It is still kept out of request-error envelopes and never appears in
`naiad.toml` or any synced file.

---

## Lookup Shapes

### Danbooru

```
GET https://danbooru.donmai.us/posts.json?tags=sha256:<sha256>[&login=<u>&api_key=<k>]&limit=1
```

Danbooru indexes posts by SHA-256, so the lookup is direct. Without
credentials, the anonymous rate limit is approximately 10 requests/minute;
authenticated access allows up to 60+/minute.

### Gelbooru

```
GET https://gelbooru.com/index.php?page=dapi&s=post&q=index&json=1&tags=sha256:<sha256>&limit=1
```

Gelbooru normally indexes by MD5 rather than SHA-256. SHA-256 tag search is
best-effort: results depend on whether the post is indexed by sha256. When
results are empty, the plugin returns no tags (not an error). Use gelbooru
when danbooru doesn't have the content you care about.

---

## Tag Namespace Mapping

The plugin maps booru tag categories to naiad namespace conventions:

| Booru category | Naiad namespace | Example |
|----------------|-----------------|---------|
| general (0) | *(bare, no namespace)* | `blue_sky` |
| artist (1) | `artist:` | `artist:wlop` |
| copyright (3) | `series:` | `series:metroid` |
| character (4) | `character:` | `character:samus_aran` |
| meta (5) | `meta:` | `meta:highres` |

Note: booru copyright → naiad `series:` (not `copyright:`) — naiad uses
`series:` for franchise/work names.

**Danbooru vs gelbooru namespacing.** Danbooru's API returns per-category tag
fields (`tag_string_artist`, `tag_string_copyright`, …), so danbooru tags are
fully namespaced as above. Gelbooru's standard dapi response (`json=1`) returns
only a **flat, space-separated `tags` string with no category information**, so
in v1 **gelbooru tags are emitted bare (unnamespaced)** — e.g. `metroid`, not
`series:metroid`. Recovering gelbooru categories would require a second request
per tag against the tag API; that is out of scope for v1.

---

## Per-Record Origin

The plugin stamps every returned tag with the site that was actually queried
(`danbooru` or `gelbooru`). The daemon validates this against the manifest's
declared origin set and uses it when writing `mappings.origin_id`, so
`system:origin=danbooru` / `system:origin=gelbooru` searches work immediately.

## Source URL emission

When a danbooru or gelbooru post's `source` field is a non-empty http(s) URL,
the plugin emits it in the `urls` array of the `tags_for` result, tagged with
the per-record origin hint (`danbooru` or `gelbooru`). This populates the
**Known URLs** panel in the file detail view. Empty and non-URL source strings
(e.g. bare artist handles or scan notes) are silently dropped by the daemon's
URL normalization step.

---

## Rate-Limit Etiquette

- **Anonymous danbooru:** ~10 req/min. Set `rate_limit_per_min=10` when
  using without credentials.
- **Authenticated danbooru:** 60+ req/min. The default 60 is safe.
- **Gelbooru:** No published limit; 60 req/min is conservative and polite.
- The plugin enforces rate limits monotonically between requests. A tagging
  session over a large selection of files will pace itself automatically.

---

## Troubleshooting

- **Empty results for a file you know exists:** the hash might not match.
  Danbooru indexes sha256; gelbooru may not. Try the other site.
- **HTTP 429 / retryable errors:** reduce `rate_limit_per_min`.
- **Authentication not working on danbooru:** both `username` and `api_key`
  must be set; neither alone is sufficient.
- **Plugin not discovered:** check that the `booru/` directory is directly
  inside your plugins folder and contains `plugin.toml`.
