# FuzzySearch.net tagger plugin

Looks up tags on [FuzzySearch.net](https://fuzzysearch.net) by matching a
file's FurAffinity CDN filename against the FuzzySearch `/v1/file/furaffinity`
endpoint.

## What it does

FurAffinity CDN filenames encode the submission metadata:

```
1466103868.artistname_originalname.jpg
└────┬────┘ └───┬────┘ └────┬────┘
 unix ts    FA login    original name
           (lowercased,
            underscores
            stripped)
```

This plugin recognises that pattern, constructs the canonical search string,
and queries FuzzySearch. A successful lookup returns the **submission id**,
which becomes a `furaffinity id:` tag — letting Naiad link archived files back
to their origin even years later and matching the tag emitted by the bulk dump
ingest.

Non-FA filenames return empty tags **without spending an API request**, so
mixed libraries stay polite.

## Requirements

- Python 3 (stdlib only, no pip dependencies)
- A FuzzySearch API key (see below)
- Naiad v0.3.21 or later

## Getting an API key

FuzzySearch is a free service maintained by a single developer. Request a key
via the contact information on [fuzzysearch.net](https://fuzzysearch.net). Be
considerate: the default rate limit of 30 req/min is intentionally polite.

## Setup

1. Copy this plugin directory into `<db_dir>/plugins/fuzzysearch/`.
2. Configure your API key:

```
naiad plugin config fuzzysearch api_key=<your_key>
```

3. Reload plugins:

```
naiad plugin reload
```

## Emitted tag namespaces

| Namespace | Source | Example |
|-----------|--------|---------|
| *(bare)* | `tags[]` from the API | `wolf` |
| `artist:` | `artist` field, lower-cased | `artist:someartist` |
| `rating:` | `rating` field verbatim | `rating:adult` |
| `furaffinity id:` | FA submission id (matches dump-ingest tag) | `furaffinity id:12345678` |
| `posted:` | Date part of `posted_at` (RFC3339) | `posted:2016-06-16` |

The `rating` values from FuzzySearch are `general`, `mature`, and `adult` —
used verbatim.

If the API returns a null `artist` field, the plugin falls back to the artist
segment parsed from the CDN filename.

Deleted submissions still produce tags — their metadata remains valid for a
local archive.

## Rate limiting

FuzzySearch is a **free, one-person service**. The default rate limit is
**30 req/min** — well below any hard ceiling — and non-FA files never spend a
request. On HTTP 429 the plugin backs off and retries once before failing the
single lookup.

```
naiad plugin config fuzzysearch rate_limit_per_min=30
```

## Companion plugin

`fa-filename` is a separate offline plugin that tags files by the artist
segment of the FA CDN filename without a network call. Use it alongside
this plugin when you want artist tagging even for files FuzzySearch does not
index.

## Settings reference

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `api_key` | string | yes | FuzzySearch API key (sent as `x-api-key` header; stored in plaintext) |
| `rate_limit_per_min` | int (1–120) | no | Requests per minute (default 30) |
| `timeout_s` | int (1–300) | no | HTTP timeout in seconds (default 30) |
| `base_url` | string | no | Override API endpoint (dev/test only) |
| `retry_sleep_s` | int (0–60) | no | Back-off seconds before retry on HTTP 429 (default 5) |

## Source URL emission

When the FuzzySearch lookup resolves a single FA submission id, the plugin
derives the canonical FurAffinity view URL
(`https://www.furaffinity.net/view/<id>/`) and emits it in the `urls` field of
the `tags_for` result. This populates the **Known URLs** panel in the file
detail view. When a file resolves to multiple candidates (ambiguous id) or no
submission is found, no URL is emitted.

## Authentication

The API key is sent only as an HTTP header (`x-api-key`) and is **never
embedded in the URL or echoed in error messages**. On HTTP 401/403 the plugin
reports a clear error pointing at the `api_key` setting.
