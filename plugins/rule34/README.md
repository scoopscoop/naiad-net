# rule34.xxx tagger plugin

Looks up tags on [rule34.xxx](https://rule34.xxx) by MD5 hash using the site's
authenticated dapi endpoint.

## Requirements

- Python 3 (stdlib only, no pip dependencies)
- A rule34.xxx account with API credentials
- Naiad v0.3.12 or later (requires the `needs = ["md5"]` manifest extension)

## Setup

1. Log in to rule34.xxx and open **Account → Options → API**.
2. Note your **User ID** (numeric) and **API Key**.
3. Copy this plugin directory into `<db_dir>/plugins/rule34/`.
4. Configure the credentials via naiad:

```
naiad plugin config rule34 user_id=<your_user_id>
naiad plugin config rule34 api_key=<your_api_key>
```

5. Reload plugins:

```
naiad plugin reload
```

## Authentication requirement

Since August 2025, rule34.xxx requires authentication for all API requests.
Unauthenticated requests receive the response
`"Missing authentication. Go to api.rule34.xxx for more information"`.
This plugin detects that response and reports a clear error pointing to the
`api_key` and `user_id` settings — the key is never echoed in error messages.

**One API key per user.** The rule34.xxx terms require one key per user account;
do not share a key across multiple users or embed it in public repositories.

## Tag format

rule34's dapi returns a flat space-separated tag string with no category
information (unlike danbooru, which groups tags by artist/character/copyright).
All content tags are emitted as **bare strings** with no namespace prefix.

The `rating` field is emitted as `rating:explicit`, `rating:questionable`, or
`rating:safe` when present.

## Source URL emission

When the post's `source` field is a non-empty http(s) URL, the plugin emits it
in the `urls` array of the `tags_for` result so Naiad can store it in the
file's Known URLs. Empty and non-URL source strings are silently dropped by the
daemon's URL normalization step. Visible in the Known URLs panel in the file
detail view.

Example result for a matched file:

```
1girl
solo
long_hair
rating:explicit
```

## Rate limiting

rule34.xxx enforces approximately 60 requests per 60 seconds. This plugin
self-throttles to a configurable interval (default: 55 req/min) to stay under
the limit. On HTTP 429 it backs off for a few seconds and retries once before
failing the single lookup.

The `rate_limit_per_min` setting (default 55, max 60) can be tuned at runtime:

```
naiad plugin config rule34 rate_limit_per_min=50
```

## Settings reference

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `api_key` | string | yes | API key from rule34.xxx Account → Options → API (stored in plaintext) |
| `user_id` | string | yes | Numeric user ID from the same page |
| `rate_limit_per_min` | int (1–60) | no | Requests per minute (default 55) |
| `timeout_s` | int (1–300) | no | HTTP timeout in seconds (default 30) |
| `base_url` | string | no | Override API endpoint (dev/test only) |

## Terms and fair use

- Use your own API key; do not share it.
- Do not bypass rate limits programmatically.
- Content retrieved is subject to rule34.xxx's terms of service.
