# Naiad

![CI](https://github.com/scoopscoop/naiad-net/actions/workflows/ci.yml/badge.svg)

**Browse your images, pull community tags, and make your collection searchable.**

Naiad is a local desktop media tagger inspired by
[Hydrus Network](https://hydrusnetwork.github.io/hydrus/). Add your existing folders,
fetch tags from the Naiad community repository, and use plugins to fill in the gaps.
Your images stay where they are: scanning does not copy, move, rename, or upload them.
Your library and downloaded tags remain usable offline.

> **Pre-alpha:** the desktop client, indexing, search, tagging, repo pulls, and plugins
> work today. Expect rough edges and breaking changes.

## Get running

1. **Download the Windows portable ZIP** from the
   [latest release](https://github.com/scoopscoop/naiad-net/releases/latest).
   Choose `Naiad-<version>-windows-x64-portable.zip`, rather than a source-code archive.
2. **Extract the whole ZIP** to a folder you can write to, such as `C:\Naiad`.
   Keep `naiad-desktop.exe`, `naiad.exe`, and `plugins/` together.
3. **Double-click `naiad-desktop.exe`.** The background service starts automatically;
   the loading screen opens into your gallery when it is ready.
4. **Open Settings → Library**, click **Choose folder**, select your images, then
   click **Scan**.
5. **Select a few images, right-click → Pull tags.** A fresh installation already
   subscribes to the `naiad-net` community repo. Matching tags appear in your library.

You do not need an account, Python, or a Hydrus installation for these steps.
Python is only needed for the bundled plugins described below.

The Windows app requires the **Microsoft Edge WebView2 Runtime**. If it is missing,
install the [Evergreen Runtime from Microsoft](https://developer.microsoft.com/en-us/microsoft-edge/webview2/#download-section)
and launch Naiad again.

By default, Naiad creates `naiad.db`, `thumbs.db`, and `naiad.toml` beside the
executables. This is also where it looks for `plugins/`. Keep this app folder when
upgrading: it contains your library data and settings. Your original image folders
remain separate.

## Add your files

In **Settings → Library**, choose a folder or type its full path, then click
**Scan**. Repeat for any other folders you want to include. Subfolders are scanned too.

- Naiad hashes the images, indexes them, and generates thumbnails. Scan progress
  appears in Library and in the activity panel, opened from the title-bar activity dot.
- Scanned folders are watched automatically while Naiad is running. New or changed
  images are picked up without another manual import.
- Scanning the same folder again is safe: file identity is based on content, so
  already-known images are recognized.
- Supported scan formats are **JPEG, PNG, GIF, WebP, BMP, and TIFF**
  (`jpg jpeg png gif webp bmp tiff tif`). Other files, including videos, are skipped.

Click an image to inspect it; double-click or press `Enter` to open its detail view.
Use `Ctrl`-click to select individual images, `Shift`-click for a range, or `Ctrl+A`
to select all files in the current gallery result. Press `Esc` to clear the selection.

## Pull tags from the Naiad repo

The community repository is a shared index of **file fingerprints and tags**.
It includes tags bridged from the Hydrus Public Tag Repository (PTR), so you can use
that collection without downloading the full PTR database yourself.

1. Select images in the gallery.
2. Right-click and choose **Pull tags**. Naiad queries your subscribed repos for
   the selection; follow progress in the activity panel.
3. Inspect an image to see its tags, then search the gallery using those tags.

Start with a small selection to try it out, then select a larger batch when you are
ready. Pull again later to pick up newer repo data. If a file gets no tags, the repo
may not know that exact file: a resized or edited copy has a different fingerprint.
Plugins and manual tagging can help with the remaining images.

Manage subscriptions in **Settings → Pull → Repos**. Fresh installs include
`naiad-net` at `https://v2202608398476500144.ultrasrv.de`. If your existing library
has no repo configured, paste that URL into the repo URL field and click **add**.

Community tags are kept separate from **my tags**. Pulling does not publish your
own tags. To hide an unwanted community tag, right-click its chip and choose
**Hide from repo**.

## Use plugins to find more tags

Plugins can look up files on other services or derive tags locally. The portable
ZIP includes the plugins below; configure and run them from the desktop app.

### Set up a plugin

1. Install **Python 3** if you do not already have it. Make it available through
   `python`, `python3`, or the Windows `py` launcher, then restart Naiad so it sees
   the installation. The bundled scripts use Python's standard library; no `pip`
   packages are needed.
2. Open **Settings → Plugins** and expand the plugin you want to use.
3. Fill in its settings, including credentials where required, and click **Save**
   beside each changed setting. Use **Reload** after setup or if the plugin asks
   to be restarted.

The built-in **Hydrus** importer is for reading an existing local Hydrus database.
Leave it unconfigured if you only want tags from the Naiad repo or other plugins.

| Plugin | What it finds | Setup |
| --- | --- | --- |
| [Booru](plugins/booru/README.md) | Tags from Danbooru or Gelbooru by SHA-256; Gelbooru matching is best-effort | Choose the site; optional username/API key. For anonymous Danbooru, set `rate_limit_per_min` to `10`. |
| [e621](plugins/e621/README.md) | Categorized tags and source URLs from e621 by MD5 | Username and API key |
| [rule34](plugins/rule34/README.md) | Tags and source URLs from rule34.xxx by MD5 | User ID and API key |
| [FurAffinity filename](plugins/fa-filename/README.md) | An `artist:` tag from a recognizable FurAffinity CDN filename | None; works offline |
| [FuzzySearch](plugins/fuzzysearch/README.md) | FurAffinity submission tags and links by CDN filename | FuzzySearch API key |

### Run it on your files

1. Select images in the gallery, then press **`t`** or right-click → **Tag files…**.
2. Choose one or more tagger methods from the method picker and click **Run**.
3. Review the proposed tags and select the results you want to keep, then click
   **Apply** to save them. You can leave the tagging tab while it works and return
   through the activity panel.

Try **FurAffinity filename** first if your collection has filenames such as
`1466103868.someartist_title.jpg`: it can add `artist:someartist` without credentials
or a network request. Online taggers pace requests according to their rate settings,
so large selections can take time.

Tags retain their tool origin, so searches such as `system:origin=e621` can find
files tagged by a particular source. Plugins can also add source links to the file's
**Known URLs**.

**Online plugins make direct requests to their services.** Hash lookup plugins send
the file's full lookup hash; FuzzySearch sends a search derived from its FurAffinity
filename. These requests do not use the repo's bucketed crowd cover.

To install another plugin, place its folder, including `plugin.toml`, under
`plugins/` beside your library database, then click **Settings → Plugins → Reload**.
See the [plugin authoring guide](docs/plugin-authoring-guide.md) to write your own.

## Search and add your own tags

Type tags into the gallery search bar; results filter as you type. Tags can include
a namespace, such as `character:samus` or `series:metroid`.

| Search | Finds |
| --- | --- |
| `character:samus series:metroid` | Images with both tags |
| `samus or ridley` | Images matching either tag |
| `-meta:wip` | Images without that tag |
| `character:sam*` | Character tags beginning with `sam` |
| `system:untagged` | Images with no visible tags |
| `system:imported_at<1d` | Images added within the last day |
| `name:IMG_*` | Filenames beginning with `IMG_` |
| `text:sketch` | Images whose notes match `sketch` |

Add your own tags in the inspector or detail view. For a batch, select images,
press **`t`**, and use **Manual tags** to add a tag to every file in that session.
These are saved under **my tags** and stay private unless you explicitly publish
them. No plugin is needed for manual tagging.

For more search syntax, aliases, and tag implications, see the
[quickstart reference](docs/quickstart.md).

## How crowd cover works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/naiad-tag-flow-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/images/naiad-tag-flow-light.png">
  <img src="docs/images/naiad-tag-flow-light.png" alt="Bucketed pulls: the client requests a hash prefix, receives a crowd of tag entries, and keeps its matches locally. The repo server follows Hydrus PTR updates into a compact sidecar index and serves tag buckets to clients.">
</picture>

With crowd cover enabled, a repo pull sends only the beginning of a file's hash
and asks for tags for that whole **bucket**. Many unrelated files share the prefix;
Naiad downloads their tag entries together and keeps the matches for your files
locally. No images are transferred.

For example, a bucket of roughly 3,000 file hashes gives the repo 3,000 possible
files behind your request. The crowd is made up of **files**; it does not depend
on other users being online.

In **Settings → Pull → Repos → Cover crowd**, a larger crowd gives more cover and
downloads more tag data. A smaller crowd downloads less but reveals more about
which file you might have. Dropping below the UI's 1,000-file threshold requires
an explicit **allow naked pulls** opt-in; at the extreme, pulls reveal exact hashes.

Crowd counts and download sizes are estimates. Bucketed pulls do not hide your
IP address, and repeated requests can form a recognizable pattern. See the
[privacy model](docs/design.md#7-safety--privacy-model) for the limits. Online
plugins use their own direct requests, as described above.

## How the Naiad repo gets Hydrus PTR tags

The **Hydrus Public Tag Repository** is a large community collection of file-to-tag
mappings. Naiad's repo server bridges that data so desktop clients can fetch just
the buckets they need.

1. **Seed once.** The repo operator starts from a Hydrus PTR database snapshot and
   builds a compact index ordered by SHA-256 hash. This lets the server read a whole
   bucket efficiently.
2. **Follow updates.** The bridge downloads PTR update files directly and applies
   additions and deletions to that index. It also keeps tag aliases (*siblings*) and
   implications (*parents*) in the repo's relations store. The bridge can follow
   updates while serving or sync on an operator-defined schedule.
3. **Serve Naiad clients.** Your desktop client uses the files' SHA-256 fingerprints
   to request PTR tag buckets through the normal Naiad repo protocol, alongside
   the repo's native Naiad tags.

The large import and ongoing PTR sync happen **on the repo server**. Your desktop
does not install or run Hydrus, contact the PTR directly, or download its entire
database. The bridge itself does not need a running Hydrus client after seeding.
Tag freshness depends on the repo's latest successful sync.

See [operating a repo](docs/operating-a-repo.md#serving-hydrus-ptr-tags-alongside-your-own-the-bridge)
for setup, or the bridge architecture for details.

## If something does not work

- **The desktop app will not start:** extract the ZIP completely, keep both
  executables together, and check that WebView2 is installed. From PowerShell in
  the extracted app folder, run `.\naiad-desktop.exe --console` for startup output; see
  [logging](docs/logging.md) for more detail.
- **No images after scanning:** check the folder path, supported formats, and any
  skipped-file messages in **Settings → Library**.
- **A pull fails or returns no tags:** check **Settings → Pull → Repos** and the
  activity panel. Use **Retry pull** if offered; a partially completed pull keeps
  its progress. A successful lookup can still have no match for an image.
- **A plugin is missing or failed:** check Python, the plugin's folder and settings,
  then click **Reload**. Expand its card to read the reported failure.

## Build from source or use the CLI

For a Windows desktop build, install stable Rust, Node.js 22 with npm (the version
used by CI), and the Microsoft C++ build tools. From the repository root:

```powershell
npm --prefix ui ci
npm --prefix ui run package
```

The packaging script builds the UI, background service, and desktop shell, then
writes `dist/Naiad-<version>-windows-x64-portable.zip`.

For development without packaging:

```powershell
npm --prefix ui ci
cargo build
npm --prefix ui run tauri dev
```

The desktop shell is a separate Tauri crate; `cargo build` alone builds the
background service and CLI, not the desktop window. For a headless setup, CLI
commands, or the browser UI, follow the [dev quickstart](docs/quickstart.md).

## More documentation

- [Design and architecture](docs/design.md) — data model, protocol, privacy, and roadmap.
- [Plugin authoring](docs/plugin-authoring-guide.md) — taggers, processors, and sources.
- [Operating a repo](docs/operating-a-repo.md) — host a community tag repository.
- [Logging](docs/logging.md) — diagnostics and persistent logs.

## Contributing

Naiad's day-to-day development happens in a private repository; this GitHub repo is
a curated public mirror so you can read the code and build it yourself. Bug reports
and issues are welcome here. Feature pull requests are not being accepted yet.

## License

WTFPL v2 — see [LICENSE](LICENSE).
