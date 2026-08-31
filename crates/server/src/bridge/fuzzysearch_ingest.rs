//! One-shot ingest of the FuzzySearch public dump (#264) into an attribution
//! sidecar: pure row→tags derivation, a resumable byte-offset checkpoint, and
//! the streaming driver targeting a `Sidecar` store.
//!
//! ## sha256 column encoding
//!
//! The real FuzzySearch dump encodes the `sha256` column as **standard
//! padded base64** (44 chars, e.g.
//! `mkUBtSuOHSsuUFSLnTgoGn1aiOH+jOGbcuwDkCDdYa4=`), not hex.
//! [`classify`] accepts both: 64-char hex strings are passed through as-is
//! (lower-cased); anything else is attempted as strict base64, decoded to 32
//! bytes, and then hex-encoded.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;

/// The three sites the dump carries and this tool understands.
pub const DEFAULT_SITES: [&str; 3] = ["furaffinity", "e621", "weasyl"];

/// The set of site names to ingest (lower-cased). A row whose `site` is absent
/// from this set is counted and skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteFilter(BTreeSet<String>);

impl SiteFilter {
    /// All three default sites.
    #[must_use]
    pub fn all() -> Self {
        Self(DEFAULT_SITES.iter().map(|s| (*s).to_string()).collect())
    }
    /// Is this site ingested?
    #[must_use]
    pub fn contains(&self, site: &str) -> bool {
        self.0.contains(site)
    }
    /// The sites, comma-joined in sorted order (for the checkpoint fingerprint).
    #[must_use]
    pub fn canonical(&self) -> String {
        self.0.iter().cloned().collect::<Vec<_>>().join(",")
    }
}

/// Parse a `--site furaffinity,e621` value into a [`SiteFilter`].
///
/// Lower-cases each token; an empty token (e.g. a trailing comma) is an error.
///
/// # Errors
/// Returns an error if the list is empty or contains an empty token.
pub fn parse_sites(raw: &str) -> anyhow::Result<SiteFilter> {
    let mut set = BTreeSet::new();
    for tok in raw.split(',') {
        let t = tok.trim().to_ascii_lowercase();
        if t.is_empty() {
            anyhow::bail!("--site list has an empty entry: {raw:?}");
        }
        set.insert(t);
    }
    if set.is_empty() {
        anyhow::bail!("--site list is empty");
    }
    Ok(SiteFilter(set))
}

/// The classification of one dump row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowClass {
    /// Ingest these tags for this sha256 (lower-cased ASCII; not hex-validated
    /// here — non-hex values are dropped with a warn by the bulk writer).
    Mapped { sha256: String, tags: Vec<String> },
    /// `sha256` was empty.
    SkippedNoSha,
    /// `site` not in the filter.
    SkippedSite,
    /// Structurally broken (missing id, etc.).
    Malformed,
}

/// Derive tags from one row's already-split fields (no CSV types).
///
/// `site`, `id`, `artists`, `posted_at`, `sha256` are the raw column values.
/// Order of tags: `artist:` (input order) then `<site> id:` then `posted:`.
#[must_use]
pub fn classify(
    site: &str,
    id: &str,
    artists: &str,
    posted_at: &str,
    sha256: &str,
    filter: &SiteFilter,
) -> RowClass {
    let site = site.trim().to_ascii_lowercase();
    if !filter.contains(&site) {
        return RowClass::SkippedSite;
    }
    let sha256_raw = sha256.trim();
    if sha256_raw.is_empty() {
        return RowClass::SkippedNoSha;
    }
    // Normalize the sha256 to lowercase hex regardless of whether the dump
    // encoded it as hex or as standard padded base64.
    let sha256_hex = normalize_sha256(sha256_raw);
    let sha256_hex = match sha256_hex {
        Some(s) => s,
        None => return RowClass::Malformed,
    };
    let id = id.trim();
    if id.is_empty() {
        return RowClass::Malformed;
    }
    let mut tags: Vec<String> = Vec::new();
    for a in artists.split(',') {
        let a = a.trim().to_lowercase();
        if !a.is_empty() {
            tags.push(format!("artist:{a}"));
        }
    }
    tags.push(format!("{site} id:{id}"));
    if valid_posted_date(posted_at) {
        tags.push(format!("posted:{}", &posted_at[..10]));
    }
    RowClass::Mapped {
        sha256: sha256_hex,
        tags,
    }
}

/// Normalize a raw sha256 column value to lowercase hex, or return `None` if
/// the value is unrecognisable.
///
/// Accepted forms:
/// * 64 ASCII hex chars → lower-cased as-is.
/// * Standard padded base64 (44 chars) that decodes to exactly 32 bytes →
///   `hex::encode` of those bytes.
///
/// **Note**: base64 decoding is case-sensitive; the raw value must not be
/// lower-cased before calling this function.
fn normalize_sha256(raw: &str) -> Option<String> {
    use base64::Engine as _;
    if raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        // Already hex — just lowercase.
        return Some(raw.to_ascii_lowercase());
    }
    // Try strict standard-padded base64 (case-sensitive).
    let decoded = base64::engine::general_purpose::STANDARD.decode(raw).ok()?;
    if decoded.len() != 32 {
        return None;
    }
    let arr: [u8; 32] = decoded.try_into().ok()?;
    Some(hex::encode(arr))
}

/// True when `posted_at` begins with a plausible `YYYY-MM-DD`.
#[must_use]
fn valid_posted_date(posted_at: &str) -> bool {
    let b = posted_at.as_bytes();
    b.len() >= 10
        && b[..10].iter().enumerate().all(|(i, &c)| {
            if i == 4 || i == 7 {
                c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

/// Serde default for `IngestCheckpoint::v`.
fn one() -> u32 {
    1
}

/// Resumable ingest checkpoint (sidecar `sync_state` key `ingest_ckpt`, #264 / #182 pattern).
///
/// Written inside each chunk transaction by the sidecar chunk-transaction path
/// (`flush_chunk_committing` → `write_ingest_checkpoint`): a kill loses at most
/// one chunk, and replaying a chunk is harmless (idempotent merge). `byte_offset`
/// is a clean CSV record boundary (`csv::Reader::position().byte()` after a full
/// record); resume seeks there.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IngestCheckpoint {
    /// Schema tag for forward-compat; current value 1.
    #[serde(default = "one")]
    pub v: u32,
    /// Byte offset of the next unread record (a clean record boundary).
    pub byte_offset: u64,
    /// `file_fingerprint` of the dump — the "same file?" contract.
    pub file_fp: String,
    /// Canonical (sorted, comma-joined) site filter this run used.
    pub sites: String,
    /// Origin string stamped on every row (default `fuzzysearch`).
    pub origin: String,
    /// Rows classified as `Mapped` and flushed so far (for progress + reporting).
    pub rows_done: u64,
    /// Rows skipped for empty sha256 so far (for reporting).
    pub skipped_no_sha: u64,
}

/// Fingerprint a dump file as `"{size}:{mtime_secs}:{blake3_first_64KiB_hex}"`.
///
/// Plays the same cheap "same file?" role as seed's fingerprint, with a
/// different composition: size + mtime + blake3 of the first 64 KiB.  Catches
/// truncation/replacement/edits at the head without hashing 13 GB.
///
/// # Errors
/// Returns an error if the file cannot be stat'd or read.
pub fn file_fingerprint(path: &Path) -> anyhow::Result<String> {
    use anyhow::Context as _;
    let meta = std::fs::metadata(path).with_context(|| format!("stat dump {}", path.display()))?;
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let mut f =
        std::fs::File::open(path).with_context(|| format!("open dump {}", path.display()))?;
    let mut head = Vec::with_capacity(64 * 1024);
    f.by_ref()
        .take(64 * 1024)
        .read_to_end(&mut head)
        .context("reading dump head")?;
    let digest = blake3::hash(&head);
    Ok(format!("{size}:{mtime}:{}", digest.to_hex()))
}

/// Outcome of comparing a stored checkpoint against the current run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeDecision {
    /// Same file, sites, and origin: seek to `byte_offset` and continue.
    Resume {
        byte_offset: u64,
        rows_done: u64,
        skipped_no_sha: u64,
    },
    /// Something differs: refuse and tell the operator to pass `--restart`.
    Mismatch(String),
}

/// Decide whether a stored checkpoint may resume the current run.
#[must_use]
pub fn resume_decision(
    stored: &IngestCheckpoint,
    current_fp: &str,
    current_sites: &str,
    current_origin: &str,
) -> ResumeDecision {
    if stored.v != 1 {
        return ResumeDecision::Mismatch(format!(
            "checkpoint schema v={} is unknown (expected 1); pass --restart to discard it",
            stored.v
        ));
    }
    if stored.file_fp != current_fp {
        return ResumeDecision::Mismatch(format!(
            "dump fingerprint changed (checkpoint {:?}, now {:?})",
            stored.file_fp, current_fp
        ));
    }
    if stored.sites != current_sites {
        return ResumeDecision::Mismatch(format!(
            "--site set changed (checkpoint {:?}, now {:?})",
            stored.sites, current_sites
        ));
    }
    if stored.origin != current_origin {
        return ResumeDecision::Mismatch(format!(
            "--origin changed (checkpoint {:?}, now {:?})",
            stored.origin, current_origin
        ));
    }
    ResumeDecision::Resume {
        byte_offset: stored.byte_offset,
        rows_done: stored.rows_done,
        skipped_no_sha: stored.skipped_no_sha,
    }
}

use std::time::Instant;

use crate::bridge::sidecar::{Sidecar, SidecarFormat};

/// Seed-scale chunk: mappings per flush transaction (mirrors seed's CHUNK_SIZE).
const CHUNK_SIZE: usize = 250_000;
/// Emit a progress line every this many records read.
const LOG_EVERY: u64 = 1_000_000;

/// Column indices in the dump header
/// `site,id,artists,hash,posted_at,updated_at,sha256,deleted,content_url`.
const COL_SITE: usize = 0;
const COL_ID: usize = 1;
const COL_ARTISTS: usize = 2;
const COL_POSTED: usize = 4;
const COL_SHA256: usize = 6;
const N_COLS: usize = 9;

/// Totals for the done line and tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestSummary {
    pub rows_read: u64,
    pub mapped: u64,
    pub skipped_no_sha: u64,
    pub skipped_site: u64,
    pub malformed: u64,
    /// Newly-written tag-id mappings (0 on an idempotent re-run).
    pub mappings_written: u64,
    pub distinct_hashes: u64,
}

/// Ingest a FuzzySearch dump into attribution sidecar `sc`. See module docs.
///
/// # Errors
/// Returns an error on a checkpoint mismatch (without `--restart`) or a DB/I/O
/// failure. Malformed rows are logged and counted, never fatal.
pub fn run(
    csv: &Path,
    sites: &SiteFilter,
    origin: &str,
    restart: bool,
    sc: &Sidecar,
) -> anyhow::Result<IngestSummary> {
    run_inner(csv, sites, origin, restart, sc, CHUNK_SIZE, None)
}

fn field(rec: &csv::ByteRecord, i: usize) -> &str {
    rec.get(i)
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("")
}

/// Testable core: `chunk_size` bounds the flush transaction (mappings);
/// `stop_after_chunks = Some(k)` returns right after committing the k-th chunk
/// (simulating a mid-file kill for the resume test).
pub(crate) fn run_inner(
    csv: &Path,
    sites: &SiteFilter,
    origin: &str,
    restart: bool,
    sc: &Sidecar,
    chunk_size: usize,
    stop_after_chunks: Option<u64>,
) -> anyhow::Result<IngestSummary> {
    use anyhow::Context as _;

    let file_fp = file_fingerprint(csv)?;
    let sites_canonical = sites.canonical();
    let file_size = std::fs::metadata(csv)?.len();

    // Resolve start: --restart clears; else read + validate the checkpoint.
    let mut summary = IngestSummary::default();
    let mut resume_byte: Option<u64> = None;
    if restart {
        sc.clear_ingest_checkpoint()?;
    } else if let Some(stored) = sc.read_ingest_checkpoint()? {
        match resume_decision(&stored, &file_fp, &sites_canonical, origin) {
            ResumeDecision::Resume {
                byte_offset,
                rows_done,
                skipped_no_sha,
            } => {
                resume_byte = Some(byte_offset);
                summary.mapped = rows_done;
                summary.skipped_no_sha = skipped_no_sha;
            }
            ResumeDecision::Mismatch(why) => {
                anyhow::bail!(
                    "ingest checkpoint mismatch: {why}. Pass --restart to discard it and start over."
                );
            }
        }
    }

    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_path(csv)
        .with_context(|| format!("opening dump {}", csv.display()))?;

    match resume_byte {
        Some(b) => {
            let mut pos = csv::Position::new();
            pos.set_byte(b);
            reader
                .seek(pos)
                .with_context(|| format!("seeking dump to byte {b}"))?;
            tracing::info!(
                target: "bridge",
                dump = %csv.display(),
                size = file_size,
                sites = %sites_canonical,
                origin,
                resume_byte = b,
                "fuzzysearch ingest: RESUMING"
            );
        }
        None => {
            // Fresh run: consume and discard the header line.
            let mut header = csv::ByteRecord::new();
            reader
                .read_byte_record(&mut header)
                .context("reading dump header")?;
            tracing::info!(
                target: "bridge",
                dump = %csv.display(),
                size = file_size,
                sites = %sites_canonical,
                origin,
                "fuzzysearch ingest: FRESH"
            );
        }
    }

    // Per-run intern cache (bounded; cleared at TAG_CACHE_CAP inside intern_tag).
    let mut tag_cache: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    // Buffer one entry per mapped row: (sha256 bytes, tag strings). Interning is
    // deferred to flush so it rides the chunk transaction (batched, durable).
    let mut items: Vec<([u8; 32], Vec<String>)> = Vec::with_capacity(4096);
    let mut buffered_mappings: usize = 0;
    let mut chunks_committed: u64 = 0;
    let started = Instant::now();
    let mut last_log = 0u64;
    let mut record = csv::ByteRecord::new();
    // Throttle per-row warn! calls so a 35M-row malformed dump doesn't write
    // GBs of logs.  Emit normally for the first WARN_BURST occurrences of each
    // warn site; then only every WARN_PERIOD rows, with the running count.
    const WARN_BURST: u64 = 10;
    const WARN_PERIOD: u64 = 100_000;
    let mut short_row_warns: u64 = 0;
    let mut bad_sha_warns: u64 = 0;
    let mut malformed_warns: u64 = 0;

    loop {
        // Byte offset of the record about to be read = start of the first
        // not-yet-flushed record once `buffered_mappings` is full (checkpoint boundary).
        let pos_byte = reader.position().byte();

        // Flush the accumulated chunk BEFORE processing this record, so the
        // checkpoint's byte_offset (== this record's start) excludes the buffered rows.
        if buffered_mappings >= chunk_size {
            let ck = IngestCheckpoint {
                v: 1,
                byte_offset: pos_byte,
                file_fp: file_fp.clone(),
                sites: sites_canonical.clone(),
                origin: origin.to_string(),
                rows_done: summary.mapped,
                skipped_no_sha: summary.skipped_no_sha,
            };
            flush_chunk_committing(sc, &mut tag_cache, &mut items, &mut summary, Some(&ck))?;
            buffered_mappings = 0;
            let _ = sc.checkpoint_wal(); // bound the WAL; a busy checkpoint is non-fatal
            chunks_committed += 1;
            if stop_after_chunks == Some(chunks_committed) {
                tracing::warn!(
                    target: "bridge",
                    chunks_committed,
                    "fuzzysearch ingest: stop_after_chunks reached (test hook)"
                );
                return Ok(summary);
            }
        }

        match reader.read_byte_record(&mut record) {
            Ok(false) => break, // EOF
            Ok(true) => {}
            Err(e) => {
                // IO errors on ByteRecord reads repeat forever — abort rather
                // than spinning for the rest of a multi-hour run.
                return Err(e).with_context(|| format!("reading dump record at byte {pos_byte}"));
            }
        }
        summary.rows_read += 1;

        if record.len() < N_COLS {
            short_row_warns += 1;
            if short_row_warns <= WARN_BURST || short_row_warns % WARN_PERIOD == 0 {
                tracing::warn!(
                    target: "bridge",
                    byte = pos_byte,
                    cols = record.len(),
                    total_short_rows = short_row_warns,
                    "fuzzysearch ingest: short row, skipping"
                );
            }
            summary.malformed += 1;
        } else {
            match classify(
                field(&record, COL_SITE),
                field(&record, COL_ID),
                field(&record, COL_ARTISTS),
                field(&record, COL_POSTED),
                field(&record, COL_SHA256),
                sites,
            ) {
                RowClass::Mapped { sha256, tags } => {
                    // classify already normalizes sha256 to lowercase hex;
                    // this hex::decode is a backstop for logic errors, not the
                    // primary validation path (Malformed from classify is).
                    match hex::decode(&sha256)
                        .ok()
                        .and_then(|v| <[u8; 32]>::try_from(v).ok())
                    {
                        Some(hash) => {
                            summary.mapped += 1;
                            buffered_mappings += tags.len();
                            items.push((hash, tags));
                        }
                        None => {
                            bad_sha_warns += 1;
                            if bad_sha_warns <= WARN_BURST || bad_sha_warns % WARN_PERIOD == 0 {
                                tracing::warn!(
                                    target: "bridge",
                                    byte = pos_byte,
                                    sha256 = %sha256,
                                    total_bad_sha = bad_sha_warns,
                                    "fuzzysearch ingest: sha256 not 32-byte hex, skipping"
                                );
                            }
                            summary.malformed += 1;
                        }
                    }
                }
                RowClass::SkippedNoSha => summary.skipped_no_sha += 1,
                RowClass::SkippedSite => summary.skipped_site += 1,
                RowClass::Malformed => {
                    malformed_warns += 1;
                    if malformed_warns <= WARN_BURST || malformed_warns % WARN_PERIOD == 0 {
                        tracing::warn!(
                            target: "bridge",
                            byte = pos_byte,
                            total_malformed = malformed_warns,
                            "fuzzysearch ingest: malformed row, skipping"
                        );
                    }
                    summary.malformed += 1;
                }
            }
        }

        if summary.rows_read - last_log >= LOG_EVERY {
            last_log = summary.rows_read;
            let elapsed = started.elapsed().as_secs_f64().max(1e-9);
            let rps = summary.rows_read as f64 / elapsed;
            let pct = if file_size > 0 {
                pos_byte as f64 / file_size as f64 * 100.0
            } else {
                0.0
            };
            let eta_s = if pct > 0.0 {
                elapsed * (100.0 - pct) / pct
            } else {
                0.0
            };
            tracing::info!(
                target: "bridge",
                rows_read = summary.rows_read,
                mapped = summary.mapped,
                rows_per_s = rps as u64,
                pct = format!("{pct:.1}"),
                eta_s = eta_s as u64,
                "fuzzysearch ingest: progress"
            );
        }
    }

    // Final partial chunk — no checkpoint (we clear on completion instead).
    if !items.is_empty() {
        flush_chunk_committing(sc, &mut tag_cache, &mut items, &mut summary, None)?;
    }
    sc.clear_ingest_checkpoint()?;
    sc.recompute_bridge_counts()
        .context("recomputing sidecar counts after ingest")?;
    summary.distinct_hashes = sc.cached_bridge_counts()?.map_or(0, |(h, _, _)| h);

    tracing::info!(
        target: "bridge",
        rows_read = summary.rows_read,
        mapped = summary.mapped,
        skipped_no_sha = summary.skipped_no_sha,
        skipped_site = summary.skipped_site,
        malformed = summary.malformed,
        mappings_written = summary.mappings_written,
        distinct_hashes = summary.distinct_hashes,
        elapsed_s = started.elapsed().as_secs(),
        "fuzzysearch ingest: DONE"
    );
    Ok(summary)
}

/// Intern each buffered row's tags, merge them into `bucket_map`, optionally
/// write the `ingest_ckpt` marker, and commit — all in one transaction.
fn flush_chunk_committing(
    sc: &Sidecar,
    cache: &mut std::collections::HashMap<String, u64>,
    items: &mut Vec<([u8; 32], Vec<String>)>,
    summary: &mut IngestSummary,
    checkpoint: Option<&IngestCheckpoint>,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let tx = sc
        .conn()
        .unchecked_transaction()
        .context("opening ingest chunk tx")?;
    match sc.format() {
        SidecarFormat::AttrV2 => {
            for (hash, tags) in items.drain(..) {
                summary.mappings_written += sc.merge_tag_texts(&hash, &tags)? as u64;
            }
        }
        SidecarFormat::Interned => {
            for (hash, tags) in items.drain(..) {
                let mut ids: Vec<u64> = Vec::with_capacity(tags.len());
                for t in &tags {
                    // `<site> id:N` tags (identified by the ` id:` infix) are unique per
                    // row and never re-hit across rows — caching them fills the intern
                    // cache and evicts hot artist:/posted: entries at the cap-clear.
                    // Route them through intern_tag_uncached; all other tags use the
                    // normal cached path.
                    let id = if t.contains(" id:") {
                        sc.intern_tag_uncached(t)?
                    } else {
                        sc.intern_tag(cache, t)?
                    };
                    ids.push(id);
                }
                summary.mappings_written += sc.merge_tag_ids(&hash, &ids)? as u64;
            }
        }
    }
    if let Some(ck) = checkpoint {
        sc.write_ingest_checkpoint(
            &serde_json::to_string(ck).context("serialising ingest checkpoint")?,
        )?;
    }
    tx.commit().context("committing ingest chunk")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fa() -> SiteFilter {
        SiteFilter::all()
    }

    // 64-char lowercase hex sha256 for tests that just need a valid value.
    const HEX64: &str = "aabbcc0000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn single_artist_id_and_posted() {
        let c = classify(
            "furaffinity",
            "7776031",
            "ArtistName",
            "2016-06-16T00:00:00Z",
            HEX64,
            &fa(),
        );
        assert_eq!(
            c,
            RowClass::Mapped {
                sha256: HEX64.into(),
                tags: vec![
                    "artist:artistname".into(),
                    "furaffinity id:7776031".into(),
                    "posted:2016-06-16".into(),
                ],
            }
        );
    }

    #[test]
    fn multi_artist_splits_and_normalizes() {
        let c = classify(
            "furaffinity",
            "1",
            " Alpha , Beta Cat , ",
            "2020-01-02T03:04:05Z",
            HEX64,
            &fa(),
        );
        let RowClass::Mapped { tags, .. } = c else {
            panic!("expected Mapped, got {c:?}");
        };
        // Two artists (empty trailing entry dropped), lower-cased + stripped.
        assert!(tags.contains(&"artist:alpha".to_string()));
        assert!(tags.contains(&"artist:beta cat".to_string()));
        assert_eq!(tags.iter().filter(|t| t.starts_with("artist:")).count(), 2);
    }

    #[test]
    fn empty_sha256_is_skipped_no_sha() {
        assert_eq!(
            classify("furaffinity", "1", "a", "2020-01-01", "", &fa()),
            RowClass::SkippedNoSha
        );
    }

    #[test]
    fn unknown_site_is_skipped_site() {
        assert_eq!(
            classify("deviantart", "1", "a", "2020-01-01", HEX64, &fa()),
            RowClass::SkippedSite
        );
    }

    #[test]
    fn bad_posted_at_drops_only_posted_tag() {
        let c = classify("e621", "42", "a", "not-a-date", HEX64, &fa());
        let RowClass::Mapped { tags, .. } = c else {
            panic!("expected Mapped, got {c:?}");
        };
        assert!(tags.contains(&"e621 id:42".to_string()));
        assert!(tags.iter().all(|t| !t.starts_with("posted:")));
    }

    #[test]
    fn empty_id_is_malformed() {
        assert_eq!(
            classify("furaffinity", "", "a", "2020-01-01", HEX64, &fa()),
            RowClass::Malformed
        );
    }

    #[test]
    fn deleted_flag_is_irrelevant_to_derivation() {
        // `deleted` is not a `classify` input at all — deleted rows ingest
        // exactly like live ones. This documents that contract.
        let c = classify("furaffinity", "9", "", "2020-01-01", HEX64, &fa());
        // No artists → only the id + posted tags.
        assert_eq!(
            c,
            RowClass::Mapped {
                sha256: HEX64.into(),
                tags: vec!["furaffinity id:9".into(), "posted:2020-01-01".into()],
            }
        );
    }

    #[test]
    fn parse_sites_lowercases_and_rejects_empty_token() {
        assert_eq!(
            parse_sites("FurAffinity,E621").unwrap().canonical(),
            "e621,furaffinity"
        );
        assert!(parse_sites("furaffinity,,weasyl").is_err());
        assert!(parse_sites("").is_err());
    }

    #[test]
    fn parse_sites_trims_whitespace_around_tokens() {
        // Spaces around commas and leading/trailing spaces must be stripped.
        assert_eq!(
            parse_sites(" FurAffinity , E621 ").unwrap().canonical(),
            "e621,furaffinity"
        );
    }

    #[test]
    fn classify_mixed_case_site_maps_correctly() {
        // "FurAffinity" must be lowercased before filter lookup AND id tag.
        // Use a 64-char uppercase hex sha — must come out lowercased.
        let upper_hex = "AABBCC0000000000000000000000000000000000000000000000000000000000";
        let c = classify(
            "FurAffinity",
            "1",
            "A",
            "2020-01-01T00:00:00Z",
            upper_hex,
            &SiteFilter::all(),
        );
        let RowClass::Mapped { sha256, tags } = c else {
            panic!("expected Mapped, got {c:?}");
        };
        assert_eq!(sha256, upper_hex.to_ascii_lowercase());
        assert!(
            tags.contains(&"furaffinity id:1".to_string()),
            "expected lowercased site in id tag, got: {tags:?}"
        );
    }

    #[test]
    fn short_posted_at_produces_no_posted_tag() {
        // "2020" is only 4 chars — below the 10-char minimum.
        let c = classify("furaffinity", "1", "", "2020", HEX64, &fa());
        let RowClass::Mapped { tags, .. } = c else {
            panic!("expected Mapped, got {c:?}");
        };
        assert!(
            tags.iter().all(|t| !t.starts_with("posted:")),
            "unexpected posted: tag with short date: {tags:?}"
        );
    }

    #[test]
    fn empty_posted_at_produces_no_posted_tag() {
        let c = classify("furaffinity", "1", "", "", HEX64, &fa());
        let RowClass::Mapped { tags, .. } = c else {
            panic!("expected Mapped, got {c:?}");
        };
        assert!(
            tags.iter().all(|t| !t.starts_with("posted:")),
            "unexpected posted: tag with empty date: {tags:?}"
        );
    }

    // ── base64 sha256 normalization tests ────────────────────────────────────

    #[test]
    fn base64_sha256_is_normalized_to_lowercase_hex() {
        use base64::Engine as _;
        // Construct a known 32-byte value and its base64 encoding at test time
        // to avoid hardcoding a potentially-wrong literal.
        let raw_bytes = [0xAAu8; 32];
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw_bytes);
        let expected_hex = hex::encode(raw_bytes);
        let c = classify("furaffinity", "1", "", "2020-01-01", &b64, &fa());
        let RowClass::Mapped { sha256, .. } = c else {
            panic!("expected Mapped for base64 sha256, got {c:?}");
        };
        assert_eq!(
            sha256, expected_hex,
            "base64 sha256 must be decoded to lowercase hex"
        );
    }

    #[test]
    fn hex64_sha256_still_works() {
        // Existing hex path must be unaffected.
        let c = classify("furaffinity", "1", "", "2020-01-01", HEX64, &fa());
        let RowClass::Mapped { sha256, .. } = c else {
            panic!("expected Mapped, got {c:?}");
        };
        assert_eq!(sha256, HEX64);
    }

    #[test]
    fn garbage_sha256_is_malformed() {
        // Short garbage that is neither valid hex64 nor valid base64-for-32-bytes.
        assert_eq!(
            classify("furaffinity", "1", "", "2020-01-01", "zz!!garbage", &fa()),
            RowClass::Malformed
        );
    }

    #[test]
    fn wrong_length_base64_is_malformed() {
        use base64::Engine as _;
        // Base64 encoding of 16 bytes — decodes fine but is not 32 bytes.
        let b64_16 = base64::engine::general_purpose::STANDARD.encode([0xBBu8; 16]);
        assert_eq!(
            classify("furaffinity", "1", "", "2020-01-01", &b64_16, &fa()),
            RowClass::Malformed
        );
    }

    #[test]
    fn empty_sha256_is_skipped_no_sha_base64_path() {
        // Explicit empty-sha regression: must remain SkippedNoSha, not Malformed.
        assert_eq!(
            classify("furaffinity", "1", "a", "2020-01-01", "", &fa()),
            RowClass::SkippedNoSha
        );
    }

    mod ckpt {
        use super::super::*;

        #[test]
        fn checkpoint_json_roundtrip() {
            let ck = IngestCheckpoint {
                v: 1,
                byte_offset: 4096,
                file_fp: "123:456:deadbeef".into(),
                sites: "e621,furaffinity,weasyl".into(),
                origin: "fuzzysearch".into(),
                rows_done: 10,
                skipped_no_sha: 2,
            };
            let s = serde_json::to_string(&ck).unwrap();
            let back: IngestCheckpoint = serde_json::from_str(&s).unwrap();
            assert_eq!(ck, back);
        }

        #[test]
        fn fingerprint_matches_same_file_changes_on_edit() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("dump.csv");
            // Content A: 70 bytes (same length as content B so size alone can't discriminate).
            let content_a =
                b"site,id,artists,hash,posted_at,updated_at,sha256,deleted,url\nAAAAA\n";
            let content_b =
                b"site,id,artists,hash,posted_at,updated_at,sha256,deleted,url\nBBBBB\n";
            assert_eq!(
                content_a.len(),
                content_b.len(),
                "test requires same-length content"
            );
            std::fs::write(&p, content_a).unwrap();
            let fp1 = file_fingerprint(&p).unwrap();
            let fp2 = file_fingerprint(&p).unwrap();
            assert_eq!(fp1, fp2, "same file \u{2192} same fingerprint");
            // Overwrite with same-length different content; only the head-hash changes.
            std::fs::write(&p, content_b).unwrap();
            assert_ne!(
                fp1,
                file_fingerprint(&p).unwrap(),
                "same-length different-content head \u{2192} new fingerprint (head-hash component)"
            );
        }

        #[test]
        fn resume_decision_matches_and_mismatches() {
            let stored = IngestCheckpoint {
                v: 1,
                byte_offset: 4096,
                file_fp: "fp-A".into(),
                sites: "e621,furaffinity,weasyl".into(),
                origin: "fuzzysearch".into(),
                rows_done: 5,
                skipped_no_sha: 1,
            };
            assert_eq!(
                resume_decision(&stored, "fp-A", "e621,furaffinity,weasyl", "fuzzysearch"),
                ResumeDecision::Resume {
                    byte_offset: 4096,
                    rows_done: 5,
                    skipped_no_sha: 1
                }
            );
            assert!(matches!(
                resume_decision(&stored, "fp-B", "e621,furaffinity,weasyl", "fuzzysearch"),
                ResumeDecision::Mismatch(_)
            ));
            assert!(matches!(
                resume_decision(&stored, "fp-A", "furaffinity", "fuzzysearch"),
                ResumeDecision::Mismatch(_)
            ));
            assert!(matches!(
                resume_decision(&stored, "fp-A", "e621,furaffinity,weasyl", "other"),
                ResumeDecision::Mismatch(_)
            ));
            // Unknown schema version must mismatch.
            let mut future_ck = stored.clone();
            future_ck.v = 99;
            assert!(matches!(
                resume_decision(&future_ck, "fp-A", "e621,furaffinity,weasyl", "fuzzysearch"),
                ResumeDecision::Mismatch(_)
            ));
        }
    }

    mod ingest {
        use super::super::*;
        use crate::bridge::sidecar::Sidecar;

        const HEADER: &str =
            "site,id,artists,hash,posted_at,updated_at,sha256,deleted,content_url\n";

        fn sample_csv() -> String {
            let mut s = String::from(HEADER);
            s.push_str("furaffinity,1,Alpha,0,2016-06-16T00:00:00Z,x,1100000000000000000000000000000000000000000000000000000000000000,f,u\n");
            s.push_str("furaffinity,2,\"Beta, Gamma\",0,2017-01-02T00:00:00Z,x,2200000000000000000000000000000000000000000000000000000000000000,t,u\n");
            s.push_str("e621,3,Delta,0,2018-03-04T00:00:00Z,x,3300000000000000000000000000000000000000000000000000000000000000,f,u\n");
            s.push_str("weasyl,4,Epsilon,0,not-a-date,x,4400000000000000000000000000000000000000000000000000000000000000,f,u\n");
            s.push_str("furaffinity,5,NoHash,0,2019-01-01T00:00:00Z,x,,f,u\n"); // empty sha256
            s.push_str("deviantart,6,Zeta,0,2019-01-01T00:00:00Z,x,6600000000000000000000000000000000000000000000000000000000000000,f,u\n"); // unknown site
            s.push_str("furaffinity,7,short\n"); // malformed (too few columns)
            s
        }

        // Full 64-hex sha for a leading byte (matches sample_csv rows).
        fn sha(lead: &str) -> String {
            format!("{lead}{}", "00".repeat(31))
        }

        fn tags_of(sc: &Sidecar, sha_hex: &str) -> Vec<String> {
            let (map, _) = sc.bucket(sha_hex, 256, usize::MAX).unwrap();
            map.get(sha_hex).cloned().unwrap_or_default()
        }

        #[test]
        fn full_run_derives_expected_tags_and_counts() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("dump.csv");
            std::fs::write(&p, sample_csv()).unwrap();
            let sc = Sidecar::open_or_create_attribution(dir.path().join("attr.db"), "fuzzysearch")
                .unwrap();
            let sites = SiteFilter::all();

            let sum = run(&p, &sites, "fuzzysearch", false, &sc).unwrap();
            assert_eq!(sum.mapped, 4, "4 mappable rows");
            assert_eq!(sum.skipped_no_sha, 1);
            assert_eq!(sum.skipped_site, 1);
            assert_eq!(sum.malformed, 1);
            assert_eq!(sum.distinct_hashes, 4);
            assert_eq!(
                sc.origin().unwrap(),
                Some("fuzzysearch".to_string()),
                "sidecar must record the origin"
            );

            // #273: ingest writes attr-v2 (marker set, defs table empty).
            assert_eq!(
                sc.get_flag(crate::bridge::sidecar::SIDECAR_FORMAT_KEY)
                    .unwrap()
                    .as_deref(),
                Some("attr-v2"),
                "ingest must stamp attr-v2"
            );
            assert_eq!(
                sc.tag_def_count().unwrap(),
                0,
                "attr-v2 has no interned defs"
            );

            // Multi-artist row (id 2): two artist tags + id + posted (bucket() sorts).
            assert_eq!(
                tags_of(&sc, &sha("22")),
                vec![
                    "artist:beta".to_string(),
                    "artist:gamma".to_string(),
                    "furaffinity id:2".to_string(),
                    "posted:2017-01-02".to_string(),
                ]
            );
            // Bad posted_at row (weasyl id 4): no posted: tag.
            assert_eq!(
                tags_of(&sc, &sha("44")),
                vec!["artist:epsilon".to_string(), "weasyl id:4".to_string()]
            );

            // Idempotent re-run: no new hashes, byte-identical packed rows.
            let sum2 = run(&p, &sites, "fuzzysearch", false, &sc).unwrap();
            assert_eq!(sum2.distinct_hashes, 4);
            assert_eq!(sc.cached_bridge_counts().unwrap().unwrap().0, 4);
            assert_eq!(
                sum2.mappings_written, 0,
                "re-run: all ids already present, newly-written must be 0"
            );
            assert_eq!(
                tags_of(&sc, &sha("22")).len(),
                4,
                "re-run must not duplicate tags"
            );
        }

        #[test]
        fn kill_then_resume_matches_full_run() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("dump.csv");
            std::fs::write(&p, sample_csv()).unwrap();
            let sites = SiteFilter::all();

            // Baseline: uninterrupted run.
            let base =
                Sidecar::open_or_create_attribution(dir.path().join("base.db"), "fuzzysearch")
                    .unwrap();
            run(&p, &sites, "fuzzysearch", false, &base).unwrap();

            // Interrupted: chunk_size = 1 mapping, stop after committing 1 chunk.
            let sc = Sidecar::open_or_create_attribution(dir.path().join("attr.db"), "fuzzysearch")
                .unwrap();
            run_inner(&p, &sites, "fuzzysearch", false, &sc, 1, Some(1)).unwrap();
            assert!(
                sc.read_ingest_checkpoint().unwrap().is_some(),
                "a mid-file kill must leave a checkpoint"
            );
            assert!(sc.bucket_hash_count().unwrap() < 4, "partial state");

            // Resume: normal run picks up from the checkpoint byte offset.
            run(&p, &sites, "fuzzysearch", false, &sc).unwrap();
            assert!(
                sc.read_ingest_checkpoint().unwrap().is_none(),
                "cleared on completion"
            );
            assert_eq!(
                sc.bucket_hash_count().unwrap(),
                base.bucket_hash_count().unwrap()
            );
            for lead in ["11", "22", "33", "44"] {
                assert_eq!(
                    tags_of(&sc, &sha(lead)),
                    tags_of(&base, &sha(lead)),
                    "resume must match full run for {lead}"
                );
            }
        }

        #[test]
        fn mismatched_checkpoint_hard_errors_without_restart() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("dump.csv");
            std::fs::write(&p, sample_csv()).unwrap();
            let sc = Sidecar::open_or_create_attribution(dir.path().join("attr.db"), "fuzzysearch")
                .unwrap();
            sc.write_ingest_checkpoint(r#"{"v":1,"byte_offset":10,"file_fp":"WRONG","sites":"e621,furaffinity,weasyl","origin":"fuzzysearch","rows_done":1,"skipped_no_sha":0}"#).unwrap();
            let sites = SiteFilter::all();
            let err = run(&p, &sites, "fuzzysearch", false, &sc).unwrap_err();
            assert!(
                format!("{err:#}").contains("--restart"),
                "must hint --restart, got: {err:#}"
            );
            // --restart discards it and succeeds.
            run(&p, &sites, "fuzzysearch", true, &sc).unwrap();
            assert_eq!(sc.bucket_hash_count().unwrap(), 4);
        }

        #[test]
        fn site_filter_ingests_only_selected_site() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("dump.csv");
            std::fs::write(&p, sample_csv()).unwrap();
            let sc = Sidecar::open_or_create_attribution(dir.path().join("attr.db"), "fuzzysearch")
                .unwrap();
            let fa_only = parse_sites("furaffinity").unwrap();
            let sum = run(&p, &fa_only, "fuzzysearch", false, &sc).unwrap();
            assert_eq!(sum.mapped, 2, "only FA rows (ids 1 and 2) ingest");
            // e621 (id 3) and weasyl (id 4) are now SkippedSite, not Mapped.
            assert!(tags_of(&sc, &sha("33")).is_empty());
            assert!(tags_of(&sc, &sha("44")).is_empty());
            assert!(tags_of(&sc, &sha("11")).contains(&"furaffinity id:1".to_string()));
        }
    }
}
