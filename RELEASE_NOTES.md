# Naiad v0.3.92

This release brings the plugin system: Naiad can now look up tags for your files
from outside sources, using small add-on programs that you can write yourself.

## What's new since v0.3.4

- **A plugin system.** Plugins are small external programs that fetch tags for
  your files. Naiad finds them, starts them, and supervises them. Write your own
  in any language — see `docs/plugin-authoring-guide.md`.
- **Five plugins included.** A booru hash-lookup tagger, an e621 tagger, a
  rule34.xxx tagger, a FurAffinity filename reader (pulls artist and source from
  FA-style filenames), and a FuzzySearch reverse-image lookup. They ship inside
  the Windows zip and work out of the box.
- **Plugin settings in the app.** Each plugin gets its own settings page,
  including secret fields for API keys. Keys are stored locally and never
  written to logs.
- **Tagger sessions.** Run a plugin across your whole library as a supervised
  batch job. Sessions show live progress and an ETA, can be filtered and
  searched, survive restarts, and stay responsive on very large libraries
  (tested at 90,000 files).
- **Known URLs and file notes.** Plugins can attach source URLs (the booru post
  page, the artist's page) and text notes (descriptions, OCR) to files. These
  live in their own store, so they never clutter tag autocomplete or tag counts.
  Search note text with `text:word` in the search bar.
- **Clear tag provenance.** Every tag remembers where it came from — you, a
  community server, or a specific plugin — and the origins never blend.
- **Detached repos and crowd stops.** You can disconnect a library from a tag
  server cleanly, and stop privacy-crowd fetches mid-flight.
- **A leaner attribution format.** Tag servers now store attribution data with
  tag text inline (attr-v2), which makes the files smaller and faster to open.
  Servers read both the old and the new format, but only this version can serve
  newly ingested attr-v2 data — server operators should update.
- **Better server stats.** The stats page counts unique users correctly and its
  charts have proper axes.
- **Assorted fixes.** Correct base64 SHA-256 handling, a sync guard for tag
  attribution, cleaner error messages, and several plugin-dispatch bugfixes.

## Install

**Windows portable desktop app:** download the `.zip`, unzip it anywhere, and
double-click `naiad-desktop.exe` to launch. WebView2 is required (standard on
Windows 10 and 11 — no separate installation needed).

**Linux server tarball:** download the `.tar.gz`, extract it, and run
`naiad-repo` from the resulting folder. See the bundled `README.md` and
`repo.toml` for configuration.

Verify your download against `SHA256SUMS.txt`:

```
sha256sum --check SHA256SUMS.txt
```
