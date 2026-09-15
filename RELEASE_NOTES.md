# Naiad v0.3.149

Major additions since the v0.3.92 binary release.

## Client

- **Publish tags to a community repo.** Preview and choose tag sources, then push
  tags for selected files or your whole library. Progress runs in the background;
  a local ledger avoids resending tags already published.
- **Bulk manual tagging.** Add one tag to every file in a tagging session without
  installing a plugin. Bounded local writes show progress and support safe retries.
- **Faster browsing workflows.** Saved searches, a reorganized browsing sidebar,
  improved keyboard selection, and taskbar/dock progress keep large libraries manageable.
- **Clearer failures and stronger privacy controls.** Better search, startup,
  plugin-save and push feedback; servers cannot override your configured privacy ceiling.

## Server

- **A moderation console.** Review contributors and submissions, remove unwanted
  mappings, and manage bans through a browser interface on a dedicated listener.
- **Better operational visibility.** Long bridge imports, sync passes and bulk
  writes report progress; server statistics and moderation queries are improved.
- Includes the compact **attr-v2** tag format introduced in v0.3.92. Update older
  servers before serving newly ingested attr-v2 data.

## Fixes and source builds

More reliable folder watching, backups, file-location tracking, plugin settings,
dialog focus and selection. Pushes preserve their confirmed selection after the
dialog closes. Fresh desktop builds stage their daemon correctly, and CI now
validates the desktop shell alongside the frontend and Rust workspace.

## Downloads

- **Windows client:** `Naiad-0.3.149-windows-x64-portable.zip`. Extract the whole
  archive and run `naiad-desktop.exe`. Requires Microsoft Edge WebView2 Runtime;
  Python 3 is needed only for the bundled Python plugins.
- **Linux server:** `naiad-repo-0.3.149-x86_64-unknown-linux-musl.tar.gz`. Extract
  it and follow the included `README.md` and `repo.toml` sample.
- **Build your own:** the public source includes the client, server, plugins,
  lockfiles and packaging scripts. Follow the repository README.

Keep your library databases, configuration, keys and plugins when upgrading.
Back up library/server data before the first run of a new version. Verify
downloads against the accompanying `SHA256SUMS.txt`.
