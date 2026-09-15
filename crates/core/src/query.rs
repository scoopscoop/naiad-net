//! Search query AST (README §5). A query is a flat list of predicates that are
//! implicitly AND'd together; relation expansion is applied when the query is
//! evaluated (see `crate::relations::match_set` and the `db` layer).

use crate::Error;
use crate::Tag;
use crate::tag::normalize;

/// A supported tag-search wildcard pattern, parsed from a token containing `*`.
/// `*` matches zero or more characters and may appear anywhere in the subtag
/// (`samus*`, `*samus`, `sam*us`, `*samus*`). The namespace side is matched
/// literally — `*` is not (yet) permitted in the namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagPattern {
    /// `namespace:*` — every tag in this namespace.
    NamespaceAny { namespace: String },
    /// `namespace:<glob>` — this namespace, subtag matching `glob` (with `*`s).
    NamespaceGlob { namespace: String, glob: String },
    /// `<glob>` — any namespace, subtag matching `glob` (with `*`s).
    AnyNamespaceGlob { glob: String },
}

impl std::fmt::Display for TagPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TagPattern::NamespaceAny { namespace } => write!(f, "{namespace}:*"),
            TagPattern::NamespaceGlob { namespace, glob } => {
                write!(f, "{namespace}:{glob}")
            }
            TagPattern::AnyNamespaceGlob { glob } => write!(f, "{glob}"),
        }
    }
}

impl TagPattern {
    /// Parse a wildcard pattern. At least one `*` must appear on the subtag side;
    /// it may sit anywhere in the subtag.
    ///
    /// # Errors
    /// Returns [`Error::BadPattern`] for a malformed or unsupported pattern
    /// (no `*` on the subtag side, a `*` in the namespace, an empty namespace
    /// before a `:`, or an all-`*` pattern with no literal text to anchor it).
    pub fn parse(s: &str) -> Result<TagPattern, Error> {
        let bad = || Error::BadPattern(s.to_string());
        let (ns_part, sub_part, namespaced) = match s.split_once(':') {
            Some((ns, sub)) => (ns, sub, true),
            None => ("", s, false),
        };
        // At least one `*` on the (trimmed) subtag side; none in the namespace.
        let sub = sub_part.trim();
        if ns_part.contains('*') || !sub.contains('*') {
            return Err(bad());
        }
        let namespace = normalize(ns_part);
        let glob = normalize(sub); // keeps the `*`s; lowercases/collapses the rest
        // A glob that is nothing but `*`s has no literal text to anchor on: as a
        // namespaced pattern it means the whole namespace, but bare it would match
        // every tag — too broad, so reject it.
        let only_stars = glob.chars().all(|c| c == '*');

        if namespaced {
            if namespace.is_empty() {
                return Err(bad()); // ":*" or ":foo*"
            }
            if only_stars {
                Ok(TagPattern::NamespaceAny { namespace })
            } else {
                Ok(TagPattern::NamespaceGlob { namespace, glob })
            }
        } else if only_stars {
            Err(bad()) // bare "*"
        } else {
            Ok(TagPattern::AnyNamespaceGlob { glob })
        }
    }
}

/// A filterable intrinsic-metadata field. Maps to a `files` column in `db`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SysField {
    /// File size in bytes (`files.size`).
    Size,
    /// Pixel width (`files.width`).
    Width,
    /// Pixel height (`files.height`).
    Height,
    /// Duration in milliseconds (`files.duration_ms`).
    Duration,
}

/// A numeric comparison operator for a [`SystemPredicate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    /// `>`
    Gt,
    /// `<`
    Lt,
    /// `>=`
    Ge,
    /// `<=`
    Le,
    /// `=`
    Eq,
}

/// An intrinsic-metadata date field, for [`SystemPredicate::Date`] (#283 slice 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateField {
    /// `files.imported_at` — wall-clock time the content was first imported.
    ImportedAt,
    /// `file_locations.created_at` — filesystem creation time. Matches if
    /// *any* present location satisfies the comparison (decision 10).
    CreatedAt,
    /// `file_locations.mtime` — filesystem modification time. Matches if
    /// *any* present location satisfies the comparison (decision 10).
    ModifiedAt,
}

/// The right-hand side of a [`SystemPredicate::Date`] comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateValue {
    /// UTC-midnight Unix seconds for a specific `YYYY-MM-DD` calendar day
    /// (decision 4).
    Absolute(i64),
    /// A duration in seconds, measured backward from "now" (decision 6/7).
    /// Produced by `SystemPredicate::parse` from a `\d+[hdwm]` value
    /// (decision 8); `CmpOp::Eq` is rejected as `BadSystem` (decision 6).
    Relative(i64),
}

/// A broad file-type category used by `system:type=<category>`.
///
/// Categories are matched by SQL pattern rather than exact MIME — they let the
/// navigation rail offer "Image / Animation / Video" buckets without requiring
/// the user to know every MIME string.
///
/// **Scanner note (2026-09):** the scanner only ingests bmp/gif/jpeg/png/
/// tiff/webp today; `files.duration_ms` is never populated in production.
/// The `Video` arm therefore matches nothing until video metadata lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileCategory {
    /// `image` — all `image/*` MIME types **except** `image/gif` (which is
    /// the `Animation` proxy). Matches bmp/jpeg/png/tiff/webp in practice.
    Image,
    /// `animation` — proxy: `image/gif` only. Animated WebP and APNG are
    /// not distinguished by the scanner and are therefore not captured here.
    Animation,
    /// `video` — all `video/*` MIME types. Matches nothing until the scanner
    /// learns to ingest video files and populate `duration_ms`.
    Video,
}

/// A system (metadata) predicate: a filter on a file's intrinsic metadata rather
/// than its tags. Parsed from the body of a `system:` query token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemPredicate {
    /// `field op value`, with `value` normalized to the field's base unit
    /// (bytes for size, milliseconds for duration, pixels for width/height).
    Compare {
        /// Which metadata field to compare.
        field: SysField,
        /// The comparison operator.
        op: CmpOp,
        /// The right-hand value in base units.
        value: i64,
    },
    /// `type=<mime>` — exact filetype (mime) match (`image/png`, etc.).
    FileType {
        /// The mime string, lowercased.
        mime: String,
    },
    /// `type=<category>` — broad category match (`image`, `animation`, `video`).
    /// Parsed when the RHS contains no `/` (which every valid MIME does).
    FileTypeCategory {
        /// The broad category.
        category: FileCategory,
    },
    /// `origin=<name>` — filter on a tag's generation source (ADR 0026).
    /// `None` = the reserved `manual` value: origin-less rows (`origin_id IS NULL`).
    /// `Some(name)` = a named origin, matched case-insensitively against `origins.name`.
    Origin { name: Option<String> },
    /// `untagged` — the file has no visible `current` tag mapping on the
    /// services included by the read scope (#283 slice 1).
    Untagged,
    /// `imported_at` / `created_at` / `modified_at` `op` `value` — a
    /// comparison against an intrinsic date column (#283 slice 2).
    Date {
        /// Which date field to compare.
        field: DateField,
        /// The comparison operator.
        op: CmpOp,
        /// The right-hand value: an absolute calendar day or a relative
        /// duration (decision 8).
        value: DateValue,
    },
    /// `name=<glob>` — a filename glob, matched case-insensitively against the
    /// whole basename of a file's representative location (#283 slice 4,
    /// decisions 12-15). `glob` is lowercased at parse time; `*` is the only
    /// metacharacter. Produced by a bare `name:` token or by the
    /// `system:name=` synonym.
    Name {
        /// The lowercased glob pattern.
        glob: String,
    },
}

impl SystemPredicate {
    /// Parse the body of a `system:` token (the text after the `system:` prefix).
    ///
    /// Grammar: either `type=<mime>` (exact filetype), `origin=<name>`,
    /// `name=<glob>` (filename glob, synonym for a bare `name:` token,
    /// #283 slice 4), `untagged` (no visible current tag), a date field
    /// (`imported_at`/`created_at`/`modified_at`) `op` `value`, or
    /// `<field><op><number><unit?>` where `field` ∈ {size,width,height,duration},
    /// `op` ∈ {`>=`,`<=`,`>`,`<`,`=`}, the magnitude is a non-negative integer,
    /// and the optional unit is field-appropriate (size: b/kb/mb/gb 1024-based;
    /// duration: ms/s/m/h; width/height: none). Matching is case-insensitive.
    ///
    /// # Errors
    /// Returns [`Error::BadSystem`] for any malformed or unsupported body.
    pub fn parse(body: &str) -> Result<SystemPredicate, Error> {
        let original = body;
        let bad = || Error::BadSystem(original.to_string());
        let body = body.trim().to_lowercase();

        // Filetype: `type=<mime-or-category>`.
        // A MIME type always contains `/` (e.g. `image/png`); a category never
        // does (e.g. `image`, `video`, `animation`). We use that to distinguish
        // them without ambiguity.
        if let Some(rest) = body.strip_prefix("type=") {
            let rhs = rest.trim();
            if rhs.is_empty() {
                return Err(bad());
            }
            if rhs.contains('/') {
                // Exact MIME string.
                return Ok(SystemPredicate::FileType {
                    mime: rhs.to_string(),
                });
            }
            // Category keyword.
            let category = match rhs {
                "image" => FileCategory::Image,
                "animation" => FileCategory::Animation,
                "video" => FileCategory::Video,
                other => {
                    return Err(Error::BadSystem(format!(
                        "unknown type category '{other}'; expected one of: image, animation, video"
                    )));
                }
            };
            return Ok(SystemPredicate::FileTypeCategory { category });
        }

        // Origin: `origin=<name>` (only `=`). Placed before the numeric field split.
        //
        // Case note: the shared `to_lowercase()` above is Unicode-aware, but the
        // executor matches with SQLite `COLLATE NOCASE` (ASCII-only fold). A
        // non-ASCII origin name with uppercase letters (e.g. `Ünïcode`) is thus
        // unmatchable even by an exact-case query — accepted limitation while
        // producers are ASCII tool names (ADR 0026 addendum, #165).
        if let Some(rest) = body.strip_prefix("origin") {
            let value = rest.strip_prefix('=').ok_or_else(bad)?; // any non-`=` op → BadSystem
            let value = value.trim();
            if value.is_empty() {
                return Err(bad()); // `origin=` with no value
            }
            let name = if value == "manual" {
                None
            } else {
                Some(value.to_string())
            };
            return Ok(SystemPredicate::Origin { name });
        }

        // Name: `name=<glob>` (only `=`) — the `system:name=` synonym for a bare
        // `name:` token (decision 18). `body` is already Unicode-lowercased
        // above, matching decision 13's case-insensitive matching.
        if let Some(rest) = body.strip_prefix("name") {
            let value = rest.strip_prefix('=').ok_or_else(bad)?; // any non-`=` op → BadSystem
            let glob = value.trim();
            if glob.is_empty() {
                return Err(bad()); // `name=` / `system:name=` with no value
            }
            return Ok(SystemPredicate::Name {
                glob: glob.to_string(),
            });
        }

        // Untagged: `untagged`, no operator or value. Must be the whole body, so
        // that `untagged>5` / `untagged=1` fall through past this arm and hit the
        // numeric field split below, where `untagged` matches none of the field
        // keywords and the body is rejected as `BadSystem`.
        if body == "untagged" {
            return Ok(SystemPredicate::Untagged);
        }

        // Date fields: `imported_at` / `created_at` / `modified_at`, tried
        // before the numeric field split (decision 16). After the operator,
        // a value shaped like `\d{4}-\d{2}-\d{2}` is an absolute calendar
        // day and one shaped like `\d+[hdwm]` is a relative duration
        // (decision 8); anything else is `BadSystem`. A relative value with
        // `=` is rejected — "exactly Δ old" is meaningless at second
        // resolution (decision 6).
        if let Some((field, rest)) = strip_date_field(&body) {
            let (op, rest) = parse_cmp_op(rest).ok_or_else(bad)?;
            let value = parse_absolute_date(rest)
                .or_else(|| parse_relative_duration(rest))
                .ok_or_else(bad)?;
            if op == CmpOp::Eq && matches!(value, DateValue::Relative(_)) {
                return Err(bad());
            }
            return Ok(SystemPredicate::Date { field, op, value });
        }

        // Numeric comparison: split off the field keyword, then the operator.
        let (field, rest) = if let Some(r) = body.strip_prefix("size") {
            (SysField::Size, r)
        } else if let Some(r) = body.strip_prefix("width") {
            (SysField::Width, r)
        } else if let Some(r) = body.strip_prefix("height") {
            (SysField::Height, r)
        } else if let Some(r) = body.strip_prefix("duration") {
            (SysField::Duration, r)
        } else {
            return Err(bad());
        };

        // Two-char operators must be tried before the one-char prefixes.
        let (op, rest) = parse_cmp_op(rest).ok_or_else(bad)?;

        // Split leading ASCII digits from a trailing unit.
        let split = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let (digits, unit) = rest.split_at(split);
        if digits.is_empty() {
            return Err(bad());
        }
        let magnitude: i64 = digits.parse().map_err(|_| bad())?;
        let multiplier = unit_multiplier(field, unit).ok_or_else(bad)?;
        let value = magnitude.checked_mul(multiplier).ok_or_else(bad)?;
        Ok(SystemPredicate::Compare { field, op, value })
    }
}

/// The base-unit multiplier for `unit` under `field`, or `None` if the unit is not
/// valid for that field. An empty unit means "base unit" (bytes/ms/px).
fn unit_multiplier(field: SysField, unit: &str) -> Option<i64> {
    match field {
        SysField::Size => match unit {
            "" | "b" => Some(1),
            "kb" => Some(1024),
            "mb" => Some(1024 * 1024),
            "gb" => Some(1024 * 1024 * 1024),
            _ => None,
        },
        SysField::Duration => match unit {
            "" | "ms" => Some(1),
            "s" => Some(1000),
            "m" => Some(60_000),
            "h" => Some(3_600_000),
            _ => None,
        },
        // Dimensions are always bare pixels: no unit permitted.
        SysField::Width | SysField::Height => match unit {
            "" => Some(1),
            _ => None,
        },
    }
}

/// Parse a leading comparison operator, trying the two-character forms
/// (`>=`, `<=`) before the one-character prefixes so `>=5` doesn't parse as
/// `Gt` on `=5`. Shared by the numeric and date arms of [`SystemPredicate::parse`].
fn parse_cmp_op(s: &str) -> Option<(CmpOp, &str)> {
    if let Some(r) = s.strip_prefix(">=") {
        Some((CmpOp::Ge, r))
    } else if let Some(r) = s.strip_prefix("<=") {
        Some((CmpOp::Le, r))
    } else if let Some(r) = s.strip_prefix('>') {
        Some((CmpOp::Gt, r))
    } else if let Some(r) = s.strip_prefix('<') {
        Some((CmpOp::Lt, r))
    } else if let Some(r) = s.strip_prefix('=') {
        Some((CmpOp::Eq, r))
    } else {
        None
    }
}

/// Strip a date-field keyword (`imported_at` / `created_at` / `modified_at`)
/// from the front of `body`, returning the field and the remaining text.
fn strip_date_field(body: &str) -> Option<(DateField, &str)> {
    if let Some(r) = body.strip_prefix("imported_at") {
        Some((DateField::ImportedAt, r))
    } else if let Some(r) = body.strip_prefix("created_at") {
        Some((DateField::CreatedAt, r))
    } else if let Some(r) = body.strip_prefix("modified_at") {
        Some((DateField::ModifiedAt, r))
    } else {
        None
    }
}

/// Whether `y` is a Gregorian leap year.
fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// Number of days in Gregorian year `y`, month `m` (`1..=12`); `0` for an
/// out-of-range month so the caller's range check rejects it uniformly.
fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days since the Unix epoch (1970-01-01) for a proleptic-Gregorian civil
/// date, via Howard Hinnant's `days_from_civil` algorithm (no `chrono`
/// dependency). The caller must validate `m`/`d` first — this function does
/// not range-check them.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m as i64 - 3 } else { m as i64 + 9 }; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146_096]
    era * 146_097 + doe - 719_468
}

/// Parse a `YYYY-MM-DD` calendar date (decision 4/8: exactly this shape,
/// four-digit year, two-digit month and day, all ASCII digits) into the
/// [`DateValue::Absolute`] UTC-midnight second for that day. Validates the
/// calendar (month in `1..=12`, day in range for that year/month, including
/// the leap rule) and rejects anything else, including a bare integer.
fn parse_absolute_date(s: &str) -> Option<DateValue> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let digits = |part: &str| part.bytes().all(|c| c.is_ascii_digit());
    let (y_s, m_s, d_s) = (&s[0..4], &s[5..7], &s[8..10]);
    if !digits(y_s) || !digits(m_s) || !digits(d_s) {
        return None;
    }
    let y: i64 = y_s.parse().ok()?;
    let m: u32 = m_s.parse().ok()?;
    let d: u32 = d_s.parse().ok()?;
    if !(1..=12).contains(&m) {
        return None;
    }
    if d == 0 || d > days_in_month(y, m) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    let seconds = days.checked_mul(86_400)?;
    Some(DateValue::Absolute(seconds))
}

/// Parse a relative-duration shape (decision 7/8): one or more ASCII digits
/// followed by exactly one unit character, `h`=3600, `d`=86400, `w`=604800,
/// `m`=2592000 (30 days, flat — distinct from `system:duration`'s minute
/// unit, decision 7). Returns `None` for an unknown unit, missing digits, or
/// magnitude overflow.
fn parse_relative_duration(s: &str) -> Option<DateValue> {
    let mut chars = s.chars();
    let unit = chars.next_back()?;
    let digits = chars.as_str();
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let multiplier: i64 = match unit {
        'h' => 3_600,
        'd' => 86_400,
        'w' => 604_800,
        'm' => 2_592_000,
        _ => return None,
    };
    let magnitude: i64 = digits.parse().ok()?;
    let seconds = magnitude.checked_mul(multiplier)?;
    Some(DateValue::Relative(seconds))
}

/// Whether a single predicate matches through relation expansion (the default)
/// or literally — the per-term `=` exact operator (issue #9). Mirrors
/// `naiad_db::Expansion`, but scoped to one predicate rather than the whole query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchMode {
    /// Apply sibling (alias) and parent (implication) relations (the default).
    Expanded,
    /// Match only literally-stored tags (the `=tag` operator).
    Exact,
}

/// One predicate in a search query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Predicate {
    /// A file must have this tag (effectively, per `mode`).
    Tag(Tag, MatchMode),
    /// A file must NOT have this tag (effectively, per `mode`).
    Not(Tag, MatchMode),
    /// A file must have at least one of these tags; each member carries its own
    /// match mode. An empty group matches nothing (the identity of OR); the
    /// parser only ever produces a group of two or more.
    Or(Vec<(Tag, MatchMode)>),
    /// A file must have some tag matching this pattern (effectively, per `mode`).
    Wild(TagPattern, MatchMode),
    /// A file must NOT have any tag matching this pattern (effectively, per `mode`).
    NotWild(TagPattern, MatchMode),
    /// A file must match this system (metadata) predicate. Unaffected by
    /// expansion, so it carries no mode.
    System(SystemPredicate),
    /// A file must NOT match this system (metadata) predicate.
    NotSystem(SystemPredicate),
    /// A file must have some note body matching this full-text query.
    /// Evaluated via FTS5 against `file_notes_fts`; never participates in
    /// relation expansion and never touches the tag machinery.
    Text(String),
    /// A file must NOT have any note body matching this full-text query.
    NotText(String),
}

/// A search query: `predicates` are implicitly AND'd together.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Query {
    /// The conjoined predicates.
    pub predicates: Vec<Predicate>,
}

/// If `tok` begins with a case-insensitive `system:` prefix, return the body that
/// follows it. Uses `str::get` so a multibyte token (e.g. `もぐらもぐら`) whose
/// byte length straddles `PREFIX.len()` returns `None` instead of panicking on a
/// non-char-boundary slice.
fn strip_system_prefix(tok: &str) -> Option<&str> {
    const PREFIX: &str = "system:";
    let head = tok.get(..PREFIX.len())?;
    if head.eq_ignore_ascii_case(PREFIX) {
        Some(&tok[PREFIX.len()..])
    } else {
        None
    }
}

/// If `tok` begins with a case-insensitive `text:` prefix, return the body that
/// follows it. Uses `str::get` so a multibyte token whose byte length straddles
/// `PREFIX.len()` returns `None` instead of panicking on a non-char-boundary slice.
fn strip_text_prefix(tok: &str) -> Option<&str> {
    const PREFIX: &str = "text:";
    let head = tok.get(..PREFIX.len())?;
    if head.eq_ignore_ascii_case(PREFIX) {
        Some(&tok[PREFIX.len()..])
    } else {
        None
    }
}

/// If `tok` begins with a case-insensitive `name:` prefix, return the body that
/// follows it. Uses `str::get` so a multibyte token whose byte length straddles
/// `PREFIX.len()` returns `None` instead of panicking on a non-char-boundary slice.
fn strip_name_prefix(tok: &str) -> Option<&str> {
    const PREFIX: &str = "name:";
    let head = tok.get(..PREFIX.len())?;
    if head.eq_ignore_ascii_case(PREFIX) {
        Some(&tok[PREFIX.len()..])
    } else {
        None
    }
}

/// Match `haystack` against a `*`-only glob pattern (#283 slice 4, decision 13).
/// `*` matches zero or more characters and may appear anywhere, repeatably; a
/// pattern with no `*` requires exact whole-string equality. Both `glob` and
/// `haystack` are assumed already lowercased by the caller — this function does
/// no case folding of its own. Operates on `char`s rather than bytes, so
/// multibyte basenames (e.g. `もぐら.png`) compare correctly. Iterative
/// two-pointer algorithm, backtracking to the most recent `*`; no regex, no
/// dependency.
pub fn glob_matches(glob: &str, haystack: &str) -> bool {
    let g: Vec<char> = glob.chars().collect();
    let h: Vec<char> = haystack.chars().collect();
    let (mut gi, mut hi) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None; // (glob index of '*', haystack index it last consumed up to)
    while hi < h.len() {
        if gi < g.len() && g[gi] == '*' {
            // `*` is always a metacharacter, never a literal — this must be
            // tested before the equality branch, or a `*` in `glob` that
            // happens to line up with a literal `*` in `haystack` gets
            // consumed as a literal match and no backtrack point is ever
            // recorded (e.g. `glob_matches("*", "*a.png")` would wrongly
            // fail).
            star = Some((gi, hi));
            gi += 1;
        } else if gi < g.len() && g[gi] == h[hi] {
            gi += 1;
            hi += 1;
        } else if let Some((star_gi, star_hi)) = star {
            gi = star_gi + 1;
            hi = star_hi + 1;
            star = Some((star_gi, hi));
        } else {
            return false;
        }
    }
    while gi < g.len() && g[gi] == '*' {
        gi += 1;
    }
    gi == g.len()
}

/// Strip a single leading `=` exact-marker from a term token, returning the
/// remaining text and the resulting match mode. No leading `=` ⇒ `Expanded`.
fn strip_exact(tok: &str) -> (&str, MatchMode) {
    match tok.strip_prefix('=') {
        Some(rest) => (rest, MatchMode::Exact),
        None => (tok, MatchMode::Expanded),
    }
}

/// Split a raw query string into tokens, honoring double-quoted phrases so a tag
/// containing spaces survives as one token (`"zero mission"` ⇒ `zero mission`,
/// `character:"zero mission"` ⇒ `character:zero mission`). Quotes are removed and
/// only group whitespace — every other character (including `*`, `-`, `:`) passes
/// through untouched, so wildcards and operators still work inside a phrase. An
/// unterminated quote runs to the end of the string. Empty tokens are dropped.
pub fn tokenize(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for ch in s.chars() {
        match ch {
            '"' => in_quote = !in_quote,
            c if c.is_whitespace() && !in_quote => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Parse a Hydrus-style token stream into a [`Query`]. Tokens are AND'd; a leading
/// `-` negates; the bareword `or` (case-insensitive) joins adjacent positive tags
/// into one OR-group; a token containing `*` is a wildcard pattern (standalone, not
/// allowed inside an OR-group); a `system:` token is a metadata predicate (also
/// standalone); a `name:` token is a filename glob (also standalone, #283 slice 4)
/// — except when marked exact (`=name:foo`), which is the literal tag `name:foo`
/// and may join an OR-group like any other tag (decision 12). No nested grouping.
///
/// # Errors
/// Returns [`Error::BadQuery`] on an empty token list, a misplaced `or` (leading,
/// trailing, or adjacent to a negated tag), or a wildcard/`system:`/`name:` token
/// inside an OR-group. Returns the underlying parse error ([`Error::EmptyTag`],
/// [`Error::BadPattern`], [`Error::BadSystem`]) for a malformed tag, pattern, or
/// system predicate.
pub fn parse_query(tokens: &[String]) -> Result<Query, Error> {
    if tokens.is_empty() {
        return Err(Error::BadQuery("no search predicates".into()));
    }
    let is_or = |t: &str| t.eq_ignore_ascii_case("or");
    let is_wild = |t: &str| t.contains('*');

    let mut predicates = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if is_or(tok) {
            return Err(Error::BadQuery("dangling 'or' in query".into()));
        }
        if let Some(rest) = tok.strip_prefix('-') {
            // Negation cannot participate in an OR-group.
            if i + 1 < tokens.len() && is_or(tokens[i + 1].as_str()) {
                return Err(Error::BadQuery("dangling 'or' in query".into()));
            }
            let (body, mode) = strip_exact(rest);
            if let Some(sys) = strip_system_prefix(body) {
                if mode == MatchMode::Exact {
                    return Err(Error::BadQuery(
                        "system predicates cannot be marked exact".into(),
                    ));
                }
                predicates.push(Predicate::NotSystem(SystemPredicate::parse(sys)?));
            } else if let Some(txt) = strip_text_prefix(body) {
                if mode == MatchMode::Exact {
                    return Err(Error::BadQuery(
                        "text predicates cannot be marked exact".into(),
                    ));
                }
                predicates.push(Predicate::NotText(txt.to_string()));
            } else if let Some(g) = strip_name_prefix(body).filter(|_| mode == MatchMode::Expanded)
            {
                // `name:` is gated on `Expanded`: this asymmetry with `system:`
                // (where `=` is an error, decision 12) is deliberate. `-=name:foo`
                // is the escape hatch for the literal tag `name:foo` and falls
                // through to the tag arm below, `mode` intact (`Exact`).
                predicates.push(Predicate::NotSystem(SystemPredicate::parse(&format!(
                    "name={g}"
                ))?));
            } else if is_wild(body) {
                predicates.push(Predicate::NotWild(TagPattern::parse(body)?, mode));
            } else {
                predicates.push(Predicate::Not(Tag::parse(body)?, mode));
            }
            i += 1;
            continue;
        }
        // Positive term: strip a single leading `=` first, so `=char:*` routes to
        // the wildcard arm and `=system:` is caught and rejected below.
        let (body, mode) = strip_exact(tok);
        if body.starts_with('-') {
            // `=-tag`: `-` must lead a term; only `-=tag` is valid.
            return Err(Error::BadQuery(
                "'-' must lead a term; '=-tag' is not valid".into(),
            ));
        }
        // A positive system predicate is standalone — it may not join an OR-group.
        if let Some(sys) = strip_system_prefix(body) {
            if i + 1 < tokens.len() && is_or(tokens[i + 1].as_str()) {
                return Err(Error::BadQuery(
                    "system predicates cannot appear in an 'or' group".into(),
                ));
            }
            if mode == MatchMode::Exact {
                return Err(Error::BadQuery(
                    "system predicates cannot be marked exact".into(),
                ));
            }
            predicates.push(Predicate::System(SystemPredicate::parse(sys)?));
            i += 1;
            continue;
        }
        // A positive text predicate is standalone — it may not join an OR-group and
        // may not be marked exact (there is no "literal vs expanded" axis for FTS).
        if let Some(txt) = strip_text_prefix(body) {
            if i + 1 < tokens.len() && is_or(tokens[i + 1].as_str()) {
                return Err(Error::BadQuery(
                    "text predicates cannot appear in an 'or' group".into(),
                ));
            }
            if mode == MatchMode::Exact {
                return Err(Error::BadQuery(
                    "text predicates cannot be marked exact".into(),
                ));
            }
            predicates.push(Predicate::Text(txt.to_string()));
            i += 1;
            continue;
        }
        // A positive `name:` glob is standalone — it may not join an OR-group.
        // Gated on `Expanded` (decision 12): `=name:foo` skips this arm and
        // falls through to the tag/wildcard arms below as the literal tag
        // `name:foo`, and `=name:IMG_*` therefore lands on the wildcard arm as
        // `Wild(NamespaceGlob { namespace: "name", .. }, Exact)` — a literal
        // tag-namespace glob, consistent with `=` being an exact-match marker
        // everywhere else, not a bug.
        if let Some(g) = strip_name_prefix(body).filter(|_| mode == MatchMode::Expanded) {
            if i + 1 < tokens.len() && is_or(tokens[i + 1].as_str()) {
                return Err(Error::BadQuery(
                    "name globs cannot appear in an 'or' group".into(),
                ));
            }
            predicates.push(Predicate::System(SystemPredicate::parse(&format!(
                "name={g}"
            ))?));
            i += 1;
            continue;
        }
        // A positive wildcard is standalone — it may not start or join an OR-group.
        if is_wild(body) {
            if i + 1 < tokens.len() && is_or(tokens[i + 1].as_str()) {
                return Err(Error::BadQuery(
                    "wildcards cannot appear in an 'or' group".into(),
                ));
            }
            predicates.push(Predicate::Wild(TagPattern::parse(body)?, mode));
            i += 1;
            continue;
        }
        // Positive exact/expanded tag, possibly the head of an `a or b or c` group.
        let mut group = vec![(Tag::parse(body)?, mode)];
        while i + 1 < tokens.len() && is_or(tokens[i + 1].as_str()) {
            let next = tokens
                .get(i + 2)
                .ok_or_else(|| Error::BadQuery("dangling 'or' in query".into()))?;
            if is_or(next.as_str()) || next.starts_with('-') {
                return Err(Error::BadQuery("dangling 'or' in query".into()));
            }
            let (nbody, nmode) = strip_exact(next.as_str());
            if nbody.starts_with('-') {
                return Err(Error::BadQuery(
                    "'-' must lead a term; '=-tag' is not valid".into(),
                ));
            }
            if strip_system_prefix(nbody).is_some() {
                return Err(Error::BadQuery(
                    "system predicates cannot appear in an 'or' group".into(),
                ));
            }
            if strip_text_prefix(nbody).is_some() {
                return Err(Error::BadQuery(
                    "text predicates cannot appear in an 'or' group".into(),
                ));
            }
            if nmode == MatchMode::Expanded && strip_name_prefix(nbody).is_some() {
                return Err(Error::BadQuery(
                    "name globs cannot appear in an 'or' group".into(),
                ));
            }
            if is_wild(nbody) {
                return Err(Error::BadQuery(
                    "wildcards cannot appear in an 'or' group".into(),
                ));
            }
            group.push((Tag::parse(nbody)?, nmode));
            i += 2;
        }
        if group.len() == 1 {
            let (t, m) = group.remove(0);
            predicates.push(Predicate::Tag(t, m));
        } else {
            predicates.push(Predicate::Or(group));
        }
        i += 1;
    }
    Ok(Query { predicates })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tokenize a query string the same way the daemon does (quote-aware).
    fn toks(s: &str) -> Vec<String> {
        tokenize(s)
    }

    #[test]
    fn query_holds_predicates() {
        let q = Query {
            predicates: vec![
                Predicate::Tag(Tag::parse("character:samus").unwrap(), MatchMode::Expanded),
                Predicate::Not(Tag::parse("meta:wip").unwrap(), MatchMode::Expanded),
                Predicate::Or(vec![
                    (Tag::parse("series:metroid").unwrap(), MatchMode::Expanded),
                    (
                        Tag::parse("series:zero mission").unwrap(),
                        MatchMode::Expanded,
                    ),
                ]),
            ],
        };
        assert_eq!(q.predicates.len(), 3);
        assert_eq!(
            q.predicates[0],
            Predicate::Tag(Tag::parse("character:samus").unwrap(), MatchMode::Expanded)
        );
    }

    #[test]
    fn default_query_is_empty() {
        assert!(Query::default().predicates.is_empty());
    }

    #[test]
    fn parses_namespace_any() {
        assert_eq!(
            TagPattern::parse("character:*").unwrap(),
            TagPattern::NamespaceAny {
                namespace: "character".into()
            }
        );
    }

    #[test]
    fn parses_namespace_glob() {
        assert_eq!(
            TagPattern::parse("Character:Samus*").unwrap(),
            TagPattern::NamespaceGlob {
                namespace: "character".into(),
                glob: "samus*".into()
            }
        );
    }

    #[test]
    fn parses_any_namespace_glob() {
        assert_eq!(
            TagPattern::parse("samus*").unwrap(),
            TagPattern::AnyNamespaceGlob {
                glob: "samus*".into()
            }
        );
    }

    #[test]
    fn parses_wildcards_anywhere_in_subtag() {
        // Leading, interior, and surrounding wildcards all parse now.
        assert_eq!(
            TagPattern::parse("*samus").unwrap(),
            TagPattern::AnyNamespaceGlob {
                glob: "*samus".into()
            }
        );
        assert_eq!(
            TagPattern::parse("sam*us").unwrap(),
            TagPattern::AnyNamespaceGlob {
                glob: "sam*us".into()
            }
        );
        assert_eq!(
            TagPattern::parse("character:*aran").unwrap(),
            TagPattern::NamespaceGlob {
                namespace: "character".into(),
                glob: "*aran".into()
            }
        );
        assert_eq!(
            TagPattern::parse("*samus*").unwrap(),
            TagPattern::AnyNamespaceGlob {
                glob: "*samus*".into()
            }
        );
    }

    #[test]
    fn normalizes_pattern_like_a_tag() {
        // Outer whitespace trimmed, interior runs collapsed, lowercased — but a
        // space adjacent to `*` is a literal space in the glob (it is not eaten).
        assert_eq!(
            TagPattern::parse("  Series :  Zero  Mission* ").unwrap(),
            TagPattern::NamespaceGlob {
                namespace: "series".into(),
                glob: "zero mission*".into()
            }
        );
        assert_eq!(
            TagPattern::parse("zero *").unwrap(),
            TagPattern::AnyNamespaceGlob {
                glob: "zero *".into()
            }
        );
    }

    #[test]
    fn rejects_unsupported_patterns() {
        for bad in [
            "*",       // bare wildcard: matches everything
            "**",      // all-stars: still matches everything
            "char*:x", // wildcard in the namespace
            ":foo*",   // empty namespace before ':'
            "no-star", // no wildcard at all
        ] {
            assert!(
                TagPattern::parse(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn tag_pattern_display_is_canonical() {
        assert_eq!(
            TagPattern::parse("  Meme : Bad* ").unwrap().to_string(),
            "meme:bad*"
        );
        assert_eq!(
            TagPattern::parse("Character:*").unwrap().to_string(),
            "character:*"
        );
        assert_eq!(TagPattern::parse("Samus*").unwrap().to_string(), "samus*");
        assert_eq!(TagPattern::parse("*Samus").unwrap().to_string(), "*samus");
        assert_eq!(TagPattern::parse("Sam*us").unwrap().to_string(), "sam*us");
    }

    #[test]
    fn parses_size_with_units() {
        assert_eq!(
            SystemPredicate::parse("size>=5mb").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Size,
                op: CmpOp::Ge,
                value: 5 * 1024 * 1024,
            }
        );
        // No unit ⇒ bytes.
        assert_eq!(
            SystemPredicate::parse("size>1024").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Size,
                op: CmpOp::Gt,
                value: 1024,
            }
        );
        // kb/gb, case-insensitive.
        assert_eq!(
            SystemPredicate::parse("SIZE<2KB").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Size,
                op: CmpOp::Lt,
                value: 2048,
            }
        );
        assert_eq!(
            SystemPredicate::parse("size<=1gb").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Size,
                op: CmpOp::Le,
                value: 1024 * 1024 * 1024,
            }
        );
    }

    #[test]
    fn parses_duration_with_units() {
        assert_eq!(
            SystemPredicate::parse("duration>30s").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Duration,
                op: CmpOp::Gt,
                value: 30_000,
            }
        );
        assert_eq!(
            SystemPredicate::parse("duration<500ms").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Duration,
                op: CmpOp::Lt,
                value: 500,
            }
        );
        assert_eq!(
            SystemPredicate::parse("duration>=2m").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Duration,
                op: CmpOp::Ge,
                value: 120_000,
            }
        );
        assert_eq!(
            SystemPredicate::parse("duration=1h").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Duration,
                op: CmpOp::Eq,
                value: 3_600_000,
            }
        );
    }

    #[test]
    fn parses_dimensions_bare_pixels() {
        assert_eq!(
            SystemPredicate::parse("width>1920").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Width,
                op: CmpOp::Gt,
                value: 1920,
            }
        );
        assert_eq!(
            SystemPredicate::parse("height<=1080").unwrap(),
            SystemPredicate::Compare {
                field: SysField::Height,
                op: CmpOp::Le,
                value: 1080,
            }
        );
    }

    #[test]
    fn parses_filetype_lowercased() {
        assert_eq!(
            SystemPredicate::parse("type=image/PNG").unwrap(),
            SystemPredicate::FileType {
                mime: "image/png".into()
            }
        );
    }

    // --- category form of system:type= (#288) ------------------------------

    #[test]
    fn parses_type_category_image() {
        assert_eq!(
            SystemPredicate::parse("type=image").unwrap(),
            SystemPredicate::FileTypeCategory {
                category: FileCategory::Image
            }
        );
    }

    #[test]
    fn parses_type_category_animation() {
        assert_eq!(
            SystemPredicate::parse("type=animation").unwrap(),
            SystemPredicate::FileTypeCategory {
                category: FileCategory::Animation
            }
        );
    }

    #[test]
    fn parses_type_category_video() {
        assert_eq!(
            SystemPredicate::parse("type=video").unwrap(),
            SystemPredicate::FileTypeCategory {
                category: FileCategory::Video
            }
        );
    }

    #[test]
    fn parses_type_category_case_insensitive() {
        assert_eq!(
            SystemPredicate::parse("type=IMAGE").unwrap(),
            SystemPredicate::FileTypeCategory {
                category: FileCategory::Image
            }
        );
        assert_eq!(
            SystemPredicate::parse("type=Animation").unwrap(),
            SystemPredicate::FileTypeCategory {
                category: FileCategory::Animation
            }
        );
        assert_eq!(
            SystemPredicate::parse("type=VIDEO").unwrap(),
            SystemPredicate::FileTypeCategory {
                category: FileCategory::Video
            }
        );
    }

    #[test]
    fn rejects_unknown_type_category() {
        assert!(
            SystemPredicate::parse("type=foo").is_err(),
            "unknown category should be rejected"
        );
        assert!(
            SystemPredicate::parse("type=picture").is_err(),
            "unknown category should be rejected"
        );
    }

    #[test]
    fn exact_mime_still_works_with_slash() {
        // Regression: the slash check must not break exact-MIME parsing.
        assert_eq!(
            SystemPredicate::parse("type=image/png").unwrap(),
            SystemPredicate::FileType {
                mime: "image/png".into()
            }
        );
        assert_eq!(
            SystemPredicate::parse("type=video/mp4").unwrap(),
            SystemPredicate::FileType {
                mime: "video/mp4".into()
            }
        );
    }

    #[test]
    fn rejects_malformed_system_predicates() {
        for bad in [
            "bogus>1",    // unknown field
            "type>x",     // type with a non-`=` op
            "width>10px", // unit on a dimension
            "size>5xb",   // bad unit
            "size>5.5mb", // non-integer magnitude
            "width>-1",   // negative magnitude
            "size>",      // missing magnitude
            "type=",      // empty mime
            "size",       // no operator
            "duration5s", // no operator
        ] {
            assert!(
                SystemPredicate::parse(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    // --- parse_query (token stream -> Query) -------------------------------

    #[test]
    fn parses_single_tag() {
        let q = parse_query(&toks("character:samus")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Tag(
                Tag::parse("character:samus").unwrap(),
                MatchMode::Expanded
            )]
        );
    }

    #[test]
    fn parses_and_of_several() {
        let q = parse_query(&toks("a b c")).unwrap();
        assert_eq!(q.predicates.len(), 3);
        assert!(
            q.predicates
                .iter()
                .all(|p| matches!(p, Predicate::Tag(_, _)))
        );
    }

    #[test]
    fn parses_negation() {
        let q = parse_query(&toks("a -b")).unwrap();
        assert_eq!(
            q.predicates,
            vec![
                Predicate::Tag(Tag::parse("a").unwrap(), MatchMode::Expanded),
                Predicate::Not(Tag::parse("b").unwrap(), MatchMode::Expanded),
            ]
        );
    }

    #[test]
    fn parses_or_group() {
        let q = parse_query(&toks("a or b or c")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Or(vec![
                (Tag::parse("a").unwrap(), MatchMode::Expanded),
                (Tag::parse("b").unwrap(), MatchMode::Expanded),
                (Tag::parse("c").unwrap(), MatchMode::Expanded),
            ])]
        );
    }

    #[test]
    fn or_is_case_insensitive_and_combines_with_and() {
        let q = parse_query(&toks("a OR b c")).unwrap();
        assert_eq!(
            q.predicates,
            vec![
                Predicate::Or(vec![
                    (Tag::parse("a").unwrap(), MatchMode::Expanded),
                    (Tag::parse("b").unwrap(), MatchMode::Expanded),
                ]),
                Predicate::Tag(Tag::parse("c").unwrap(), MatchMode::Expanded),
            ]
        );
    }

    #[test]
    fn or_group_followed_by_negation() {
        let q = parse_query(&toks("a or b -c")).unwrap();
        assert_eq!(
            q.predicates,
            vec![
                Predicate::Or(vec![
                    (Tag::parse("a").unwrap(), MatchMode::Expanded),
                    (Tag::parse("b").unwrap(), MatchMode::Expanded),
                ]),
                Predicate::Not(Tag::parse("c").unwrap(), MatchMode::Expanded),
            ]
        );
    }

    #[test]
    fn two_separate_or_groups() {
        let q = parse_query(&toks("a or b c or d")).unwrap();
        assert_eq!(
            q.predicates,
            vec![
                Predicate::Or(vec![
                    (Tag::parse("a").unwrap(), MatchMode::Expanded),
                    (Tag::parse("b").unwrap(), MatchMode::Expanded),
                ]),
                Predicate::Or(vec![
                    (Tag::parse("c").unwrap(), MatchMode::Expanded),
                    (Tag::parse("d").unwrap(), MatchMode::Expanded),
                ]),
            ]
        );
    }

    #[test]
    fn empty_tokens_is_error() {
        assert!(parse_query(&[]).is_err());
    }

    #[test]
    fn dangling_or_is_error() {
        assert!(parse_query(&toks("or a")).is_err());
        assert!(parse_query(&toks("a or")).is_err());
        assert!(parse_query(&toks("-a or b")).is_err());
    }

    #[test]
    fn empty_subtag_token_is_error() {
        assert!(parse_query(&toks("-")).is_err());
    }

    #[test]
    fn parse_query_namespace_wildcard() {
        let q = parse_query(&toks("character:*")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Wild(
                TagPattern::NamespaceAny {
                    namespace: "character".into()
                },
                MatchMode::Expanded
            )]
        );
    }

    #[test]
    fn parse_query_prefix_wildcard() {
        let q = parse_query(&toks("samus*")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Wild(
                TagPattern::AnyNamespaceGlob {
                    glob: "samus*".into()
                },
                MatchMode::Expanded
            )]
        );
    }

    #[test]
    fn parse_query_leading_wildcard() {
        let q = parse_query(&toks("*samus")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Wild(
                TagPattern::AnyNamespaceGlob {
                    glob: "*samus".into()
                },
                MatchMode::Expanded
            )]
        );
    }

    #[test]
    fn parse_query_negated_wildcard() {
        let q = parse_query(&toks("-character:*")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::NotWild(
                TagPattern::NamespaceAny {
                    namespace: "character".into()
                },
                MatchMode::Expanded
            )]
        );
    }

    #[test]
    fn parses_mixed_wildcard_exact_negation() {
        let q = parse_query(&toks("character:* series:metroid -meta:wip")).unwrap();
        assert_eq!(q.predicates.len(), 3);
        assert!(matches!(q.predicates[0], Predicate::Wild(_, _)));
        assert!(matches!(q.predicates[1], Predicate::Tag(_, _)));
        assert!(matches!(q.predicates[2], Predicate::Not(_, _)));
    }

    #[test]
    fn wildcard_in_or_group_is_error() {
        assert!(parse_query(&toks("a or character:*")).is_err());
        assert!(parse_query(&toks("character:* or a")).is_err());
    }

    #[test]
    fn malformed_wildcard_is_error() {
        assert!(parse_query(&toks("char*cter:samus")).is_err()); // `*` in namespace
        assert!(parse_query(&toks("*")).is_err()); // bare wildcard
    }

    #[test]
    fn parses_system_predicate() {
        let q = parse_query(&toks("system:size>=5mb")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::System(
                SystemPredicate::parse("size>=5mb").unwrap()
            )]
        );
    }

    #[test]
    fn parses_negated_system_predicate() {
        let q = parse_query(&toks("-system:duration<10s")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::NotSystem(
                SystemPredicate::parse("duration<10s").unwrap()
            )]
        );
    }

    #[test]
    fn system_prefix_is_case_insensitive() {
        let q = parse_query(&toks("SYSTEM:type=image/png")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::System(
                SystemPredicate::parse("type=image/png").unwrap()
            )]
        );
    }

    #[test]
    fn multibyte_tag_does_not_panic_on_system_prefix_check() {
        // `もぐらもぐら` is 18 bytes; the `system:` prefix probe (`tok[..7]`) would
        // land mid-character and panic on a byte slice. It must parse as a plain
        // tag instead.
        let q = parse_query(&toks("もぐらもぐら")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Tag(
                Tag::parse("もぐらもぐら").unwrap(),
                MatchMode::Expanded
            )]
        );
    }

    #[test]
    fn parses_mixed_system_tag_wildcard() {
        let q = parse_query(&toks("character:* system:size>1mb -meta:wip")).unwrap();
        assert_eq!(q.predicates.len(), 3);
        assert!(matches!(q.predicates[0], Predicate::Wild(_, _)));
        assert!(matches!(q.predicates[1], Predicate::System(_)));
        assert!(matches!(q.predicates[2], Predicate::Not(_, _)));
    }

    #[test]
    fn system_in_or_group_is_error() {
        assert!(parse_query(&toks("a or system:size>1mb")).is_err());
        assert!(parse_query(&toks("system:size>1mb or a")).is_err());
    }

    #[test]
    fn malformed_system_predicate_is_error() {
        assert!(parse_query(&toks("system:bogus>1")).is_err());
        assert!(parse_query(&toks("system:size>5.5mb")).is_err());
    }

    // --- per-term `=tag` exact operator (#9) -------------------------------

    #[test]
    fn parses_exact_tag() {
        let q = parse_query(&toks("=character:samus")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Tag(
                Tag::parse("character:samus").unwrap(),
                MatchMode::Exact
            )]
        );
    }

    #[test]
    fn bare_tag_is_expanded_by_default() {
        let q = parse_query(&toks("character:samus")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Tag(
                Tag::parse("character:samus").unwrap(),
                MatchMode::Expanded
            )]
        );
    }

    #[test]
    fn parses_negated_exact_tag() {
        let q = parse_query(&toks("-=character:samus")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Not(
                Tag::parse("character:samus").unwrap(),
                MatchMode::Exact
            )]
        );
    }

    #[test]
    fn exact_is_per_member_in_or_group() {
        let q = parse_query(&toks("=a or b")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Or(vec![
                (Tag::parse("a").unwrap(), MatchMode::Exact),
                (Tag::parse("b").unwrap(), MatchMode::Expanded),
            ])]
        );
        let q2 = parse_query(&toks("=a or =b")).unwrap();
        assert_eq!(
            q2.predicates,
            vec![Predicate::Or(vec![
                (Tag::parse("a").unwrap(), MatchMode::Exact),
                (Tag::parse("b").unwrap(), MatchMode::Exact),
            ])]
        );
    }

    #[test]
    fn parses_exact_wildcard() {
        let q = parse_query(&toks("=character:*")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Wild(
                TagPattern::NamespaceAny {
                    namespace: "character".into()
                },
                MatchMode::Exact
            )]
        );
    }

    #[test]
    fn exact_system_predicate_is_error() {
        assert!(parse_query(&toks("=system:size>1mb")).is_err());
        assert!(parse_query(&toks("-=system:duration<10s")).is_err());
    }

    #[test]
    fn equals_dash_ordering_is_error() {
        assert!(parse_query(&toks("=-character:samus")).is_err());
        assert!(parse_query(&toks("=a or =-b")).is_err());
    }

    #[test]
    fn tokenize_splits_on_unquoted_whitespace() {
        assert_eq!(tokenize("a b  c"), vec!["a", "b", "c"]);
        assert_eq!(tokenize("   "), Vec::<String>::new());
    }

    #[test]
    fn tokenize_keeps_quoted_phrases_whole() {
        assert_eq!(tokenize("\"zero mission\""), vec!["zero mission"]);
        assert_eq!(
            tokenize("character:\"zero mission\""),
            vec!["character:zero mission"]
        );
        assert_eq!(
            tokenize("\"zero mission\" -\"prime 3\""),
            vec!["zero mission", "-prime 3"]
        );
    }

    #[test]
    fn tokenize_preserves_operators_inside_quotes() {
        // `*` and `:` survive a phrase, so quoted multi-word wildcards still work.
        assert_eq!(tokenize("\"zero mission*\""), vec!["zero mission*"]);
        assert_eq!(
            tokenize("an unterminated\"quote"),
            vec!["an", "unterminatedquote"]
        );
    }

    #[test]
    fn quoted_multiword_tag_parses_as_one_predicate() {
        let q = parse_query(&toks("character:\"zero mission\"")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Tag(
                Tag::parse("character:zero mission").unwrap(),
                MatchMode::Expanded
            )]
        );
    }

    // --- system:origin=<name> predicates (#165) ----------------------------

    #[test]
    fn parses_origin_named() {
        // Positive named origin.
        let q = parse_query(&toks("system:origin=hydrus")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::System(SystemPredicate::Origin {
                name: Some("hydrus".into())
            })]
        );
        // Negated named origin.
        let q2 = parse_query(&toks("-system:origin=hydrus")).unwrap();
        assert_eq!(
            q2.predicates,
            vec![Predicate::NotSystem(SystemPredicate::Origin {
                name: Some("hydrus".into())
            })]
        );
    }

    #[test]
    fn parses_origin_manual_reserved() {
        // `manual` (case-insensitive) → None.
        assert_eq!(
            SystemPredicate::parse("origin=manual").unwrap(),
            SystemPredicate::Origin { name: None }
        );
        assert_eq!(
            SystemPredicate::parse("origin=MANUAL").unwrap(),
            SystemPredicate::Origin { name: None }
        );
        assert_eq!(
            SystemPredicate::parse("origin=Manual").unwrap(),
            SystemPredicate::Origin { name: None }
        );
    }

    #[test]
    fn parses_origin_case_insensitive_prefix() {
        // The `system:` prefix is already case-insensitive via existing machinery;
        // the body is lowercased, so `ORIGIN=Hydrus` parses with lowercased value.
        let q = parse_query(&toks("SYSTEM:ORIGIN=Hydrus")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::System(SystemPredicate::Origin {
                name: Some("hydrus".into())
            })]
        );
    }

    #[test]
    fn parses_origin_quoted_spaces() {
        // `system:origin="wd14 tagger"` arrives as one token via tokenize.
        let q = parse_query(&tokenize("system:origin=\"wd14 tagger\"")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::System(SystemPredicate::Origin {
                name: Some("wd14 tagger".into())
            })]
        );
    }

    #[test]
    fn parses_origin_value_containing_equals() {
        // Split at first `=` only: `origin=a=b` → name `a=b`.
        assert_eq!(
            SystemPredicate::parse("origin=a=b").unwrap(),
            SystemPredicate::Origin {
                name: Some("a=b".into())
            }
        );
    }

    #[test]
    fn rejects_origin_non_eq_operators() {
        // Only `=` is legal; any other operator → BadSystem.
        assert!(SystemPredicate::parse("origin>foo").is_err());
        assert!(SystemPredicate::parse("origin<foo").is_err());
        assert!(SystemPredicate::parse("origin>=foo").is_err());
        assert!(SystemPredicate::parse("origin").is_err()); // no op
        assert!(SystemPredicate::parse("origin=").is_err()); // empty value
    }

    #[test]
    fn rejects_origin_in_or_group() {
        assert!(parse_query(&toks("a or system:origin=x")).is_err());
        assert!(parse_query(&toks("system:origin=x or a")).is_err());
    }

    #[test]
    fn rejects_origin_with_exact_marker() {
        assert!(parse_query(&toks("=system:origin=x")).is_err());
        assert!(parse_query(&toks("-=system:origin=x")).is_err());
    }

    // --- system:untagged predicate (#283 slice 1) ---------------------------

    #[test]
    fn parses_untagged() {
        let q = parse_query(&toks("system:untagged")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::System(SystemPredicate::Untagged)]
        );
        let q2 = parse_query(&toks("SYSTEM:UNTAGGED")).unwrap();
        assert_eq!(
            q2.predicates,
            vec![Predicate::System(SystemPredicate::Untagged)]
        );
    }

    #[test]
    fn untagged_rejects_trailing_junk() {
        assert!(SystemPredicate::parse("untagged>5").is_err());
        assert!(SystemPredicate::parse("untagged=1").is_err());
    }

    #[test]
    fn untagged_is_standalone() {
        assert!(parse_query(&toks("system:untagged or foo")).is_err());
        assert!(parse_query(&toks("foo or system:untagged")).is_err());
    }

    #[test]
    fn negated_untagged_parses() {
        let q = parse_query(&toks("-system:untagged")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::NotSystem(SystemPredicate::Untagged)]
        );
    }

    // --- absolute date comparators (#283 slice 2) ---------------------------

    #[test]
    fn parses_absolute_dates_all_operators() {
        // Pinned: 2026-01-01 -> days_from_civil = 20454 -> Absolute(1_767_225_600).
        let expected = DateValue::Absolute(1_767_225_600);
        let cases: [(&str, CmpOp); 5] = [
            ("system:imported_at>=2026-01-01", CmpOp::Ge),
            ("system:imported_at<=2026-01-01", CmpOp::Le),
            ("system:imported_at>2026-01-01", CmpOp::Gt),
            ("system:imported_at<2026-01-01", CmpOp::Lt),
            ("system:imported_at=2026-01-01", CmpOp::Eq),
        ];
        for (tok, op) in cases {
            let q = parse_query(&toks(tok)).unwrap();
            assert_eq!(
                q.predicates,
                vec![Predicate::System(SystemPredicate::Date {
                    field: DateField::ImportedAt,
                    op,
                    value: expected,
                })],
                "token: {tok}"
            );
        }
    }

    #[test]
    fn absolute_date_rejects_bad_calendar() {
        assert!(SystemPredicate::parse("imported_at=2026-02-30").is_err());
        assert!(SystemPredicate::parse("imported_at=2026-13-01").is_err());
        assert!(SystemPredicate::parse("imported_at=2026-1-1").is_err());
    }

    #[test]
    fn absolute_date_leap_day_ok() {
        // Pinned: 2024-02-29 -> Absolute(1_709_164_800).
        assert_eq!(
            SystemPredicate::parse("imported_at=2024-02-29").unwrap(),
            SystemPredicate::Date {
                field: DateField::ImportedAt,
                op: CmpOp::Eq,
                value: DateValue::Absolute(1_709_164_800),
            }
        );
        assert!(SystemPredicate::parse("imported_at=2026-02-29").is_err());
    }

    #[test]
    fn bare_integer_date_is_rejected() {
        assert!(SystemPredicate::parse("imported_at=17672256").is_err());
        assert!(SystemPredicate::parse("imported_at>=0").is_err());
    }

    // --- relative date comparators (#283 slice 3) ---------------------------

    #[test]
    fn parses_relative_durations() {
        let cases: [(&str, i64); 4] = [
            ("system:imported_at<1h", 3_600),
            ("system:imported_at<1d", 86_400),
            ("system:imported_at<2w", 1_209_600),
            ("system:imported_at<3m", 7_776_000),
        ];
        for (tok, secs) in cases {
            let q = parse_query(&toks(tok)).unwrap();
            assert_eq!(
                q.predicates,
                vec![Predicate::System(SystemPredicate::Date {
                    field: DateField::ImportedAt,
                    op: CmpOp::Lt,
                    value: DateValue::Relative(secs),
                })],
                "token: {tok}"
            );
        }
    }

    #[test]
    fn relative_eq_is_rejected() {
        assert!(SystemPredicate::parse("imported_at=1d").is_err());
    }

    #[test]
    fn relative_rejects_unknown_unit() {
        assert!(SystemPredicate::parse("imported_at<1y").is_err());
        assert!(SystemPredicate::parse("imported_at<1s").is_err());
        assert!(SystemPredicate::parse("imported_at<1").is_err());
    }

    // --- text: predicate (#267, M5) ----------------------------------------

    #[test]
    fn parses_text_predicate() {
        let q = parse_query(&toks("text:solvent")).unwrap();
        assert_eq!(q.predicates, vec![Predicate::Text("solvent".into())]);
    }

    #[test]
    fn parses_negated_text_predicate() {
        let q = parse_query(&toks("-text:foo")).unwrap();
        assert_eq!(q.predicates, vec![Predicate::NotText("foo".into())]);
    }

    #[test]
    fn text_prefix_case_insensitive() {
        let q = parse_query(&toks("TEXT:solvent")).unwrap();
        assert_eq!(q.predicates, vec![Predicate::Text("solvent".into())]);
        let q2 = parse_query(&toks("Text:solvent")).unwrap();
        assert_eq!(q2.predicates, vec![Predicate::Text("solvent".into())]);
    }

    #[test]
    fn text_body_preserved_verbatim() {
        // The body after text: is passed through as-is; sanitization is the DB layer's job.
        let q = parse_query(&toks("text:two words")).unwrap();
        // "text:two" and "words" are separate tokens; "words" is a plain tag.
        assert_eq!(q.predicates.len(), 2);
        assert_eq!(q.predicates[0], Predicate::Text("two".into()));

        // Quoted phrase arrives as one token: "text:commission piece" → Text("commission piece").
        let q2 = parse_query(&tokenize("text:\"commission piece\"")).unwrap();
        assert_eq!(
            q2.predicates,
            vec![Predicate::Text("commission piece".into())]
        );
    }

    #[test]
    fn text_empty_body_is_allowed() {
        // text: with no body (empty string after prefix) produces Text("").
        // The DB layer's search_notes sanitization handles empty queries.
        let q = parse_query(&toks("text:")).unwrap();
        assert_eq!(q.predicates, vec![Predicate::Text("".into())]);
    }

    #[test]
    fn text_in_or_group_is_error() {
        assert!(parse_query(&toks("a or text:foo")).is_err());
        assert!(parse_query(&toks("text:foo or a")).is_err());
    }

    #[test]
    fn text_with_exact_marker_is_error() {
        assert!(parse_query(&toks("=text:foo")).is_err());
        assert!(parse_query(&toks("-=text:foo")).is_err());
    }

    #[test]
    fn text_combines_with_tag_and_system() {
        // text: composes with tag and system predicates via AND.
        let q = parse_query(&toks("character:samus text:solvent system:size>1mb")).unwrap();
        assert_eq!(q.predicates.len(), 3);
        assert!(matches!(q.predicates[0], Predicate::Tag(_, _)));
        assert!(matches!(q.predicates[1], Predicate::Text(_)));
        assert!(matches!(q.predicates[2], Predicate::System(_)));
    }

    #[test]
    fn plain_tag_query_unchanged_by_text_addition() {
        // Existing tag query still works byte-for-byte when no text: term is present.
        let q = parse_query(&toks("character:samus -meta:wip")).unwrap();
        assert_eq!(
            q.predicates,
            vec![
                Predicate::Tag(Tag::parse("character:samus").unwrap(), MatchMode::Expanded),
                Predicate::Not(Tag::parse("meta:wip").unwrap(), MatchMode::Expanded),
            ]
        );
    }

    // --- name: predicate (#283 slice 4) ---------------------------------------

    #[test]
    fn parses_bare_name_glob() {
        let q = parse_query(&toks("name:IMG_*")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::System(SystemPredicate::Name {
                glob: "img_*".into()
            })]
        );
    }

    #[test]
    fn parses_system_name_synonym() {
        let q = parse_query(&toks("system:name=IMG_*")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::System(SystemPredicate::Name {
                glob: "img_*".into()
            })]
        );
    }

    #[test]
    fn exact_marker_keeps_name_as_a_tag() {
        let q = parse_query(&toks("=name:foo")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Tag(
                Tag::parse("name:foo").unwrap(),
                MatchMode::Exact
            )]
        );
        let q2 = parse_query(&toks("-=name:foo")).unwrap();
        assert_eq!(
            q2.predicates,
            vec![Predicate::Not(
                Tag::parse("name:foo").unwrap(),
                MatchMode::Exact
            )]
        );
    }

    #[test]
    fn exact_marker_keeps_starred_name_as_a_tag_wildcard() {
        // `=name:IMG_*` skips the `Expanded`-gated name arm (decision 12) and
        // lands on the wildcard arm as a literal tag-namespace glob.
        // `TagPattern::parse` lowercases both namespace and glob via `normalize`.
        let q = parse_query(&toks("=name:IMG_*")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::Wild(
                TagPattern::NamespaceGlob {
                    namespace: "name".into(),
                    glob: "img_*".into(),
                },
                MatchMode::Exact
            )]
        );
    }

    #[test]
    fn name_is_standalone() {
        assert!(parse_query(&toks("name:a* or b")).is_err());
    }

    #[test]
    fn empty_name_is_bad_system() {
        assert!(parse_query(&toks("name:")).is_err());
        assert!(parse_query(&toks("system:name=")).is_err());
    }

    #[test]
    fn glob_matches_cases() {
        assert!(glob_matches("img_*", "img_1.png")); // prefix
        assert!(glob_matches("*.png", "img_1.png")); // suffix
        assert!(glob_matches("img_*_1.png", "img_final_1.png")); // interior
        assert!(glob_matches("*a*b*", "xaxbx")); // multiple `*`
        assert!(glob_matches("**", "anything")); // `**` collapses fine
        assert!(glob_matches("a.png", "a.png")); // no `*` => exact match
        assert!(!glob_matches("a.png", "xa.png")); // no `*` => exact, not substring
        assert!(glob_matches("*", "")); // empty haystack vs `*`
        assert!(!glob_matches("a", "")); // empty haystack vs a literal
        // Regression (fix round 1): a `*` in the glob must never be consumed
        // as a literal match against a literal `*` in the haystack — it is
        // always a metacharacter, so a backtrack point must be recorded.
        assert!(glob_matches("*", "*a.png"));
        assert!(glob_matches("*x", "*y x"));
        assert!(glob_matches("a*b*c", "axbxbxc"));
        assert!(glob_matches("*a", "ba"));
        assert!(!glob_matches("*a", "bab"));
    }

    #[test]
    fn name_in_or_group_tail_is_bad_query() {
        assert!(parse_query(&toks("foo or name:a.png")).is_err());
        // The other half of decision 17: an exact-marked `name:` is an
        // ordinary tag and *may* join an `or` group.
        assert!(parse_query(&toks("foo or =name:bar")).is_ok());
    }

    #[test]
    fn negated_name_parses() {
        let q = parse_query(&toks("-name:a*")).unwrap();
        assert_eq!(
            q.predicates,
            vec![Predicate::NotSystem(SystemPredicate::Name {
                glob: "a*".into()
            })]
        );
    }

    #[test]
    fn name_composes_with_other_predicates() {
        let q = parse_query(&toks("name:a* system:untagged -meta:wip")).unwrap();
        assert_eq!(q.predicates.len(), 3);
        assert!(matches!(
            q.predicates[0],
            Predicate::System(SystemPredicate::Name { .. })
        ));
        assert!(matches!(
            q.predicates[1],
            Predicate::System(SystemPredicate::Untagged)
        ));
        assert!(matches!(q.predicates[2], Predicate::Not(_, _)));
    }
}
