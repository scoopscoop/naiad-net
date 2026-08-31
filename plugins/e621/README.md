# e621.net tagger plugin

Looks up tags on [e621.net](https://e621.net) by MD5 hash using the site's
`posts.json` API. Unlike rule34 (flat tags), e621 groups tags by category, so
this plugin emits **namespaced** tags.

## Requirements

- Python 3 (stdlib only, no pip dependencies)
- An e621.net account with an API key
- Naiad v0.3.20 or later

## Setup

1. Log in to e621.net and open **Account → Manage API Access**.
2. Note your **username** and generate/copy your **API key**.
3. Copy this plugin directory into `<db_dir>/plugins/e621/`.
4. Configure the credentials via naiad:

```
naiad plugin config e621 username=<your_username>
naiad plugin config e621 api_key=<your_api_key>
```

5. Reload plugins:

```
naiad plugin reload
```

## User-Agent requirement (important)

e621 **mandates a descriptive User-Agent** and **blocks generic/default library
user-agents**. This plugin sends `naiad-e621-plugin/1.0 (by <username> on e621)`,
which is why `username` is required even though anonymous reads are sometimes
possible — it identifies you to e621's admins and doubles as the API `login`.

## Authentication

Credentials are sent as the `login` (your username) and `api_key` query
parameters. The api_key is **never logged or echoed in error messages** — even
if a misconfigured `base_url` causes urllib to embed the request URL in an
exception, the key is redacted (raw and percent-encoded forms). On HTTP 401/403
the plugin reports a clear error pointing at the `username`/`api_key` settings.

**One API key per user.** Do not share a key across users or embed it in public
repositories.

## Tag format

e621 groups tags by category. They map to naiad namespaces as follows:

| e621 category | naiad tag |
|---------------|-----------|
| general | *(bare, no prefix)* |
| artist | `artist:` |
| copyright | `series:` (naiad convention) |
| character | `character:` |
| species | `species:` |
| meta | `meta:` |
| lore | `lore:` |
| invalid | *(dropped — not applied)* |

The `rating` code is expanded: `s` → `rating:safe`, `q` → `rating:questionable`,
`e` → `rating:explicit`.

Example result for a matched file:

```
solo
artist:some_artist
series:nintendo
character:pikachu
species:pokemon
meta:digital_media_artwork
rating:explicit
```

## Rate limiting

e621 hard-caps at **2 requests/second** and asks for ~1/s sustained, returning
HTTP **503** when exceeded. This plugin self-throttles to a configurable interval
(default 60 req/min = 1/s) and, on HTTP 503 (or 429), backs off for a few seconds
and retries once before failing the single lookup.

```
naiad plugin config e621 rate_limit_per_min=60
```

## Settings reference

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `username` | string | yes | e621 username; used in the User-Agent and as the API login |
| `api_key` | string | yes | API key from e621.net → Account → Manage API Access (stored in plaintext) |
| `rate_limit_per_min` | int (1–120) | no | Requests per minute (default 60; 120 = the 2 req/s ceiling) |
| `timeout_s` | int (1–300) | no | HTTP timeout in seconds (default 30) |
| `base_url` | string | no | Override API endpoint (dev/test only) |

## Source URL emission

e621 posts carry a `sources` **array** in the API response (commonly 2–4
entries). The plugin emits every non-empty http(s) entry from this array,
deduplicated, in the `urls` field of the `tags_for` result. This populates the
**Known URLs** panel in the file detail view. Empty strings and non-URL entries
are silently dropped by the daemon's URL normalization step.

## Terms and fair use

- Use your own API key; do not share it.
- Do not bypass e621's rate limits programmatically.
- Content retrieved is subject to e621.net's terms of service.
