# FurAffinity filename tagger plugin

Recognizes **FurAffinity CDN filenames** and emits a single `artist:<name>` tag.
Fully offline — no network, no rate limits, no settings required.

## What it recognizes

FA CDN filenames follow this pattern:

```
<unix-timestamp>.<artist-login>_<original-filename>.<ext>
```

Example:

```
1466103868.someartist_their_original_title.jpg
→ artist:someartist
```

**Important:** the number at the start is the **upload timestamp** — it is the
Unix time when the file was uploaded to FA's CDN. It is **not** the submission
id (those are a separate incrementing sequence assigned by FA's backend). Do not
use the timestamp to construct a submission URL.

The artist segment is the FA login **lowercased** with **underscores stripped**,
as FA's CDN pipeline normalises it. Because the artist segment never contains an
underscore, the first `_` is always the unambiguous delimiter between the artist
login and the original filename.

### Downloader compatibility

Many FA downloader tools prepend extra metadata before the FA CDN name (gallery
id, sequence number, etc.). The plugin searches the filename rather than anchoring
at the start, so it recognises the pattern even with those prefixes:

```
gallery_12_1466103868.someartist_title.png   →  artist:someartist
```

### False-positive guard

The timestamp is sanity-checked against the range `[2005-01-01, now+1 day]`.
FA launched in 2005, so a 9–10 digit number before that date is not an FA
upload timestamp. This prevents arbitrary `digits.word_word` strings from
producing spurious artist tags.

## What it emits

One tag per file (or zero if no FA filename is found):

```
artist:<fa-login>
```

Origin field: `fa-filename`.

**No URL emission.** The FA CDN filename encodes only an upload timestamp, not
the submission id — so no submission page URL is derivable from the filename
alone. Use the `fuzzysearch` plugin when you need the FA submission URL.

## Companion plugin

For full tag lookup (character, species, rating, …) use the `fuzzysearch`
plugin, which performs an API lookup by file hash. The two plugins are
complementary: `fa-filename` is instant and offline; `fuzzysearch` is richer
but requires network access and may be rate-limited.

## Requirements

- Python 3 (stdlib only, no pip dependencies)
- Naiad v0.3.21 or later

## Setup

1. Copy this plugin directory into `<db_dir>/plugins/fa-filename/`.
2. Reload plugins:

```
naiad plugin reload
```

No credentials or settings are required.
