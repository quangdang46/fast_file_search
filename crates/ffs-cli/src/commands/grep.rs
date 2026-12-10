use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use memchr::memmem;
use serde::Serialize;

use crate::cli::OutputFormat;
use crate::commands::pagination::footer_at_least;

/// Bytes examined by the leading binary probe.
/// Binary-detection probe window.
///
/// ripgrep decides binary-vs-text from an initial block of the file (512
/// bytes in `grep-searcher`'s current source), NOT from the whole file. ffs
/// matches that contract: only this many leading bytes decide binary-vs-text.
/// Probing only the head is also what makes `--no-ignore` on a build-output
/// tree tractable — each rejected file costs one small read instead of its
/// full size.
const BINARY_PROBE_LEN: usize = 512;

/// Read a file's bytes for searching, rejecting binaries from a leading probe
/// before paying for the full read.
///
/// The probe is what makes `--no-ignore` on a build-output tree tractable:
/// `target/` here holds ~28GB across 42k files, and a full `read_to_end` per
/// file costs the whole tree on every run. Deciding "binary" from the first
/// chunk — exactly as ripgrep does — turns that into a few KB per rejected
/// file. (Measured on this repo: `rg --no-ignore` 614ms vs `rg -a
/// --no-ignore` 13729ms, i.e. ~95% of rg's time there is this cheap skip.)
///
/// Returns `Ok(None)` when the file should be skipped: binary content, or a
/// failed/partial probe read. `search_text` (`-a`/`--text`) disables binary
/// rejection, matching rg.
///
/// Small files still cost one open + one read: the probe buffer is grown into
/// the full content rather than read twice. Large files are memory-mapped
/// instead of copied (same policy as `ffs_search::FileContent` loads:
/// Unix only, past 256 KiB; Windows reads, since mmap holds the handle and
/// blocks editors from saving). Any mmap failure falls back to the read path.
fn read_for_search(
    path: &Path,
    search_text: bool,
) -> std::io::Result<Option<ffs_search::FileContent>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;

    #[cfg(not(target_os = "windows"))]
    {
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len >= 256 * 1024 {
            if let Ok(mmap) = unsafe { memmap2::Mmap::map(&file) } {
                let probe = &mmap[..mmap.len().min(BINARY_PROBE_LEN)];
                if probe.contains(&0u8) {
                    if ffs_search::bom::decode_utf16(probe).is_some() {
                        if let Some(text) = ffs_search::bom::decode_utf16(&mmap) {
                            return Ok(Some(ffs_search::FileContent::Buffer(text.into_bytes())));
                        }
                    }
                    if !search_text {
                        return Ok(None);
                    }
                }
                return Ok(Some(ffs_search::FileContent::Mmap(mmap)));
            }
            // mmap failed (e.g. special file): fall through to the read path.
        }
    }

    // Leading probe — decides binaries before the size of the file matters.
    let mut buf = vec![0u8; BINARY_PROBE_LEN];
    let mut filled = 0usize;
    while filled < BINARY_PROBE_LEN {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(filled);

    if buf.contains(&0u8) {
        // NUL bytes usually mean binary — but UTF-16 text is NUL-heavy by
        // construction. Probe-decode cheaply; only slurp the rest when the
        // leading bytes really look like UTF-16. `-a` is a superset of the
        // default: it must not make a UTF-16 file unfindable, so the
        // transcode attempt runs whether or not `search_text` is set.
        if ffs_search::bom::decode_utf16(&buf).is_some() {
            file.read_to_end(&mut buf)?;
            return Ok(ffs_search::bom::decode_utf16(&buf)
                .map(String::into_bytes)
                .map(ffs_search::FileContent::Buffer));
        }
        if !search_text {
            return Ok(None);
        }
    }
    if filled < BINARY_PROBE_LEN {
        return Ok(Some(ffs_search::FileContent::Buffer(buf))); // probe already consumed the whole file
    }

    // Larger text file: continue from where the probe stopped.
    file.read_to_end(&mut buf)?;
    Ok(Some(ffs_search::FileContent::Buffer(buf)))
}

/// Probe-only read for the `-l` fast path: fetch the leading chunk and decide
/// whether the file can be rejected without the full read.
///
/// Returns `Ok(None)` for binaries (and unreadable files) — the caller skips.
/// Otherwise returns the leading chunk plus whether it covered the whole file,
/// so the caller can answer definitively for small files and fall back to
/// `read_for_search` for the rest.
///
/// `whole_file` is exact, not heuristic: after filling the probe buffer we
/// attempt one more byte. EOF there proves the probe consumed everything;
/// any byte (or an I/O error, conservatively) means there is more.
///
/// Why the extra read matters: `filled < BINARY_PROBE_LEN` alone reports
/// "whole file" only when the final `read` returned short — but a file whose
/// size is an exact multiple of the window fills the buffer without hitting
/// EOF, and would be misreported as partial. The old comment called that
/// "redundant but harmless"; it is not harmless, because the caller trusts
/// `whole_file == true` to answer *negatively* from the prefix alone.
fn read_prefix(
    path: &Path,
    search_text: bool,
) -> std::io::Result<Option<(ffs_search::FileContent, bool)>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; BINARY_PROBE_LEN];
    let mut filled = 0usize;
    while filled < BINARY_PROBE_LEN {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(filled);

    if buf.contains(&0u8) {
        // UTF-16 text trips the NUL check — hand off to the full read path,
        // which transcodes before matching (also under `-a`, see above).
        if ffs_search::bom::decode_utf16(&buf).is_some() {
            return read_for_search(path, search_text).map(|opt| opt.map(|c| (c, true)));
        }
        if !search_text {
            return Ok(None);
        }
    }

    // Exact EOF check: only a 0-byte read proves the probe saw everything.
    let whole_file = if filled < BINARY_PROBE_LEN {
        true
    } else {
        let mut extra = [0u8; 1];
        match file.read(&mut extra) {
            Ok(0) => true,
            // More content (or an error we treat as more content): the prefix
            // alone cannot answer. The unused byte is dropped — the fallback
            // `read_for_search` re-reads the file from the start.
            _ => false,
        }
    };
    Ok(Some((ffs_search::FileContent::Buffer(buf), whole_file)))
}

/// Push a path-only hit (-l / --files-without-match) with the shared
/// take/stop accounting. Extracted so the -l fast path and the inverted
/// variant share one accounting implementation.
fn push_path_hit(
    path: &Path,
    hits_tx: &SyncSender<Vec<GrepHit>>,
    hit_counter: &AtomicUsize,
    stop: &std::sync::atomic::AtomicBool,
    take: usize,
) {
    let prior = hit_counter.fetch_add(1, Ordering::Relaxed);
    if prior >= take {
        stop.store(true, Ordering::Relaxed);
        return;
    }
    // A failed send means the receiver is gone (process exiting); drop it.
    let _ = hits_tx.send(vec![GrepHit {
        path: path.to_string_lossy().into_owned(),
        line: 0,
        text: String::new(),
        match_ranges: Vec::new(),
        column: None,
        byte_offset: None,
        context_before: Vec::new(),
        context_after: Vec::new(),
    }]);
}

/// Sort-or-stream deadline (fd's `ReceiverBuffer` model): if the walk
/// finishes within this window the result is sorted exactly like the old
/// buffered output; past it, rows stream as found and the footer gains a
/// `[streamed]` marker. Overridable for tests via
/// `FFS_GREP_STREAM_DEADLINE_MS` (0 forces streaming).
const STREAM_DEADLINE: Duration = Duration::from_millis(100);

fn stream_deadline() -> Duration {
    std::env::var("FFS_GREP_STREAM_DEADLINE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(STREAM_DEADLINE)
}

/// Threshold above which `-l`/`--files-without-match` streams a literal
/// needle through the file in chunks instead of `read_to_end`-ing it. Below
/// this, the one-shot read is cheaper (fewer syscalls, no chunk bookkeeping).
/// Keeps huge files (logs, dumps) from being fully loaded into RAM just to
/// answer a yes/no match question.
const STREAM_THRESHOLD: u64 = 8 * 1024 * 1024;

/// Streaming literal match for `-l`/`--files-without-match`: searches a file
/// in chunks via `BufReader`, short-circuiting at the first match without
/// allocating the full file content. Carries a small tail overlap between
/// chunks so a match spanning a chunk boundary is never missed.
///
/// Returns `None` when the file looks binary (NUL byte in the first
/// `BINARY_PROBE_LEN` bytes — the same window `read_for_search` uses) and
/// `search_text` is false, so streamed and non-streamed paths agree on which
/// files count at all.
fn stream_match_literal(
    path: &Path,
    needle: &[u8],
    case_insensitive: bool,
    search_text: bool,
) -> Option<bool> {
    use std::io::{BufReader, Read};
    let file = std::fs::File::open(path).ok()?;
    const CHUNK: usize = 64 * 1024;
    let overlap = needle.len().saturating_sub(1);
    let buf_size = CHUNK + overlap;
    let mut reader = BufReader::with_capacity(CHUNK, file);
    let mut buf = vec![0u8; buf_size];
    let mut filled = 0usize; // bytes currently in buf
    let mut first_chunk = true;

    loop {
        // Shift any carried-over tail to the start.
        if filled > 0 && overlap > 0 {
            let tail_start = filled.saturating_sub(overlap);
            buf.copy_within(tail_start..filled, 0);
            filled -= tail_start;
        } else {
            filled = 0;
        }

        // Fill the rest of the buffer from the reader.
        let read_start = filled;
        let read_end = buf_size;
        let n = match reader.read(&mut buf[read_start..read_end]) {
            Ok(0) => {
                // Last chunk — search what we have without overlap padding.
                if filled > 0 {
                    return Some(find_in_chunk(&buf[..filled], needle, case_insensitive));
                }
                return Some(false);
            }
            Ok(n) => n,
            Err(_) => return None,
        };
        filled = read_start + n;

        if first_chunk {
            first_chunk = false;
            // Same `BINARY_PROBE_LEN` window as `read_for_search` — a NUL
            // past it does not make the file binary (rg contract).
            if buf[..filled.min(BINARY_PROBE_LEN)].contains(&0u8) {
                // UTF-16 text trips the NUL check: slurp the rest and search
                // the transcoded UTF-8 instead of skipping the file. This
                // runs under `-a` too — `-a` must not lose UTF-16 files.
                if ffs_search::bom::decode_utf16(&buf[..filled]).is_some() {
                    let mut rest = Vec::new();
                    if reader.read_to_end(&mut rest).is_err() {
                        return None;
                    }
                    let mut full = buf[..filled].to_vec();
                    full.extend_from_slice(&rest);
                    let text = ffs_search::bom::decode_utf16(&full)?;
                    return Some(find_in_chunk(text.as_bytes(), needle, case_insensitive));
                }
                if !search_text {
                    return None;
                }
            }
        }

        if find_in_chunk(&buf[..filled], needle, case_insensitive) {
            return Some(true);
        }
    }
}

#[inline(always)]
fn find_in_chunk(haystack: &[u8], needle: &[u8], case_insensitive: bool) -> bool {
    if case_insensitive {
        // Case-insensitive: scan for first byte candidates, verify full needle.
        if needle.is_empty() {
            return true;
        }
        let first_lo = needle[0].to_ascii_lowercase();
        let first_hi = needle[0].to_ascii_uppercase();
        let rest = &needle[1..];
        for pos in memchr::memchr2_iter(first_lo, first_hi, haystack) {
            if pos + 1 + rest.len() <= haystack.len()
                && haystack[pos + 1..pos + 1 + rest.len()].eq_ignore_ascii_case(rest)
            {
                return true;
            }
        }
        false
    } else {
        memmem::find(haystack, needle).is_some()
    }
}

#[derive(Debug, Parser)]
#[command(after_help = "\
EXAMPLES:
  ffs grep TODO                            # smart-case literal search
  ffs grep '\\bTODO\\b' --regex            # forced regex (auto-detect would also pick this up)
  ffs grep -F '.is_file()'                 # force literal — '.' won't be a regex wildcard
  ffs grep --regex 'fn\\s+\\w+\\(' --root crates/  # signature-style regex over a sub-tree
  ffs grep -w error                        # whole-word match only
  ffs grep -l fixme                        # files-with-matches mode (one path per line)
  ffs grep -C 2 handleSubmit                # 2 lines of context before/after each match
  ffs grep TODO --offset 200                # page past the first 200 matches
  ffs grep TODO -c                           # per-file match counts (path:count)
  ffs grep TODO --column -b                  # path:line:column:offset:text rows
  ffs grep --files -g '*.rs'                 # list searchable files, no search
  ffs grep TODO --ndjson                     # one JSON object per match, streamed
  ffs grep TODO --explain                    # show the query plan on stderr
DETERMINISM:
  Text output is sorted by (path, line) when the walk finishes within
  100 ms. On slower walks rows stream in walk order with a ` [streamed]`
  footer marker, so byte-identical output across runs is guaranteed only
  for small trees — or by forcing the buffered path with a large
  FFS_GREP_STREAM_DEADLINE_MS (forces sorted output), or forcing the
  streamed path with 0. `--sort none` always streams in walk order.
EXIT CODES:
  0  success — including no matches (use --exit-no-match for rg parity)
  1  runtime error (bad regex with -r, empty needle, bad --root, …)
  2  usage error (clap)")]
pub struct Args {
    /// Pattern. Auto-detected as a regular expression when it contains any
    /// regex metacharacter (`.`, `*`, `+`, `?`, `^`, `$`, `[`, `(`, `|`, `\`).
    /// Force literal interpretation with `--fixed-strings`, or force regex
    /// with `--regex`. Not required with `--files` (no pattern is searched).
    #[arg(required_unless_present = "files")]
    pub needle: Option<String>,

    /// Maximum lines emitted total across all files.
    #[arg(long, default_value_t = 200)]
    pub limit: usize,

    /// Skip this many matches before starting the page. Use together with
    /// `--limit` to page past a truncated result set (see the `[N-M of
    /// total]` footer).
    #[arg(long, default_value_t = 0)]
    pub offset: usize,

    /// Match case sensitively (default: false / smart-case when unset).
    #[arg(short = 's', long)]
    pub case_sensitive: bool,

    /// Match case insensitively, overriding smart-case (like `rg -i`).
    #[arg(short = 'i', long = "ignore-case", conflicts_with = "case_sensitive")]
    pub ignore_case: bool,

    /// Force regex interpretation (overrides auto-detection).
    #[arg(short = 'r', long)]
    pub regex: bool,

    /// Force literal / fixed-string interpretation (overrides auto-detection).
    #[arg(short = 'F', long = "fixed-strings", conflicts_with = "regex")]
    pub fixed_strings: bool,

    /// Require whole-word matches (wraps the pattern with `\b…\b`).
    #[arg(short = 'w', long = "word-regexp")]
    pub word_regexp: bool,

    /// Word-boundary definition for `-w` on the literal path: `unicode`
    /// (default, like `rg -w` — letters and digits are word chars) or `ascii`
    /// (ASCII letters/digits only). Regex-mode `-w` always uses the regex
    /// engine's own `\b`.
    #[arg(long = "word-boundary", default_value = "unicode", value_parser = ["unicode", "ascii"])]
    pub word_boundary: String,

    /// Invert matching: select non-matching lines (like `rg -v`).
    #[arg(short = 'v', long = "invert-match")]
    pub invert_match: bool,

    /// Stop after N matches per file. 0 = unlimited (default).
    #[arg(long = "max-count", default_value_t = 0)]
    pub max_count: usize,

    /// Shorthand for `--max-count 1` per file (like `rg -m 1`).
    #[arg(short = 'm', long = "max-count-per-file")]
    pub max_count_per_file: Option<usize>,

    /// Output only the file paths (one per line) — like `rg -l`.
    #[arg(
        short = 'l',
        long = "files-with-matches",
        conflicts_with = "files_without_match"
    )]
    pub files_with_matches: bool,

    /// Output only files with NO match (like `rg --files-without-match`).
    #[arg(long = "files-without-match")]
    pub files_without_match: bool,

    /// Search hidden files and directories (like `rg --hidden`).
    #[arg(long)]
    pub hidden: bool,

    /// Don't respect `.gitignore` / `.ignore` files (like `rg --no-ignore`).
    #[arg(long)]
    pub no_ignore: bool,

    /// Search binary files as if they were text (like `rg -a/--text`).
    #[arg(short = 'a', long = "text")]
    pub text: bool,

    /// Include files matching the given glob (repeatable, like `rg -g`).
    /// Example: `-g '*.rs' -g '!target/**'`.
    #[arg(short = 'g', long = "glob")]
    pub globs: Vec<String>,

    /// Only show the matching part of each line (like `rg -o/--only-matching`).
    #[arg(short = 'o', long = "only-matching")]
    pub only_matching: bool,

    /// Group matches by file and enclosing symbol (like agentgrep).
    #[arg(long)]
    pub group: bool,

    /// Compact rg-like output: one `path:line:text` row per match, paths
    /// relative to the search root, no context lines or separators.
    /// Token-efficient for agents and pipes; implies relative paths.
    /// Explicit `-A`/`-B`/`-C` are ignored when set (use default output
    /// for context). `-l`/`--group` already emit compact shapes.
    /// Also applies to `-l`/`--files-without-match` path rows.
    #[arg(long)]
    pub compact: bool,

    /// Lines of context to show after each match (like `rg -A`).
    #[arg(short = 'A', long = "after-context", default_value_t = 0)]
    pub after_context: usize,

    /// Lines of context to show before each match (like `rg -B`).
    #[arg(short = 'B', long = "before-context", default_value_t = 0)]
    pub before_context: usize,

    /// Lines of context to show before AND after each match (like `rg -C`).
    /// Overridden per-side by `--after-context`/`--before-context` if those
    /// are also given.
    #[arg(short = 'C', long = "context", default_value_t = 0)]
    pub context: usize,

    /// Exit with status 1 when no matches are found (like `rg`). Default:
    /// exit 0 on no-match, 1 on runtime errors, 2 on usage errors.
    #[arg(long = "exit-no-match")]
    pub exit_no_match: bool,

    /// Print file paths separated by NUL bytes instead of newlines
    /// (like `rg --null` / `-0`). Applies to `-l` and
    /// `--files-without-match` path output.
    #[arg(short = '0', long)]
    pub null: bool,

    /// Truncate over-long matched lines to this many columns in text
    /// output, appending `…` (like `rg --max-columns`). JSON output is
    /// never truncated.
    #[arg(long = "max-columns")]
    pub max_columns: Option<usize>,

    /// Print the count of matching lines per file (`path:count`, like
    /// `rg --count`) instead of the matches themselves. With `-o` it
    /// counts matches, not lines (rg parity). Scans the whole tree:
    /// `--limit`/`--offset` are ignored in this mode, `--max-count`
    /// still caps matches per file. Ignored when `-l` /
    /// `--files-without-match` is also given (rg lets the path mode win).
    #[arg(short = 'c', long, conflicts_with = "group")]
    pub count: bool,

    /// Number of threads for the parallel walk and per-file parallel
    /// search (like `rg -j/--threads`). Default: available parallelism,
    /// capped at 8. `-j 1` forces a single-threaded walk.
    #[arg(short = 'j', long, value_parser = clap::value_parser!(u64).range(1..=64))]
    pub threads: Option<u64>,

    /// Result ordering (like `rg --sort`): `path` (default) sorts rows by
    /// (path, line); `none` keeps walk order — text rows stream out as
    /// found (with a ` [streamed]` footer marker) and JSON hits stay in
    /// arrival order. `--group` always orders by file.
    #[arg(long, default_value = "path", value_parser = ["path", "none"])]
    pub sort: String,

    /// Print the 1-based byte column of the first match on each line
    /// (`path:line:column:text`, like `rg --column`). Byte-based, so a
    /// multibyte char before the match counts its full UTF-8 width.
    /// No column is printed for `-v` lines (rg parity: they have no match).
    #[arg(long)]
    pub column: bool,

    /// Print the 0-based byte offset of each matching line's start in its
    /// file (`path:line:offset:text`, like `rg --byte-offset`). With `-o`
    /// it is the match's own offset instead. Combines with `--column`
    /// as `path:line:column:offset:text`.
    #[arg(short = 'b', long = "byte-offset")]
    pub byte_offset: bool,

    /// List every file that would be searched, one per line (like
    /// `rg --files`), and exit — no pattern is needed or used. Honors
    /// `--hidden`, `--no-ignore`, `-g` and `--threads`. Paths are
    /// absolute unless `--compact` (rg prints relative paths; ffs prints
    /// absolute paths by default, like its `-l` mode). Sorted by path
    /// unless `--sort none`.
    #[arg(long, conflicts_with = "group", conflicts_with = "count")]
    pub files: bool,

    /// Print the resolved query plan to stderr (matcher, case mode,
    /// globs, threads, sort mode, bigram prefilter, …) and then search
    /// normally. Stdout stays machine-readable. Alias `--debug-query`.
    #[arg(long, visible_alias = "debug-query")]
    pub explain: bool,

    /// Stream one JSON object per match (NDJSON): each line is
    /// `{"type":"match","data":{...}}` followed by a final
    /// `{"type":"summary","data":{...}}` line. Rows arrive in walk order
    /// (like `rg --json`); `--sort` is ignored and `--format` is
    /// overridden. JSON output is never column-truncated.
    #[arg(long, conflicts_with = "group", conflicts_with = "count")]
    pub ndjson: bool,
}

impl Args {
    fn context_lines(&self) -> (usize, usize) {
        let before = if self.before_context > 0 {
            self.before_context
        } else {
            self.context
        };
        let after = if self.after_context > 0 {
            self.after_context
        } else {
            self.context
        };
        (before, after)
    }
}

/// One emitted display row before it's wrapped into a `GrepHit`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LineHit {
    line: u32,
    text: String,
    match_ranges: Vec<(u32, u32)>,
    /// 1-based byte column of the first match on this row; 0 when the row
    /// has no match (e.g. `-v` lines, which rg also prints without a column).
    column: u32,
    /// Byte offset of the row's line start in the file; with `-o` the
    /// match's own offset instead (rg `--byte-offset` parity).
    byte_offset: u64,
}

/// Truncate a display line to `max` columns (chars) for `--max-columns`,
/// appending `…`. Match ranges past the cut are dropped, ranges straddling
/// it are clamped. Returns the input unchanged when `max` is `None`/0 or
/// the line already fits. Text-only: JSON output never goes through here.
/// Flush stdout (LineWriter may hold NUL-terminated output) then exit 1
/// for `--exit-no-match`. `process::exit` skips normal stdout flushing.
fn exit_no_match_code() -> ! {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    std::process::exit(1);
}

fn truncate_display(
    text: &str,
    ranges: &[(u32, u32)],
    max: Option<usize>,
) -> (String, Vec<(u32, u32)>) {
    let Some(max) = max.filter(|&m| m > 0) else {
        return (text.to_string(), ranges.to_vec());
    };
    if text.chars().count() <= max {
        return (text.to_string(), ranges.to_vec());
    }
    let cut: String = text.chars().take(max).collect();
    let cut_len = cut.len() as u32;
    let kept: Vec<(u32, u32)> = ranges
        .iter()
        .filter(|(s, _)| *s < cut_len)
        .map(|(s, e)| (*s, (*e).min(cut_len)))
        .collect();
    (format!("{cut}…"), kept)
}

/// Render one hit as compact `path:line: text` rows (or a bare path row
/// for `-l`). Shared by the buffered renderer and the streaming writer so
/// both modes emit identical rows.
fn render_hit_compact(h: &GrepHit, null_sep: bool, max_columns: Option<usize>) -> String {
    let mut out = String::new();
    if h.line == 0 {
        out.push_str(&h.path);
        out.push(if null_sep { '\0' } else { '\n' });
    } else {
        let (text, _) = truncate_display(&h.text, &h.match_ranges, max_columns);
        out.push_str(&h.path);
        out.push(':');
        out.push_str(&h.line.to_string());
        if let Some(c) = h.column {
            out.push(':');
            out.push_str(&c.to_string());
        }
        if let Some(o) = h.byte_offset {
            out.push(':');
            out.push_str(&o.to_string());
        }
        out.push_str(": ");
        out.push_str(&text);
        out.push('\n');
    }
    out
}

/// Shared `path:line[:column][:offset]` prefix for the verbose renderer.
fn line_prefix(h: &GrepHit) -> String {
    let path_spec = super::render::path_spec();
    let line_spec = super::render::line_spec();
    let mut out = super::render::colorize(&h.path, &path_spec);
    out.push(':');
    out.push_str(&super::render::colorize(&h.line.to_string(), &line_spec));
    if let Some(c) = h.column {
        out.push(':');
        out.push_str(&super::render::colorize(&c.to_string(), &line_spec));
    }
    if let Some(o) = h.byte_offset {
        out.push(':');
        out.push_str(&super::render::colorize(&o.to_string(), &line_spec));
    }
    out
}

/// Render one hit as verbose rows (context lines + match row + `--`
/// separator). Shared by the buffered renderer and the streaming writer.
fn render_hit_verbose(h: &GrepHit, null_sep: bool, max_columns: Option<usize>) -> String {
    let mut out = String::new();
    let path_spec = super::render::path_spec();
    if h.line == 0 {
        out.push_str(&super::render::colorize(&h.path, &path_spec));
        out.push(if null_sep { '\0' } else { '\n' });
        return out;
    }
    for c in &h.context_before {
        let (c, _) = truncate_display(c, &[], max_columns);
        out.push_str(&super::render::colorize(&h.path, &path_spec));
        out.push('-');
        out.push_str(&c);
        out.push('\n');
    }
    let (text, ranges) = truncate_display(&h.text, &h.match_ranges, max_columns);
    out.push_str(&line_prefix(h));
    out.push_str(": ");
    out.push_str(&super::render::colorize_matches(&text, &ranges));
    out.push('\n');
    for c in &h.context_after {
        let (c, _) = truncate_display(c, &[], max_columns);
        out.push_str(&super::render::colorize(&h.path, &path_spec));
        out.push('-');
        out.push_str(&c);
        out.push('\n');
    }
    if !h.context_before.is_empty() || !h.context_after.is_empty() {
        out.push_str("--\n");
    }
    out
}

#[derive(Debug, Serialize)]
struct GrepHit {
    path: String,
    line: u32,
    text: String,
    /// Byte ranges `[start, end)` of each match within `text`, for terminal
    /// highlighting. Omitted from JSON when empty (e.g. `-l` mode).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    match_ranges: Vec<(u32, u32)>,
    /// 1-based byte column of the first match on this row (`--column`).
    /// Omitted unless the flag was passed (and never set for `-v` rows,
    /// which have no match).
    #[serde(skip_serializing_if = "Option::is_none")]
    column: Option<u32>,
    /// Byte offset of the line's start in the file (`--byte-offset`; with
    /// `-o` the match's own offset). Omitted unless the flag was passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    byte_offset: Option<u64>,
    /// Lines immediately before `line`, in file order. Only populated when
    /// `-B`/`-C` was requested.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    context_before: Vec<String>,
    /// Lines immediately after `line`, in file order. Only populated when
    /// `-A`/`-C` was requested.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    context_after: Vec<String>,
}

#[derive(Debug, Serialize)]
struct GrepResult {
    needle: String,
    hits: Vec<GrepHit>,
    total_files_searched: usize,
    /// "literal" or "regex" — whichever matcher actually ran.
    mode: &'static str,
    /// Matches skipped before this page (`--offset`).
    offset: usize,
    /// True when at least one more match exists beyond this page. Because
    /// the walk stops scanning as soon as `offset + limit` matches are
    /// found (to keep large repos fast), `total_matches_at_least` is exact
    /// only when `truncated` is false — otherwise it's a lower bound.
    truncated: bool,
    /// Number of matches found up to the `offset + limit` cutoff. Exact
    /// total when `truncated` is false; a lower bound otherwise.
    total_matches_at_least: usize,
    schema: &'static str,
}

/// One file's entry in a `--count` result: matching lines (or matches
/// with `-o`) found in that file.
#[derive(Debug, Serialize)]
struct GrepCount {
    path: String,
    count: usize,
}

/// `--count` payload: per-file counts instead of match rows. The scan
/// runs to the end, so `total_matches` is exact here.
#[derive(Debug, Serialize)]
struct GrepCountResult {
    needle: String,
    counts: Vec<GrepCount>,
    total_files_searched: usize,
    total_matches: usize,
    mode: &'static str,
    schema: &'static str,
}

/// `--files` payload: the searchable file list.
#[derive(Debug, Serialize)]
struct FilesResult {
    files: Vec<String>,
    total_files: usize,
    schema: &'static str,
}

/// Include/exclude glob filter from `-g` patterns (rg semantics):
/// `!`-prefixed patterns are excludes, the rest are includes. A file passes
/// when it matches no exclude AND (there are no includes OR it matches an
/// include). Matching is against the path relative to the search root, with
/// a basename fallback so `-g '*.rs'` matches at any depth.
struct GlobFilter {
    includes: globset::GlobSet,
    excludes: globset::GlobSet,
    has_includes: bool,
    has_excludes: bool,
}

fn build_glob_filter(patterns: &[String]) -> Result<Option<GlobFilter>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut inc = globset::GlobSetBuilder::new();
    let mut exc = globset::GlobSetBuilder::new();
    let mut has_includes = false;
    let mut has_excludes = false;
    for p in patterns {
        let (neg, pat) = match p.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, p.as_str()),
        };
        let mut gb = globset::GlobBuilder::new(pat);
        gb.literal_separator(true);
        let g = gb
            .build()
            .map_err(|e| anyhow::anyhow!("invalid glob {p:?}: {e}"))?;
        if neg {
            exc.add(g);
            has_excludes = true;
        } else {
            inc.add(g);
            has_includes = true;
        }
    }
    Ok(Some(GlobFilter {
        includes: inc
            .build()
            .map_err(|e| anyhow::anyhow!("glob set build failed: {e}"))?,
        excludes: exc
            .build()
            .map_err(|e| anyhow::anyhow!("glob set build failed: {e}"))?,
        has_includes,
        has_excludes,
    }))
}

impl GlobFilter {
    fn matches(&self, root: &Path, path: &Path) -> bool {
        let rel = path.strip_prefix(root).unwrap_or(path);
        let file_name = path.file_name().map(Path::new);
        let hit = |set: &globset::GlobSet| {
            set.is_match(rel) || file_name.is_some_and(|f| set.is_match(f)) || set.is_match(path)
        };
        if self.has_excludes && hit(&self.excludes) {
            return false;
        }
        if self.has_includes {
            return hit(&self.includes);
        }
        true
    }
}

/// Auto-detect: looks like a regex if it contains any of `.+*?^$[(|\` characters.
/// Mirrors the heuristic in `ffs::grep::has_regex_metacharacters` so CLI and MCP
/// agree on what a "literal" query looks like.
fn looks_like_regex(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '.' | '+' | '*' | '?' | '^' | '$' | '[' | '(' | '|' | '\\'
        )
    })
}

#[derive(Clone)]
enum Matcher {
    Literal {
        needle: Vec<u8>,
        case_insensitive: bool,
        /// Enforce whole-word matches; the hot `find_iter` checks this inline
        /// per candidate instead of routing every literal through the regex
        /// engine. `word_unicode` selects the word-char definition.
        whole_word: bool,
        word_unicode: bool,
    },
    Regex(regex::bytes::Regex),
}

impl Matcher {
    fn build(needle: &str, args: &Args) -> Result<(Self, &'static str)> {
        // Smart case: -s forces sensitive, -i forces insensitive; otherwise
        // a pattern with any uppercase => sensitive (rg --smart-case).
        let smart_case_sensitive = if args.ignore_case {
            false
        } else {
            args.case_sensitive || needle.chars().any(|c| c.is_uppercase())
        };

        // The literal matcher folds ASCII only, so a case-insensitive `café`
        // never matches `CAFÉ`. Any non-ASCII needle in case-insensitive mode
        // goes through the regex engine, whose folding is Unicode-aware. This
        // is keyed purely on the bytes being non-ASCII — gating it on the
        // "looks like a regex" heuristic left `café(x)` on the ASCII-only
        // path, where it silently matched nothing.
        let needs_unicode_fold = !smart_case_sensitive && !needle.is_ascii();

        // Does the needle carry regex semantics? `-F` says never. Otherwise
        // `-r` forces it, and an unforced pattern counts as a regex when it
        // has metacharacters *and those metacharacters actually form a valid
        // regex*. That second half is what separates `foo.*bar` (regex) from
        // `café(x)` (looks like one, but the unbalanced paren never compiles —
        // the user meant literal text, so treat it as literal).
        let needle_is_regex = if args.fixed_strings {
            false
        } else if args.regex {
            true
        } else {
            // Auto-detect: a pattern with regex metacharacters that fails
            // to compile is treated as literal, but that must not be
            // silent — warn so a typo'd regex is not mistaken for no-match.
            if looks_like_regex(needle) && regex::Regex::new(needle).is_err() {
                eprintln!(
                    "warning: pattern {:?} looks like a regex but does not compile; searching literally (use -F to silence, -r to error)",
                    needle
                );
            }
            looks_like_regex(needle) && regex::Regex::new(needle).is_ok()
        };

        let use_regex = needle_is_regex || needs_unicode_fold;

        if use_regex {
            let build = |mut pattern: String| -> Result<regex::bytes::Regex, String> {
                if args.word_regexp {
                    pattern = format!(r"\b(?:{})\b", pattern);
                }
                regex::bytes::RegexBuilder::new(&pattern)
                    .case_insensitive(!smart_case_sensitive)
                    .multi_line(true)
                    .build()
                    .map_err(|e| e.to_string())
            };

            let re = if needle_is_regex {
                // The user asked for regex, or the pattern has plausible
                // metacharacters: use it verbatim and surface compile errors.
                build(needle.to_string())
                    .map_err(|e| anyhow::anyhow!("invalid regex {:?}: {e}", needle))?
            } else {
                build(regex::escape(needle))
                    .map_err(|e| anyhow::anyhow!("invalid pattern {:?}: {e}", needle))?
            };
            Ok((Matcher::Regex(re), "regex"))
        } else {
            let needle_bytes = if smart_case_sensitive {
                needle.as_bytes().to_vec()
            } else {
                needle.to_lowercase().into_bytes()
            };
            Ok((
                Matcher::Literal {
                    needle: needle_bytes,
                    case_insensitive: !smart_case_sensitive,
                    // `-w` on the literal path: checked inline per candidate
                    // (see `is_word_hit`), so the literal fast path keeps its
                    // SIMD scan instead of paying for a regex engine.
                    whole_word: args.word_regexp,
                    word_unicode: args.word_boundary != "ascii",
                },
                "literal",
            ))
        }
    }

    /// Returns a lazy iterator of `(start, end)` byte offsets for each match.
    /// No intermediate allocation: matches are produced on demand, so `-l`
    /// mode can stop after the first match without scanning the whole file.
    fn find_iter<'a>(
        &'a self,
        haystack: &'a [u8],
    ) -> Box<dyn Iterator<Item = (usize, usize)> + 'a> {
        match self {
            Matcher::Literal {
                needle,
                case_insensitive,
                whole_word,
                word_unicode,
            } => {
                let nlen = needle.len();
                let (whole_word, word_unicode) = (*whole_word, *word_unicode);
                if *case_insensitive {
                    // Case-insensitive ASCII: scan for (first, last) needle
                    // bytes via memchr2, then verify the interior with a fast
                    // case-folded compare. No lowercased copy, fully lazy.
                    let needle = needle.clone();
                    Box::new(
                        CaseInsensitiveLiteralIter {
                            haystack,
                            needle,
                            pos: 0,
                        }
                        .filter(move |(s, e)| {
                            !whole_word || is_word_hit(haystack, *s, *e, word_unicode)
                        }),
                    )
                } else {
                    // Case-sensitive literal: stream via memmem lazily (no
                    // intermediate position Vec).
                    Box::new(
                        memmem::find_iter(haystack, needle)
                            .map(move |p| (p, p + nlen))
                            .filter(move |(s, e)| {
                                !whole_word || is_word_hit(haystack, *s, *e, word_unicode)
                            }),
                    )
                }
            }
            Matcher::Regex(re) => Box::new(re.find_iter(haystack).map(|m| (m.start(), m.end()))),
        }
    }

    /// Returns true if `haystack` contains at least one match. Used by
    /// files-with-matches mode: short-circuits at the first hit.
    fn is_match(&self, haystack: &[u8]) -> bool {
        match self {
            Matcher::Literal {
                needle,
                case_insensitive,
                whole_word,
                word_unicode,
            } => {
                if *case_insensitive {
                    CaseInsensitiveLiteralIter {
                        haystack,
                        needle: needle.clone(),
                        pos: 0,
                    }
                    .any(|(s, e)| !whole_word || is_word_hit(haystack, s, e, *word_unicode))
                } else {
                    match (needle.is_empty(), whole_word) {
                        (true, _) => true,
                        (false, false) => memmem::find(haystack, needle).is_some(),
                        (false, true) => memmem::find_iter(haystack, needle)
                            .any(|p| is_word_hit(haystack, p, p + needle.len(), *word_unicode)),
                    }
                }
            }
            Matcher::Regex(re) => re.is_match(haystack),
        }
    }
}

/// Byte before `start` is a word char (so `start` is NOT a left boundary), or
/// the byte after `end - 1` is a word char (NOT a right boundary).
#[inline]
fn is_word_hit(haystack: &[u8], start: usize, end: usize, unicode: bool) -> bool {
    // Empty needle at a position is a boundary hit by definition — treat as
    // matching; the callers that can produce it (`-o` on empty lines) already
    // handle display, and `memmem::find` callers special-case empties first.
    if start >= end {
        return true;
    }
    let left_ok = match start.checked_sub(1).and_then(|i| haystack.get(i)) {
        None => true, // start of buffer is a boundary
        Some(&b) => !is_word_byte(b, unicode),
    };
    if !left_ok {
        return false;
    }
    match haystack.get(end) {
        None => true, // end of buffer is a boundary
        Some(&b) => !is_word_byte(b, unicode),
    }
}

/// Word-char predicate for `-w` on the literal path. Both modes treat `_`
/// as a word char, exactly like the regex engine's `\b` (so `foo_bar` does
/// not contain a whole-word `foo`). `unicode` (default, like `rg -w`) also
/// treats any non-ASCII byte as a word char — in UTF-8 those are the leading
/// and continuation bytes of multibyte chars, so `café` counts as one word.
/// `ascii` restricts beyond-ASCII handling to ASCII letters/digits/`_`.
#[inline]
fn is_word_byte(b: u8, unicode: bool) -> bool {
    if b.is_ascii_alphanumeric() || b == b'_' {
        return true;
    }
    // Non-ASCII byte: part of a multibyte UTF-8 sequence (a "letter" for
    // boundary purposes) in unicode mode, a boundary in ASCII mode.
    unicode && !b.is_ascii()
}

/// Lazy case-insensitive ASCII literal iterator.
///
/// Finds candidate positions with `memchr2` on the needle's first byte
/// (both cases), then verifies the full needle with `eq_ignore_ascii_case`
/// (a real per-byte ASCII fold, not a `| 0x20` bit-trick — that trick
/// falsely equates any two non-letter bytes 0x20 apart, e.g. `'0'`/DLE).
/// Zero allocation.
struct CaseInsensitiveLiteralIter<'a> {
    haystack: &'a [u8],
    needle: Vec<u8>,
    pos: usize,
}

impl Iterator for CaseInsensitiveLiteralIter<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<(usize, usize)> {
        if self.needle.is_empty() || self.haystack.len() < self.needle.len() {
            return None;
        }
        let first_lo = self.needle[0];
        let first_hi = first_lo.to_ascii_uppercase();
        let tail = &self.needle[1..];
        let max_pos = self.haystack.len() - self.needle.len();
        for pos in memchr::memchr2_iter(first_lo, first_hi, &self.haystack[self.pos..]) {
            let abs = self.pos + pos;
            if abs > max_pos {
                return None;
            }
            let candidate = &self.haystack[abs + 1..abs + self.needle.len()];
            if candidate.eq_ignore_ascii_case(tail) {
                self.pos = abs + 1;
                return Some((abs, abs + self.needle.len()));
            }
        }
        self.pos = self.haystack.len();
        None
    }
}

// Line numbers for matches arriving in ascending offset order.
//
// `Matcher::find_iter` yields matches in offset order (memmem, the
// case-insensitive iterator and the regex engine are all monotonic),
// so one forward memchr scan between consecutive matches counts every
// newline exactly once. No 8-bytes-per-line index (3.7M lines on a
// 200MB file is ~30MB) and no index build at all on no-match files.
// A match starting exactly on `\n` belongs to the next line, same as
// the old binary-search index.
struct LineTracker {
    base_line: u32,
    line: u32,
    line_start: usize,
    scanned_to: usize,
}

impl LineTracker {
    fn new(base_line: u32) -> Self {
        Self {
            base_line,
            line: base_line,
            line_start: 0,
            scanned_to: 0,
        }
    }

    // Map a byte offset to `(1-based line number, byte offset of line
    // start)` within `haystack`. Offsets must be non-decreasing; an
    // out-of-order offset (only zero-width regex matches can do this)
    // recounts from the start, which is rare but still correct.
    fn line_at(&mut self, haystack: &[u8], offset: usize) -> (u32, usize) {
        if offset + 1 < self.scanned_to {
            *self = Self::new(self.base_line);
        }
        let end = (offset + 1).min(haystack.len());
        let mut last_nl = None;
        let mut count = 0u32;
        for pos in memchr::memchr_iter(b'\n', &haystack[self.scanned_to..end]) {
            count += 1;
            last_nl = Some(self.scanned_to + pos);
        }
        self.line += count;
        if let Some(p) = last_nl {
            self.line_start = p + 1;
        }
        self.scanned_to = end;
        (self.line, self.line_start)
    }
}

// Bytes of the line starting at `line_start` (up to the next newline
// or EOF). One SIMD scan per call — call once per distinct line.
fn line_slice(haystack: &[u8], line_start: usize) -> &[u8] {
    let line_end = memchr::memchr(b'\n', &haystack[line_start..])
        .map(|p| line_start + p)
        .unwrap_or(haystack.len());
    &haystack[line_start..line_end]
}

// Match range within a display row's text, mirroring the old BTreeMap
// merge exactly: a multiline match spans `(0, escaped span length)`;
// a normal match clamps to the row text length.
fn range_for(
    content: &[u8],
    text_len: u32,
    off: usize,
    end: usize,
    line_start: usize,
    multiline: bool,
) -> Option<(u32, u32)> {
    if multiline {
        let span = &content[off..end];
        let n = String::from_utf8_lossy(span).len() + memchr::memchr_iter(b'\n', span).count();
        if n == 0 {
            None
        } else {
            Some((0, n as u32))
        }
    } else {
        let s = off.saturating_sub(line_start);
        let e = end.saturating_sub(line_start);
        if e > s {
            Some((
                s.min(text_len as usize) as u32,
                e.min(text_len as usize) as u32,
            ))
        } else {
            None
        }
    }
}

// One display row per match line for a byte slice, in line order.
// `base_line` is the 1-based line number of `content[0]`; chunk
// callers pass the chunk's first line, so chunk results concatenate
// in order. Only call on line-aligned slices when the matcher cannot
// match across lines (see `parallel_search_ok`): a match never
// straddles a chunk boundary then.
fn collect_line_hits(
    content: &[u8],
    matcher: &Matcher,
    max_count: usize,
    only_matching: bool,
    invert_match: bool,
    base_line: u32,
    base_offset: usize,
) -> Vec<LineHit> {
    let mut line_hits: Vec<LineHit> = Vec::new();
    let mut tracker = LineTracker::new(base_line);
    if invert_match {
        // -v: every NON-matching line is a hit (rg semantics). Line-start
        // byte offsets come from the raw bytes (one memchr pass), not the
        // lossy display text, so they stay exact on non-UTF-8 content.
        let text = String::from_utf8_lossy(content);
        let mut line_starts = vec![0usize];
        for p in memchr::memchr_iter(b'\n', content) {
            line_starts.push(p + 1);
        }
        let line_start_at =
            |idx: usize| -> u64 { line_starts.get(idx).copied().unwrap_or(content.len()) as u64 };
        if !matcher.is_match(content) {
            for (idx, line_text) in text.lines().enumerate() {
                line_hits.push(LineHit {
                    line: base_line + idx as u32,
                    text: line_text.to_string(),
                    match_ranges: Vec::new(),
                    column: 0,
                    byte_offset: line_start_at(idx) + base_offset as u64,
                });
                if line_hits.len() >= max_count {
                    break;
                }
            }
        } else {
            // Matched lines arrive in order, so dedupe + a pointer walk
            // over the lines replaces the old HashSet of matched lines.
            let mut matched: Vec<u32> = Vec::new();
            for (off, _) in matcher.find_iter(content) {
                let (line, _) = tracker.line_at(content, off);
                if matched.last() != Some(&line) {
                    matched.push(line);
                }
            }
            let mut mi = 0usize;
            for (idx, line_text) in text.lines().enumerate() {
                let line = base_line + idx as u32;
                while mi < matched.len() && matched[mi] < line {
                    mi += 1;
                }
                if mi < matched.len() && matched[mi] == line {
                    mi += 1;
                    continue;
                }
                line_hits.push(LineHit {
                    line,
                    text: line_text.to_string(),
                    match_ranges: Vec::new(),
                    column: 0,
                    byte_offset: line_start_at(idx) + base_offset as u64,
                });
                if line_hits.len() >= max_count {
                    break;
                }
            }
        }
    } else if only_matching {
        // -o: one row per match, showing only the matched text.
        for (per_file, (off, end)) in matcher.find_iter(content).enumerate() {
            if per_file >= max_count {
                break;
            }
            let (line, line_start) = tracker.line_at(content, off);
            let snippet = &content[off.min(content.len())..end.min(content.len())];
            let text = String::from_utf8_lossy(snippet).replace('\n', "\\n");
            let range = if text.is_empty() {
                Vec::new()
            } else {
                vec![(0, text.len() as u32)]
            };
            line_hits.push(LineHit {
                line,
                text,
                match_ranges: range,
                column: (off.saturating_sub(line_start) + 1) as u32,
                byte_offset: (base_offset + off) as u64,
            });
        }
    } else {
        // Default: merge same-line matches into one row carrying all
        // their ranges. Lines are non-decreasing in match order, so a
        // linear merge replaces the old BTreeMap (one heap node per
        // distinct matched line). The first match on a line builds the
        // row text; later matches only add a range.
        for (per_file, (off, end)) in matcher.find_iter(content).enumerate() {
            if per_file >= max_count {
                break;
            }
            let (line, line_start) = tracker.line_at(content, off);
            let multiline = end > off
                && end <= content.len()
                && memchr::memchr(b'\n', &content[off..end]).is_some();
            if let Some(last) = line_hits.last_mut() {
                if last.line == line {
                    if let Some(r) = range_for(
                        content,
                        last.text.len() as u32,
                        off,
                        end,
                        line_start,
                        multiline,
                    ) {
                        last.match_ranges.push(r);
                    }
                    continue;
                }
            }
            let text = if multiline {
                String::from_utf8_lossy(&content[off..end]).replace('\n', "\\n")
            } else {
                let slice = line_slice(content, line_start);
                String::from_utf8_lossy(slice).into_owned()
            };
            let range = range_for(content, text.len() as u32, off, end, line_start, multiline);
            line_hits.push(LineHit {
                line,
                text,
                match_ranges: range.into_iter().collect(),
                // Column is the byte column of the first match on the line
                // (rg counts bytes, so a multibyte char counts its full
                // UTF-8 width); later matches on the same line keep it.
                // Saturating: a match starting exactly on `\n` (e.g. `$`)
                // is assigned to the next line, so off < line_start.
                column: (off.saturating_sub(line_start) + 1) as u32,
                byte_offset: (base_offset + line_start) as u64,
            });
        }
    }
    line_hits
}

// Split `content` into at most `n` line-aligned chunks: `(start, end,
// base_line)` with `base_line` the 1-based line number of `start`.
// Chunk boundaries are line starts, so a single-line match can never
// straddle chunks; base lines come from one memchr counting pass.
fn line_chunks(content: &[u8], n: usize) -> Vec<(usize, usize, u32)> {
    let len = content.len();
    if n <= 1 || len == 0 {
        return vec![(0, len, 1)];
    }
    let mut bounds = vec![0usize];
    for i in 1..n {
        let nominal = len * i / n;
        let start = match memchr::memchr(b'\n', &content[nominal..]) {
            Some(p) => nominal + p + 1,
            None => len,
        };
        if start > bounds[bounds.len() - 1] && start < len {
            bounds.push(start);
        }
    }
    bounds.push(len);
    let mut out = Vec::with_capacity(bounds.len() - 1);
    let mut line = 1u32;
    for (i, w) in bounds.windows(2).enumerate() {
        let (s, e) = (w[0], w[1]);
        out.push((s, e, line));
        if i + 1 < bounds.len() - 1 {
            line += memchr::memchr_iter(b'\n', &content[s..e]).count() as u32;
        }
    }
    out
}

// Files worth splitting across threads: 16 MiB. Below this the spawn
// cost dominates; above it the scan dominates.
const PARALLEL_MIN_BYTES: usize = 16 * 1024 * 1024;

// Whether one file may be searched in parallel chunks: literal needle
// without `\n` (so no match can straddle a line-aligned boundary), no
// whole-word filter (its boundary checks read past chunk edges),
// unlimited `max_count` (per-chunk caps would skew which matches
// survive), and more than one thread available. Regex stays serial: a
// regex can match across lines, so no finite overlap bounds it.
fn parallel_search_ok(content: &[u8], matcher: &Matcher, max_count: usize, threads: usize) -> bool {
    threads > 1
        && content.len() >= PARALLEL_MIN_BYTES
        && max_count == usize::MAX
        && matches!(matcher, Matcher::Literal { needle, whole_word: false, .. } if !needle.contains(&b'\n'))
}

// Parallel literal search for one large file: line-aligned chunks, one
// thread per chunk, results concatenated in chunk order. Context lines
// are still resolved after merging, from the full content.
fn search_content_parallel(
    content: &[u8],
    matcher: &Matcher,
    max_count: usize,
    only_matching: bool,
    invert_match: bool,
    threads: usize,
) -> Vec<LineHit> {
    let chunks = line_chunks(content, threads);
    if chunks.len() <= 1 {
        return collect_line_hits(
            content,
            matcher,
            max_count,
            only_matching,
            invert_match,
            1,
            0,
        );
    }
    std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(chunks.len());
        for (start, end, base_line) in chunks {
            handles.push(s.spawn(move || {
                collect_line_hits(
                    &content[start..end],
                    matcher,
                    max_count,
                    only_matching,
                    invert_match,
                    base_line,
                    start,
                )
            }));
        }
        let mut out = Vec::new();
        for h in handles {
            out.extend(h.join().expect("search worker panicked"));
        }
        out
    })
}

/// Outcome of the receive phase: either the whole result set (walk
/// finished inside the deadline, or JSON/--group mode) for the caller to
/// sort and render as before, or a streamed result whose rows are already
/// on stdout and only the summary numbers remain.
enum Collected {
    Buffered {
        hits: Vec<GrepHit>,
        total_files: usize,
    },
    Streamed {
        total_matches_at_least: usize,
    },
    Ndjson {
        total_matches_at_least: usize,
    },
}

/// Options the receiver needs to render streamed rows and the footer.
struct CollectOpts {
    deadline: Duration,
    stream_text: bool,
    take: usize,
    offset: usize,
    limit: usize,
    compact: bool,
    null_sep: bool,
    max_columns: Option<usize>,
    path_only_mode: bool,
    limit_zero: bool,
    total_files_hint: usize,
}

/// Write one rendered row to the streaming writer, applying the same
/// colour gate as `emit` (ANSI only on a tty without NO_COLOR).
fn write_streamed_row(out: &mut std::io::BufWriter<std::io::StdoutLock>, row: &str, color: bool) {
    use std::io::Write;
    if color {
        let _ = out.write_all(row.as_bytes());
    } else {
        let _ = out.write_all(super::render::strip_ansi(row).as_bytes());
    }
}

/// Receive per-file hit batches from the walk thread. Text mode applies
/// the sort-or-stream deadline; JSON/--group drain everything because
/// their totals are part of the payload and rows cannot go out early.
/// True when a walker error means "could not read this entry"
/// (permission denied). Other walk errors (loops, bad globs) are not
/// unreadable directories and are not counted.
fn is_unreadable(err: &ignore::Error) -> bool {
    err.io_error()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
}

fn collect_hits(
    rx: mpsc::Receiver<Vec<GrepHit>>,
    opts: CollectOpts,
    file_counter: &AtomicUsize,
) -> Collected {
    let resolve_total = || {
        if opts.total_files_hint == usize::MAX {
            file_counter.load(Ordering::Relaxed)
        } else {
            opts.total_files_hint
        }
    };
    if !opts.stream_text {
        let mut hits = Vec::new();
        while let Ok(batch) = rx.recv() {
            hits.extend(batch);
        }
        return Collected::Buffered {
            hits,
            total_files: resolve_total(),
        };
    }

    let start = Instant::now();
    let mut hits: Vec<GrepHit> = Vec::new();
    let mut streaming = false;
    let mut seen: usize = 0;
    let mut skipped: usize = 0;
    let mut emitted: usize = 0;
    let mut seen_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Option<std::io::BufWriter<std::io::StdoutLock>> = None;
    let color = super::render::color_enabled();
    // Batches that arrived inside the deadline, held for the first streamed
    // batch when the deadline fires — dropping them would lose the first hits.
    let mut pending: Option<Vec<GrepHit>> = None;
    loop {
        let batch = if let Some(p) = pending.take() {
            Some(p)
        } else if streaming {
            rx.recv().ok()
        } else {
            match rx.recv_timeout(opts.deadline.saturating_sub(start.elapsed())) {
                Ok(batch) => Some(batch),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    streaming = true;
                    pending = Some(std::mem::take(&mut hits));
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            }
        };
        let Some(batch) = batch else { break };
        if !streaming {
            hits.extend(batch);
            continue;
        }
        // Streamed mode: rows go out in walk order as they arrive.
        let out = out.get_or_insert_with(|| std::io::BufWriter::new(std::io::stdout().lock()));
        for h in batch {
            if opts.path_only_mode {
                // Bare paths only, deduped; no footer may follow them.
                if h.line != 0 || !seen_paths.insert(h.path.clone()) {
                    continue;
                }
                seen += 1;
                if seen > opts.take {
                    continue;
                }
                if skipped < opts.offset {
                    skipped += 1;
                    continue;
                }
                if emitted >= opts.limit {
                    continue;
                }
                write_streamed_row(
                    out,
                    &render_hit_compact(&h, opts.null_sep, opts.max_columns),
                    color,
                );
                emitted += 1;
                continue;
            }
            seen += 1;
            if seen > opts.take {
                continue;
            }
            if skipped < opts.offset {
                skipped += 1;
                continue;
            }
            if emitted >= opts.limit {
                continue;
            }
            let row = if opts.compact {
                render_hit_compact(&h, opts.null_sep, opts.max_columns)
            } else {
                render_hit_verbose(&h, opts.null_sep, opts.max_columns)
            };
            write_streamed_row(out, &row, color);
            emitted += 1;
        }
        // Flush per batch so the first rows reach the pipe promptly.
        use std::io::Write;
        let _ = out.flush();
    }
    if !streaming {
        return Collected::Buffered {
            hits,
            total_files: resolve_total(),
        };
    }
    let total_files = resolve_total();
    let total_matches_at_least = seen.min(opts.take);
    let truncated = seen >= opts.take;
    if !opts.path_only_mode {
        // Footer identical to the buffered renderer, plus a marker saying
        // the rows above arrived in walk order, not sorted order.
        let mut footer = if emitted == 0 {
            if opts.limit_zero {
                "[--limit 0: no matches scanned]\n".to_string()
            } else if total_matches_at_least == 0 {
                format!("[no matches across {total_files} files]\n")
            } else {
                footer_at_least(total_matches_at_least, opts.offset, 0, true)
            }
        } else {
            let has_more = truncated || opts.offset + emitted < total_matches_at_least;
            footer_at_least(total_matches_at_least, opts.offset, emitted, has_more)
        };
        if !footer.is_empty() {
            if footer.ends_with('\n') {
                footer.truncate(footer.len() - 1);
                footer.push_str(" [streamed]\n");
            } else {
                footer.push_str(" [streamed]");
            }
            // The batch writer is already flushed above; write the footer
            // through it so ordering on the pipe stays correct.
            let mut out = out
                .take()
                .unwrap_or_else(|| std::io::BufWriter::new(std::io::stdout().lock()));
            use std::io::Write;
            let _ = out.write_all(footer.as_bytes());
            let _ = out.flush();
        }
    }
    Collected::Streamed {
        total_matches_at_least,
    }
}

/// Options for the NDJSON collector (subset of `CollectOpts`).
struct NdjsonOpts {
    take: usize,
    offset: usize,
    limit: usize,
    path_only_mode: bool,
    total_files_hint: usize,
}

/// NDJSON streaming (`--ndjson`): one `{"type":"match","data":{...}}`
/// line per hit as batches arrive — walk order, no sorting, no deadline
/// (like `rg --json`) — then a final `{"type":"summary",...}` line.
/// Returns `(total_matches_at_least, total_files)`; the caller only
/// needs the count for `--exit-no-match`.
fn collect_ndjson(
    rx: mpsc::Receiver<Vec<GrepHit>>,
    opts: NdjsonOpts,
    file_counter: &AtomicUsize,
    needle: &str,
    mode: &'static str,
) -> (usize, usize) {
    use std::io::Write;
    let total_files = if opts.total_files_hint == usize::MAX {
        file_counter.load(Ordering::Relaxed)
    } else {
        opts.total_files_hint
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut seen = 0usize;
    let mut skipped = 0usize;
    let mut emitted = 0usize;
    let mut seen_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    while let Ok(batch) = rx.recv() {
        for h in batch {
            if opts.path_only_mode {
                // Bare paths only, deduped (same rule as the text streamer).
                if h.line != 0 || !seen_paths.insert(h.path.clone()) {
                    continue;
                }
            }
            seen += 1;
            if seen > opts.take {
                continue;
            }
            if skipped < opts.offset {
                skipped += 1;
                continue;
            }
            if emitted >= opts.limit {
                continue;
            }
            // GrepHit serializes with its normal JSON fields (column /
            // byte_offset only when the flags were passed); JSON is never
            // colourised or column-truncated.
            let line = serde_json::to_string(&serde_json::json!({
                "type": "match",
                "data": h,
            }))
            .unwrap_or_default();
            let _ = out.write_all(line.as_bytes());
            let _ = out.write_all(b"\n");
            emitted += 1;
        }
        // Flush per batch so the first objects reach the pipe promptly.
        let _ = out.flush();
    }
    let total_matches_at_least = seen.min(opts.take);
    let truncated = seen >= opts.take;
    let summary = serde_json::to_string(&serde_json::json!({
        "type": "summary",
        "data": {
            "needle": needle,
            "mode": mode,
            "total_matches": total_matches_at_least,
            "total_files_searched": total_files,
            "truncated": truncated,
        },
    }))
    .unwrap_or_default();
    let _ = out.write_all(summary.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
    (total_matches_at_least, total_files)
}

/// `--files`: list every file that would be searched, one per line, and
/// exit. Honors `--hidden`, `--no-ignore`, `-g` and `--threads`. Paths
/// are absolute unless `--compact` (then relative to the root), sorted by
/// path unless `--sort none`. JSON emits the file list as one object.
fn list_files(args: &Args, root: &Path, format: OutputFormat) -> Result<()> {
    let globs = build_glob_filter(&args.globs)?;
    let threads = args.threads.map(|t| t as usize).unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .min(8)
    });
    let compact_root = args
        .compact
        .then(|| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));
    let root_buf = root.to_path_buf();
    let out: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let walker = {
        let mut b = ignore::WalkBuilder::new(root);
        b.hidden(!args.hidden)
            .git_ignore(!args.no_ignore)
            .git_exclude(!args.no_ignore)
            .git_global(!args.no_ignore)
            .ignore(!args.no_ignore)
            .follow_links(false)
            .threads(threads);
        b.build_parallel()
    };
    walker.run(|| {
        let out = &out;
        let globs = &globs;
        let root_buf = &root_buf;
        Box::new(move |entry| {
            let Ok(e) = entry else {
                return ignore::WalkState::Continue;
            };
            if !e.file_type().is_some_and(|t| t.is_file()) {
                return ignore::WalkState::Continue;
            }
            let path = e.into_path();
            if let Some(gf) = globs {
                if !gf.matches(root_buf, &path) {
                    return ignore::WalkState::Continue;
                }
            }
            if let Ok(mut guard) = out.lock() {
                guard.push(path);
            }
            ignore::WalkState::Continue
        })
    });
    let mut files: Vec<String> = out
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .map(|p| match &compact_root {
            Some(r) => {
                let abs = p.canonicalize().unwrap_or_else(|_| p.clone());
                abs.strip_prefix(r)
                    .map(|rel| rel.to_path_buf())
                    .unwrap_or_else(|_| p.clone())
                    .to_string_lossy()
                    .into_owned()
            }
            None => p.to_string_lossy().into_owned(),
        })
        .collect();
    if args.sort != "none" {
        files.sort();
    }
    let payload = FilesResult {
        total_files: files.len(),
        files,
        schema: "v1",
    };
    let null_sep = args.null;
    super::emit(format, &payload, |p| {
        let mut out = String::new();
        for f in &p.files {
            out.push_str(f);
            out.push(if null_sep { '\0' } else { '\n' });
        }
        out
    })
}

pub fn run(args: Args, root: &Path, format: OutputFormat) -> Result<()> {
    // `--files` lists searchable files and never searches: no pattern is
    // needed, and every search flag except the walk filters is ignored.
    if args.files {
        return list_files(&args, root, format);
    }
    let needle = match args.needle.as_deref() {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => {
            return Err(anyhow::anyhow!(
                "ffs grep: needle is empty; pass a non-empty pattern"
            ));
        }
    };
    let (matcher, mode) = Matcher::build(&needle, &args)?;

    // Bigram prefilter: only safe (and helpful) for literal patterns.
    // We try to load the persisted index; on miss we just scan everything.
    // `needle_bytes` is the case-folded literal we search for.
    let needle_bytes: &[u8] = match &matcher {
        Matcher::Literal { needle, .. } => needle.as_slice(),
        _ => &[],
    };
    let bigram = match &matcher {
        Matcher::Literal { needle, .. } if needle.len() >= 2 => {
            crate::cache::CacheDir::at(root).load_bigram_index(root)
        }
        _ => None,
    };

    // Bigram prefilter → a set of candidate paths; the search still walks the
    // whole tree ONCE (rg-style fused walk+search) and skips non-candidates via
    // O(1) membership. No prefilter → search every file in the walk. This keeps
    // a single parallel walk regardless of how scattered the candidates are.
    //
    // Correctness: a file may be skipped ONLY when it is both (a) not in the
    // candidate set AND (b) provably current (its (mtime, size) still matches
    // what the index recorded). Files added or edited since indexing are
    // force-scanned even if not candidates, so the prefilter never false-
    // negatives. We therefore carry (candidates, index) — the index only to
    // answer "is this file current?".
    type BigramOrdinals<'a> = std::collections::HashMap<&'a Path, usize>;
    let (candidate_paths, bigram_idx, bigram_ordinals): (
        Option<std::collections::HashSet<PathBuf>>,
        Option<&crate::bigram::GrepBigram>,
        Option<BigramOrdinals>,
    ) = match &bigram {
        Some(idx) => (
            idx.filter(needle_bytes)
                .map(|paths| paths.into_iter().map(PathBuf::from).collect()),
            Some(idx),
            Some(idx.ordinal_map()),
        ),
        None => (None, None, None),
    };
    // NOTE: we deliberately do NOT short-circuit when the candidate set is
    // empty. Files added since indexing are force-scanned by the walk (they
    // aren't in the index, so `is_current` is false), and such a file could
    // contain the needle even though no indexed file's bigrams matched. A
    // short-circuit here would be a false negative.
    // `total_files` (the bug-18 denominator) is the whole workspace. From the
    // bigram cache when present (no walk needed). When there's no cache we
    // count files during the fused search walk via `file_counter`, so we never
    // walk the tree twice.
    let total_files: usize = bigram.as_ref().map_or(usize::MAX, |idx| idx.file_count());
    let limit = args.limit;
    let offset = args.offset;
    // `--count` scans the whole tree for exact per-file counts (rg parity):
    // no `take` cutoff, and `--limit`/`--offset` are ignored in this mode.
    // `-l`/`--files-without-match` win over `--count` (rg behaviour).
    let count_mode = args.count && !args.files_with_matches && !args.files_without_match;
    // The walk stops as soon as `take` matches are found rather than `limit`,
    // so a page past the first one (`--offset`) doesn't force a full re-scan
    // of everything before it — we just scan a little further and slice.
    let take = if count_mode {
        usize::MAX
    } else {
        offset.saturating_add(limit)
    };
    // `--limit 0` (with no offset) scans nothing — the "[no matches]" message
    // would be a lie, so renderers get an explicit marker instead.
    let limit_zero = take == 0;
    let (before_context, after_context) = args.context_lines();
    // -m N is shorthand for --max-count N (rg semantics); explicit
    // --max-count wins when both are given.
    let max_count = match (args.max_count, args.max_count_per_file) {
        (0, None) => usize::MAX,
        (0, Some(m)) => m,
        (c, _) => c,
    };
    let invert_match = args.invert_match;
    let only_matching = args.only_matching;
    // Note: the `--word-boundary` flag is consumed inside `Matcher::build`
    // (stored on the `Literal` variant). There is deliberately no local here —
    // an earlier revision threaded it through the walker closure and left a
    // dead `let _ = word_unicode;` behind.
    let search_text = args.text;
    let files_without_match = args.files_without_match;
    let files_with_matches = args.files_with_matches;
    // Path-only modes (`-l`, `--files-without-match`) must emit bare paths —
    // a `[N-M of N]` footer or `[no matches]` line would be fed to xargs as
    // a bogus filename.
    let path_only_mode = files_with_matches || files_without_match;
    let null_sep = args.null;
    let max_columns = args.max_columns;
    let exit_no_match = args.exit_no_match;
    let compact = args.compact;
    let globs = build_glob_filter(&args.globs)?;
    // --compact renders paths relative to the search root (rg-style, token
    // efficient). Canonicalize once so `strip_prefix` works even when the
    // walker yields absolute paths and `--root` was passed as `.` or relative.
    let compact_root = compact.then(|| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));

    let hit_counter = AtomicUsize::new(0);
    let file_counter = AtomicUsize::new(0);
    // Walk errors on unreadable directories (N2): the walker yields them
    // as Err entries, which used to be silently dropped.
    let unreadable_dirs = AtomicUsize::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);

    // `-j` overrides the walker/per-file thread count (rg parity); default
    // is available parallelism capped at 8 to avoid IO thrash.
    let threads = args.threads.map(|t| t as usize).unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .min(8)
    });
    // `--sort none` keeps walk order: text rows stream out as found (the
    // deadline is forced to 0) and JSON/count hits skip the sort step.
    let sort_none = args.sort == "none";
    let ndjson = args.ndjson;

    // `--explain` prints the resolved query plan to stderr (stdout stays
    // machine-readable). The bigram candidate count is known by now.
    if args.explain {
        eprintln!(
            "query plan: needle={needle:?} mode={mode} case={} whole_word={} \
             globs={:?} hidden={} no_ignore={} root={} threads={threads} \
             sort={} limit={limit} offset={offset} max_count={} \
             bigram={} count={count_mode} ndjson={ndjson} format={format:?}",
            if args.ignore_case {
                "insensitive"
            } else if args.case_sensitive {
                "sensitive"
            } else {
                "smart-case"
            },
            args.word_regexp,
            args.globs,
            args.hidden,
            args.no_ignore,
            root.display(),
            args.sort,
            if max_count == usize::MAX {
                0
            } else {
                max_count
            },
            match &candidate_paths {
                Some(paths) => format!("loaded ({} candidate files)", paths.len()),
                None => "not loaded".to_string(),
            },
        );
    }

    // Bounded channel (fd: 2 x threads) between search workers and the
    // printer: workers block when the printer falls behind instead of
    // accumulating an unbounded hit Vec. The walk thread owns the sender,
    // so the channel closes exactly when the walk ends.
    let (hits_tx, hits_rx) = mpsc::sync_channel::<Vec<GrepHit>>(threads * 2);
    // Text output streams (sort-or-stream deadline); JSON, --group and
    // --count keep the buffered path because their totals are part of the
    // payload. NDJSON has its own streaming collector below.
    let stream_text = matches!(format, OutputFormat::Text) && !args.group && !count_mode && !ndjson;
    let deadline = if sort_none && stream_text {
        Duration::ZERO
    } else {
        stream_deadline()
    };

    // rg parity: --hidden disables the hidden-file filter, --no-ignore
    // disables gitignore/.ignore handling. `standard_filters(true)` is
    // equivalent to hidden=false + ignore=true + git-ignore=true, so expand
    // it explicitly to honor the flags.
    let walker = {
        let mut b = ignore::WalkBuilder::new(root);
        b.hidden(!args.hidden)
            .git_ignore(!args.no_ignore)
            .git_exclude(!args.no_ignore)
            .git_global(!args.no_ignore)
            .ignore(!args.no_ignore)
            .follow_links(false)
            .threads(threads);
        b.build_parallel()
    };
    // Run the walk on a scoped thread so the main thread can receive hits
    // and stream them; borrows of the search state live in this frame and
    // the scope guarantees they outlive the walk thread.
    let collected = std::thread::scope(|s| {
        let walk = s.spawn(|| {
            // Move the sender into the walk thread so the channel closes
            // exactly when the walk ends; a borrowed sender would outlive
            // the walk and `collect_hits` would block forever on `recv`.
            let hits_tx = hits_tx;
            walker.run(|| {
                let matcher = &matcher;
                let hits_tx = &hits_tx;
                let hit_counter = &hit_counter;
                let file_counter = &file_counter;
                let unreadable_dirs = &unreadable_dirs;
                let stop = &stop;
                let candidate_paths = &candidate_paths;
                let bigram_idx = &bigram_idx;
                let bigram_ordinals = &bigram_ordinals;
                let globs = &globs;
                let root = root.to_path_buf();
                let (take, max_count) = (take, max_count);
                let (before_context, after_context) = (before_context, after_context);
                let (invert_match, only_matching, search_text) =
                    (invert_match, only_matching, search_text);
                let (files_with_matches, files_without_match) =
                    (files_with_matches, files_without_match);
                let (show_column, show_byte_offset) = (args.column, args.byte_offset);
                let rel_of = |p: &Path| -> PathBuf {
                    match &compact_root {
                        Some(r) => {
                            let abs = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
                            abs.strip_prefix(r)
                                .map(|rel| rel.to_path_buf())
                                .unwrap_or_else(|_| p.to_path_buf())
                        }
                        None => p.to_path_buf(),
                    }
                };
                Box::new(move |entry| {
                    if stop.load(Ordering::Relaxed) {
                        return ignore::WalkState::Quit;
                    }
                    let e = match entry {
                        Ok(e) => e,
                        Err(err) => {
                            if is_unreadable(&err) {
                                unreadable_dirs.fetch_add(1, Ordering::Relaxed);
                            }
                            return ignore::WalkState::Continue;
                        }
                    };
                    if !e.file_type().is_some_and(|t| t.is_file()) {
                        return ignore::WalkState::Continue;
                    }
                    // Count every file we visit (only used when there's no cache, to
                    // derive the bug-18 denominator without a second walk).
                    file_counter.fetch_add(1, Ordering::Relaxed);
                    // Grab metadata from the DirEntry *before* consuming it via
                    // into_path() — on Windows this is served from the walker's
                    // cached FindNextFile attributes, not a fresh stat, so the
                    // bigram freshness check and the streaming-size decision below
                    // cost no extra syscall. Only fetched when actually needed.
                    let entry_metadata =
                        if candidate_paths.is_some() || files_with_matches || files_without_match {
                            e.metadata().ok()
                        } else {
                            None
                        };
                    let path = e.into_path();
                    // -g include/exclude filter (rg semantics) before any I/O.
                    if let Some(gf) = globs {
                        if !gf.matches(&root, &path) {
                            return ignore::WalkState::Continue;
                        }
                    }
                    // Bigram prefilter: skip a file only when it is (a) not a
                    // candidate AND (b) provably unchanged since indexing. A file
                    // added or edited since indexing (even in place) may contain the
                    // needle, so it is force-scanned — this is what keeps the prefilter
                    // free of false negatives.
                    if let Some(cands) = candidate_paths {
                        let current = match (bigram_idx, bigram_ordinals, &entry_metadata) {
                            (Some(idx), Some(ord), Some(meta)) => {
                                idx.is_current_with_metadata(&path, ord, meta)
                            }
                            (Some(idx), Some(ord), None) => idx.is_current_at(&path, ord),
                            _ => false,
                        };
                        if !cands.contains(&path) && current {
                            return ignore::WalkState::Continue;
                        }
                    }

                    // files-with-matches / files-without-match: only need IF it
                    // matches. For a literal needle on a large file, stream chunks
                    // instead of loading the whole thing into RAM just to answer a
                    // yes/no question (matters for multi-GB logs/dumps).
                    if files_with_matches || files_without_match {
                        let is_large = entry_metadata
                            .as_ref()
                            .is_some_and(|m| m.len() >= STREAM_THRESHOLD);
                        let matched = match (is_large, matcher) {
                            (
                                true,
                                Matcher::Literal {
                                    needle,
                                    case_insensitive,
                                    whole_word,
                                    ..
                                },
                            ) => {
                                // Large-file streaming answers only the "does the raw
                                // needle occur?" question. A `-w` query additionally
                                // requires boundary checks, which need full-line
                                // context around each candidate — not something the
                                // chunk scanner can decide. Fall through to the exact
                                // path whenever `-w` is on.
                                if *whole_word {
                                    let Ok(Some(content)) = read_for_search(&path, search_text)
                                    else {
                                        return ignore::WalkState::Continue;
                                    };
                                    matcher.is_match(&content)
                                } else {
                                    match stream_match_literal(
                                        &path,
                                        needle,
                                        *case_insensitive,
                                        search_text,
                                    ) {
                                        Some(m) => m,
                                        None => return ignore::WalkState::Continue, // binary or unreadable
                                    }
                                }
                            }
                            _ => {
                                // Probe first: binaries (the bulk of a --no-ignore
                                // build-output tree) and small files are fully decided
                                // from the leading chunk, so only genuinely large text
                                // files pay the second, full read.
                                match read_prefix(&path, search_text) {
                                    Ok(None) => return ignore::WalkState::Continue, // binary/unreadable
                                    Ok(Some((prefix, true))) => matcher.is_match(&prefix),
                                    Ok(Some(_)) | Err(_) => {
                                        let Ok(Some(content)) = read_for_search(&path, search_text)
                                        else {
                                            return ignore::WalkState::Continue;
                                        };
                                        matcher.is_match(&content)
                                    }
                                }
                            }
                        };
                        let emit = if files_without_match {
                            !matched
                        } else {
                            matched
                        };
                        // --compact renders the -l path rows relative to the root too.
                        let disp_path = rel_of(&path);
                        if invert_match {
                            // -v inverts the -l/--files-without-match sense too.
                            let emit = !emit;
                            if emit {
                                push_path_hit(&disp_path, hits_tx, hit_counter, stop, take);
                            }
                        } else if emit {
                            push_path_hit(&disp_path, hits_tx, hit_counter, stop, take);
                        }
                        return ignore::WalkState::Continue;
                    }

                    // Content mode (not -l/--files-without-match): needs the full
                    // buffer to resolve line numbers and context, so the file is
                    // read whole (its hits still stream out per file).
                    // Binary rejection still happens inside `read_for_search`, so a
                    // --no-ignore tree doesn't pay for binary content here either.
                    let Ok(Some(content)) = read_for_search(&path, search_text) else {
                        return ignore::WalkState::Continue;
                    };

                    let bytes: &[u8] = &content;
                    // `line_hits` holds one entry per emitted display row: normally
                    // one row per line (matches merged), but `-o` needs one row per
                    // *match* even when several land on the same line. Large files
                    // with a literal needle are split across threads; anything
                    // else takes the serial path over the same helper.
                    let line_hits = if parallel_search_ok(bytes, matcher, max_count, threads) {
                        search_content_parallel(
                            bytes,
                            matcher,
                            max_count,
                            only_matching,
                            invert_match,
                            threads,
                        )
                    } else {
                        collect_line_hits(
                            bytes,
                            matcher,
                            max_count,
                            only_matching,
                            invert_match,
                            1,
                            0,
                        )
                    };

                    if line_hits.is_empty() {
                        return ignore::WalkState::Continue;
                    }

                    // Only split into a line vec when context was actually requested —
                    // it's an extra pass over the file that most callers don't need.
                    let file_lines: Vec<&str> = if before_context > 0 || after_context > 0 {
                        std::str::from_utf8(&content)
                            .map(|s| s.lines().collect())
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let context_slice =
                        |line: u32, before: usize, after: usize| -> (Vec<String>, Vec<String>) {
                            if file_lines.is_empty() {
                                return (Vec::new(), Vec::new());
                            }
                            let idx = line.saturating_sub(1) as usize; // 0-based
                            let start = idx.saturating_sub(before);
                            let ctx_before = file_lines[start..idx]
                                .iter()
                                .map(|s| s.to_string())
                                .collect();
                            let end = (idx + 1 + after).min(file_lines.len());
                            let ctx_after = file_lines[(idx + 1).min(file_lines.len())..end]
                                .iter()
                                .map(|s| s.to_string())
                                .collect();
                            (ctx_before, ctx_after)
                        };

                    // --compact stores the display-relative path at hit time so the
                    // renderer needs no root; non-compact keeps absolute paths.
                    let disp_path = rel_of(&path).to_string_lossy().into_owned();
                    let local_hits: Vec<GrepHit> = line_hits
                        .into_iter()
                        .map(|h| {
                            let (context_before, context_after) =
                                context_slice(h.line, before_context, after_context);
                            GrepHit {
                                path: disp_path.clone(),
                                line: h.line,
                                text: h.text,
                                match_ranges: h.match_ranges,
                                // `-v` rows carry column 0 (no match) — rg
                                // prints them without a column.
                                column: (show_column && h.column > 0).then_some(h.column),
                                byte_offset: show_byte_offset.then_some(h.byte_offset),
                                context_before,
                                context_after,
                            }
                        })
                        .collect();

                    let prior = hit_counter.fetch_add(local_hits.len(), Ordering::Relaxed);
                    if prior >= take {
                        stop.store(true, Ordering::Relaxed);
                        return ignore::WalkState::Quit;
                    }

                    // A failed send means the receiver is gone; drop the batch.
                    // Overshoot past `take` is fine: the receiver truncates.
                    let _ = hits_tx.send(local_hits);
                    ignore::WalkState::Continue
                })
            })
        });
        let out = if ndjson {
            let (total_matches_at_least, _total_files) = collect_ndjson(
                hits_rx,
                NdjsonOpts {
                    take,
                    offset,
                    limit,
                    path_only_mode,
                    total_files_hint: total_files,
                },
                &file_counter,
                &needle,
                mode,
            );
            let _ = walk.join();
            Collected::Ndjson {
                total_matches_at_least,
            }
        } else {
            let out = collect_hits(
                hits_rx,
                CollectOpts {
                    deadline,
                    stream_text,
                    take,
                    offset,
                    limit,
                    compact,
                    null_sep,
                    max_columns,
                    path_only_mode,
                    limit_zero,
                    total_files_hint: total_files,
                },
                &file_counter,
            );
            let _ = walk.join();
            out
        };
        // Honesty note (N2): unreadable directories are skipped, not
        // searched — say so on stderr instead of silently reporting
        // "[no matches]". Exit code and stdout are unchanged.
        let skipped = unreadable_dirs.load(Ordering::Relaxed);
        if skipped > 0 {
            eprintln!(
                "warning: skipped {} unreadable {} (permission denied)",
                skipped,
                if skipped == 1 {
                    "directory"
                } else {
                    "directories"
                }
            );
        }
        out
    });

    let (mut hits, total_files) = match collected {
        Collected::Buffered { hits, total_files } => (hits, total_files),
        Collected::Streamed {
            total_matches_at_least,
        } => {
            if exit_no_match && total_matches_at_least == 0 {
                exit_no_match_code();
            }
            return Ok(());
        }
        Collected::Ndjson {
            total_matches_at_least,
        } => {
            if exit_no_match && total_matches_at_least == 0 {
                exit_no_match_code();
            }
            return Ok(());
        }
    };
    // `--sort none` keeps walk order (JSON/count); the default sorts rows
    // by (path, line) for deterministic output.
    if !sort_none {
        hits.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
    }
    // We stopped scanning at `take` (= offset + limit), so anything found up
    // to that cutoff is either the exact total (fewer than `take`) or a lower
    // bound on it (exactly `take`, meaning more may exist past the cutoff).
    hits.truncate(take);

    if args.files_with_matches {
        let mut paths: Vec<String> = hits.iter().map(|h| h.path.clone()).collect();
        paths.sort();
        paths.dedup();
        hits = paths
            .into_iter()
            .map(|p| GrepHit {
                path: p,
                line: 0,
                text: String::new(),
                match_ranges: Vec::new(),
                column: None,
                byte_offset: None,
                context_before: Vec::new(),
                context_after: Vec::new(),
            })
            .collect();
    }

    // `total_matches_at_least` / `truncated` describe what we know *before*
    // slicing off `--offset`: how many matches existed up to the `take`
    // cutoff. `truncated` is true when we hit that cutoff exactly, meaning
    // there may be more beyond it that we deliberately didn't scan for.
    let total_matches_at_least = hits.len();
    let truncated = hits.len() >= take;

    // `--count`: per-file counts (`path:count`). One count per emitted row
    // per file — matching lines by default, matches with `-o` (rg parity).
    // `--limit`/`--offset` are ignored (the scan already ran to the end);
    // paths are sorted unless `--sort none`.
    if count_mode {
        let total = total_matches_at_least;
        let mut counts: Vec<(String, usize)> = Vec::new();
        let mut index: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for h in &hits {
            match index.get(h.path.as_str()) {
                Some(&i) => counts[i].1 += 1,
                None => {
                    index.insert(h.path.as_str(), counts.len());
                    counts.push((h.path.clone(), 1));
                }
            }
        }
        if !sort_none {
            counts.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let payload = GrepCountResult {
            needle: needle.clone(),
            counts: counts
                .iter()
                .map(|(path, count)| GrepCount {
                    path: path.clone(),
                    count: *count,
                })
                .collect(),
            total_files_searched: total_files,
            total_matches: total,
            mode,
            schema: "v1",
        };
        let result = super::emit(format, &payload, |p| {
            let mut out = String::new();
            for c in &p.counts {
                out.push_str(&c.path);
                out.push(':');
                out.push_str(&c.count.to_string());
                out.push(if null_sep { '\0' } else { '\n' });
            }
            out
        });
        if exit_no_match && total == 0 {
            exit_no_match_code();
        }
        return result;
    }

    if offset > 0 {
        hits = if offset >= hits.len() {
            Vec::new()
        } else {
            hits.split_off(offset)
        };
    }

    // When --group is set, emit symbol-grouped output instead
    if args.group {
        let grouped = build_grouped_result(&needle, &hits, mode);
        let no_match = grouped.files.is_empty();
        let result = super::emit(format, &grouped, |p| {
            let mut out = String::new();
            if p.files.is_empty() {
                out.push_str(&format!("[no matches across {} files]\n", total_files));
                return out;
            }
            for f in &p.files {
                out.push_str(&format!(
                    "{} ({} matches, {} symbols)\n",
                    f.path, f.total_matches, f.total_symbols
                ));
                for g in &f.groups {
                    out.push_str(&format!(
                        "  {} {} @ L{}-L{}\n",
                        g.kind, g.name, g.start_line, g.end_line
                    ));
                    for m in &g.matches {
                        out.push_str(&format!("    - L{} {}\n", m.line, m.text));
                    }
                }
                out.push('\n');
            }
            out
        });
        if exit_no_match && no_match {
            exit_no_match_code();
        }
        return result;
    }

    let returned = hits.len();
    // --compact: rg-style `rel/path:line:text` rows, paths relative to the
    // search root for token efficiency. Context is dropped (it needs the
    // verbose renderer); the footer truncation signal is preserved.
    if compact {
        // Paths were already relativized at hit time (`rel_of`), so the
        // renderer just emits `rel:line:text` rows.
        let payload = GrepResult {
            needle: needle.clone(),
            hits,
            total_files_searched: total_files,
            mode,
            offset,
            truncated,
            total_matches_at_least,
            schema: "v1",
        };
        let result = super::emit(format, &payload, |p| {
            let mut out = String::new();
            for h in &p.hits {
                out.push_str(&render_hit_compact(h, null_sep, max_columns));
            }
            if path_only_mode {
                // Bare paths only — no footer, no "[no matches]" noise.
            } else if p.hits.is_empty() {
                if limit_zero {
                    out.push_str("[--limit 0: no matches scanned]\n");
                } else if p.total_matches_at_least == 0 {
                    out.push_str(&format!(
                        "[no matches across {} files]\n",
                        p.total_files_searched
                    ));
                } else {
                    // Page past the collected matches (--offset / --limit 0
                    // with offset): matches exist, this page is just empty.
                    out.push_str(&footer_at_least(
                        p.total_matches_at_least,
                        p.offset,
                        0,
                        true,
                    ));
                }
            } else {
                let has_more = p.truncated || p.offset + returned < p.total_matches_at_least;
                out.push_str(&footer_at_least(
                    p.total_matches_at_least,
                    p.offset,
                    returned,
                    has_more,
                ));
            }
            out
        });
        if exit_no_match && payload.total_matches_at_least == 0 {
            exit_no_match_code();
        }
        return result;
    }

    let payload = GrepResult {
        needle: needle.clone(),
        hits,
        total_files_searched: total_files,
        mode,
        offset,
        truncated,
        total_matches_at_least,
        schema: "v1",
    };
    let result = super::emit(format, &payload, |p| {
        let mut out = String::new();
        for h in &p.hits {
            out.push_str(&render_hit_verbose(h, null_sep, max_columns));
        }
        if path_only_mode {
            // Bare paths only — no footer, no "[no matches]" noise.
        } else if p.hits.is_empty() {
            if limit_zero {
                out.push_str("[--limit 0: no matches scanned]\n");
            } else if p.total_matches_at_least == 0 {
                out.push_str(&format!(
                    "[no matches across {} files]\n",
                    p.total_files_searched
                ));
            } else {
                out.push_str(&footer_at_least(
                    p.total_matches_at_least,
                    p.offset,
                    0,
                    true,
                ));
            }
        } else {
            let has_more = p.truncated || p.offset + returned < p.total_matches_at_least;
            out.push_str(&footer_at_least(
                p.total_matches_at_least,
                p.offset,
                returned,
                has_more,
            ));
        }
        out
    });
    if exit_no_match && payload.total_matches_at_least == 0 {
        exit_no_match_code();
    }
    result
}

/* ─── Grouped output (--group flag) ─── */

/// A match grouped by its enclosing symbol.
#[derive(Debug, Serialize)]
struct GroupedMatch {
    line: u32,
    text: String,
}

/// A symbol group containing matches.
#[derive(Debug, Serialize)]
struct MatchGroup {
    kind: String,
    name: String,
    start_line: u32,
    end_line: u32,
    matches: Vec<GroupedMatch>,
}

/// Matches in a single file, with symbol groups.
#[derive(Debug, Serialize)]
struct FileGroup {
    path: String,
    total_matches: usize,
    total_symbols: usize,
    groups: Vec<MatchGroup>,
}

/// Enriched grep result with symbol-grouped output.
#[derive(Debug, Serialize)]
struct GroupedGrepResult {
    needle: String,
    total_files: usize,
    total_matches: usize,
    mode: &'static str,
    files: Vec<FileGroup>,
    schema: &'static str,
}

fn build_grouped_result(needle: &str, hits: &[GrepHit], mode: &'static str) -> GroupedGrepResult {
    // Group hits by file
    let mut by_file: std::collections::BTreeMap<String, Vec<&GrepHit>> =
        std::collections::BTreeMap::new();
    for h in hits {
        by_file.entry(h.path.clone()).or_default().push(h);
    }

    let mut files: Vec<FileGroup> = Vec::new();
    for (path, file_hits) in &by_file {
        // Try to parse the file outline for symbol grouping
        let content = ffs_search::bom::read_file(path).ok();
        let entries = content
            .as_deref()
            .map(get_simple_outline)
            .unwrap_or_default();

        let mut groups: Vec<MatchGroup> = Vec::new();
        let mut unmatched: Vec<GroupedMatch> = Vec::new();

        for hit in file_hits {
            let line = hit.line as usize;
            // Find enclosing symbol
            let enclosing = entries
                .iter()
                .find(|e| e.start_line <= line && line <= e.end_line);
            if let Some(sym) = enclosing {
                // Check if we already have a group for this symbol (same symbol instance)
                if let Some(g) = groups.iter_mut().find(|g: &&mut MatchGroup| {
                    g.name == sym.name
                        && g.kind == sym.kind
                        && g.start_line == (sym.start_line as u32)
                        && g.end_line == (sym.end_line as u32)
                }) {
                    g.matches.push(GroupedMatch {
                        line: hit.line,
                        text: hit.text.clone(),
                    });
                } else {
                    groups.push(MatchGroup {
                        kind: sym.kind.clone(),
                        name: sym.name.clone(),
                        start_line: sym.start_line as u32,
                        end_line: sym.end_line as u32,
                        matches: vec![GroupedMatch {
                            line: hit.line,
                            text: hit.text.clone(),
                        }],
                    });
                }
            } else {
                unmatched.push(GroupedMatch {
                    line: hit.line,
                    text: hit.text.clone(),
                });
            }
        }

        // Put unmatched hits in a file-scope group
        if !unmatched.is_empty() {
            groups.push(MatchGroup {
                kind: "file".to_string(),
                name: "<file scope>".to_string(),
                start_line: 0,
                end_line: 0,
                matches: unmatched,
            });
        }

        files.push(FileGroup {
            path: path.clone(),
            total_matches: file_hits.len(),
            total_symbols: entries.len(),
            groups,
        });
    }

    GroupedGrepResult {
        needle: needle.to_string(),
        total_files: files.len(),
        total_matches: hits.len(),
        mode,
        files,
        schema: "v2_grouped",
    }
}

/// A simple structure item for grouping.
struct SymEntry {
    kind: String,
    name: String,
    start_line: usize,
    end_line: usize,
}

/// Get a simple outline from file content using regex-based parsing
/// (lightweight alternative to full tree-sitter outline).
fn get_simple_outline(text: &str) -> Vec<SymEntry> {
    let mut entries = Vec::new();
    let lines: Vec<&str> = text.lines().collect();

    // Detect language from shebang or common patterns
    let lang = if text.contains("fn ") && text.contains("struct ") && text.contains("impl ") {
        "rust"
    } else if text.contains("function ") || text.contains("const ") || text.contains("import ") {
        "typescript"
    } else {
        "generic"
    };

    for (i, line) in lines.iter().enumerate() {
        let line_num = i + 1;
        let trimmed = line.trim_start();

        match lang {
            "rust" => {
                // Functions: pub fn name(...
                if let Some(name) = parse_after_keyword(trimmed, "fn ") {
                    let end = find_block_end(&lines[i..], line_num);
                    entries.push(SymEntry {
                        kind: "function".into(),
                        name,
                        start_line: line_num,
                        end_line: end,
                    });
                }
                // Structs: struct Name { ...
                else if let Some(name) = parse_after_keyword(trimmed, "struct ") {
                    let end = find_block_end(&lines[i..], line_num);
                    entries.push(SymEntry {
                        kind: "struct".into(),
                        name,
                        start_line: line_num,
                        end_line: end,
                    });
                }
                // Enums: enum Name { ...
                else if let Some(name) = parse_after_keyword(trimmed, "enum ") {
                    let end = find_block_end(&lines[i..], line_num);
                    entries.push(SymEntry {
                        kind: "enum".into(),
                        name,
                        start_line: line_num,
                        end_line: end,
                    });
                }
                // Traits: trait Name { ...
                else if let Some(name) = parse_after_keyword(trimmed, "trait ") {
                    let end = find_block_end(&lines[i..], line_num);
                    entries.push(SymEntry {
                        kind: "trait".into(),
                        name,
                        start_line: line_num,
                        end_line: end,
                    });
                }
                // impl blocks
                else if let Some(name) = impl_name(trimmed) {
                    let end = find_block_end(&lines[i..], line_num);
                    entries.push(SymEntry {
                        kind: "impl".into(),
                        name,
                        start_line: line_num,
                        end_line: end,
                    });
                }
            }
            "typescript" => {
                if let Some(name) = parse_after_keyword(trimmed, "function ") {
                    let end = find_ts_block_end(&lines[i..], line_num);
                    entries.push(SymEntry {
                        kind: "function".into(),
                        name,
                        start_line: line_num,
                        end_line: end,
                    });
                } else if let Some(name) = parse_after_keyword(trimmed, "class ") {
                    let end = find_ts_block_end(&lines[i..], line_num);
                    entries.push(SymEntry {
                        kind: "class".into(),
                        name,
                        start_line: line_num,
                        end_line: end,
                    });
                } else if let Some(name) = parse_after_keyword(trimmed, "interface ") {
                    let end = find_ts_block_end(&lines[i..], line_num);
                    entries.push(SymEntry {
                        kind: "interface".into(),
                        name,
                        start_line: line_num,
                        end_line: end,
                    });
                }
            }
            "generic" => {
                // Generic function detection for any language
                for kw in &["fn ", "def ", "func ", "function "] {
                    if let Some(name) = parse_after_keyword(trimmed, kw) {
                        entries.push(SymEntry {
                            kind: "definition".into(),
                            name,
                            start_line: line_num,
                            end_line: line_num + 5,
                        });
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    // Merge overlapping entries
    entries.sort_by_key(|a| a.start_line);
    entries
}

fn parse_after_keyword(line: &str, kw: &str) -> Option<String> {
    if !line.starts_with(kw) {
        // Also check with pub/export prefix
        let pub_prefixes = ["pub ", "pub(crate) ", "pub(super) ", "export "];
        for prefix in &pub_prefixes {
            if line.starts_with(prefix) {
                let after_prefix = line.strip_prefix(prefix)?;
                if after_prefix.starts_with(kw) {
                    return parse_after_keyword(after_prefix, kw);
                }
            }
        }
        return None;
    }
    let rest = line.strip_prefix(kw)?;
    // Extract name (up to (, <, :, {, whitespace)
    let name = rest.split(['(', '<', ':', '{', ' ']).next()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Name for an `impl` header: the implementing type when present
/// (`impl<T> Trait for Type` → `Type`), else the bare/generic type.
fn impl_name(line: &str) -> Option<String> {
    let s = line.trim_start();
    let mut rest = s.strip_prefix("impl")?.trim_start();
    // Drop the impl's own generic parameters: `impl<T: Clone>`.
    if rest.starts_with('<') {
        let mut depth = 0usize;
        let mut end = None;
        for (i, c) in rest.char_indices() {
            match c {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i + c.len_utf8());
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = rest[end?..].trim_start();
    }
    if let Some(pos) = rest.find(" for ") {
        rest = rest[pos + 5..].trim_start();
    }
    let name = rest.split(['{', '<', ':', ' ']).next()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn find_block_end(lines: &[&str], start: usize) -> usize {
    let mut depth: i32 = 0;
    let mut first_brace = false;
    for (i, line) in lines.iter().enumerate() {
        let abs_line = start + i;
        for &b in line.as_bytes() {
            if b == b'{' {
                depth += 1;
                first_brace = true;
            } else if b == b'}' {
                depth -= 1;
            }
        }
        if first_brace && depth <= 0 {
            return abs_line;
        }
        // Bodyless declaration (`struct X;`, `fn f();`): end at this line
        // instead of swallowing the next block that happens to start with `{`.
        if !first_brace && line.trim_end().ends_with(';') {
            return abs_line;
        }
    }
    start + lines.len()
}

fn find_ts_block_end(lines: &[&str], start: usize) -> usize {
    find_block_end(lines, start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_regex_metachars() {
        assert!(looks_like_regex("foo.*bar"));
        assert!(looks_like_regex("^EXPORT"));
        assert!(looks_like_regex("a|b"));
        assert!(!looks_like_regex("EXPORT_SYMBOL_GPL"));
        assert!(!looks_like_regex("simple_word"));
    }

    // ── is_word_hit (-w on the literal path) ────────────────────────────
    // Line under test: `foo-bar foo_bar foo` (offsets 0..19).

    #[test]
    fn word_hit_rejects_hyphen_and_underscore_adjacent() {
        let h = b"foo-bar foo_bar foo";
        // `foo` at 0 is followed by `-` (boundary), preceded by start.
        assert!(is_word_hit(h, 0, 3, true));
        // `foo` at 8 is followed by `_` (word char) → reject.
        assert!(!is_word_hit(h, 8, 11, true));
        // `foo` at 16 is followed by end-of-buffer (boundary).
        assert!(is_word_hit(h, 16, 19, true));
    }

    #[test]
    fn word_hit_unicode_mode_treats_multibyte_as_word() {
        // `caf` inside `café` (bytes 0..2, next byte 0xC3 starts é):
        // right side is a word char → reject.
        let h = "café cafe".as_bytes();
        assert!(!is_word_hit(h, 0, 3, true));
        // Standalone `cafe` at 6..10, flanked by spaces → accept.
        assert!(is_word_hit(h, 6, 10, true));
        // `café` (bytes 0..5) in `caféx café` followed by `x` → reject;
        // standalone trailing `café` (bytes 7..12) → accept.
        let h2 = "caféx café".as_bytes();
        assert!(!is_word_hit(h2, 0, 5, true));
        assert!(is_word_hit(h2, 7, 12, true));
    }

    #[test]
    fn word_hit_ascii_mode_treats_non_ascii_as_boundary() {
        // Same `café cafe` line, ASCII mode: the 0xC3 byte after `caf` is a
        // boundary, so the prefix `caf` counts as a whole word.
        let h = "café cafe".as_bytes();
        assert!(is_word_hit(h, 0, 3, false));
        assert!(is_word_hit(h, 6, 10, false));
    }

    #[test]
    fn line_tracker_basic() {
        let h = b"first\nsecond\nthird\n";
        let mut t = LineTracker::new(1);
        assert_eq!(t.line_at(h, 0), (1, 0));
        assert_eq!(t.line_at(h, 1), (1, 0));
        // Match starting exactly on a newline belongs to the next line.
        assert_eq!(t.line_at(h, 5), (2, 6));
        assert_eq!(t.line_at(h, 6), (2, 6));
        assert_eq!(t.line_at(h, 13), (3, 13));
        // Empty match at EOF: last line.
        assert_eq!(t.line_at(h, 19), (4, 19));
        assert_eq!(line_slice(h, 6), b"second");
        assert_eq!(line_slice(h, 13), b"third");
    }

    #[test]
    fn line_tracker_same_offset_and_out_of_order() {
        let h = b"a\nb\nc\n";
        let mut t = LineTracker::new(1);
        assert_eq!(t.line_at(h, 2), (2, 2));
        // Same offset again: unchanged.
        assert_eq!(t.line_at(h, 2), (2, 2));
        // Out of order (zero-width regex match): recounts, still correct.
        assert_eq!(t.line_at(h, 0), (1, 0));
        assert_eq!(t.line_at(h, 4), (3, 4));
    }

    #[test]
    fn line_tracker_base_line() {
        // Chunk tracker: content starts at line 5 of the file.
        let h = b"chunk line\nnext line\n";
        let mut t = LineTracker::new(5);
        assert_eq!(t.line_at(h, 0), (5, 0));
        assert_eq!(t.line_at(h, 11), (6, 11));
    }

    #[test]
    fn line_chunks_partition_and_base_lines() {
        let mut data = Vec::new();
        for i in 0..100 {
            data.extend_from_slice(format!("line {i:03}\n").as_bytes());
        }
        let chunks = line_chunks(&data, 4);
        assert_eq!(chunks.len(), 4);
        // Chunks partition the file exactly, in order.
        let mut pos = 0usize;
        for (s, e, _) in &chunks {
            assert_eq!(*s, pos);
            pos = *e;
        }
        assert_eq!(pos, data.len());
        // Boundaries are line starts; base lines match the line count.
        let mut line = 1u32;
        for (s, e, base) in &chunks {
            assert_eq!(*base, line);
            assert!(data[*s..].starts_with(b"line "));
            line += memchr::memchr_iter(b'\n', &data[*s..*e]).count() as u32;
        }
        assert_eq!(line, 101);
    }

    #[test]
    fn line_chunks_small_input() {
        assert_eq!(line_chunks(b"a\nb\n", 4), vec![(0, 2, 1), (2, 4, 2)]);
        assert_eq!(line_chunks(b"abc", 4), vec![(0, 3, 1)]);
        assert_eq!(line_chunks(b"", 4), vec![(0, 0, 1)]);
    }

    #[test]
    fn parallel_search_ok_gates() {
        let big = vec![b'x'; 16 * 1024 * 1024];
        let literal = Matcher::Literal {
            needle: b"TODO".to_vec(),
            case_insensitive: false,
            whole_word: false,
            word_unicode: true,
        };
        assert!(parallel_search_ok(&big, &literal, usize::MAX, 4));
        assert!(!parallel_search_ok(&big, &literal, usize::MAX, 1));
        assert!(!parallel_search_ok(&big, &literal, 200, 4));
        assert!(!parallel_search_ok(b"small", &literal, usize::MAX, 4));
        let newline_needle = Matcher::Literal {
            needle: b"a\nb".to_vec(),
            case_insensitive: false,
            whole_word: false,
            word_unicode: true,
        };
        assert!(!parallel_search_ok(&big, &newline_needle, usize::MAX, 4));
        let whole_word = Matcher::Literal {
            needle: b"TODO".to_vec(),
            case_insensitive: false,
            whole_word: true,
            word_unicode: true,
        };
        assert!(!parallel_search_ok(&big, &whole_word, usize::MAX, 4));
        let re = Matcher::Regex(regex::bytes::Regex::new("TODO").unwrap());
        assert!(!parallel_search_ok(&big, &re, usize::MAX, 4));
    }

    fn literal_matcher(needle: &[u8]) -> Matcher {
        Matcher::Literal {
            needle: needle.to_vec(),
            case_insensitive: false,
            whole_word: false,
            word_unicode: true,
        }
    }

    fn sample_lines() -> Vec<u8> {
        // 300 lines; TODO on scattered lines, incl. two per line and
        // lines that are just the needle.
        let mut data = Vec::new();
        for i in 0..300 {
            match i % 7 {
                0 => data.extend_from_slice(b"TODO fix this\n"),
                1 => data.extend_from_slice(b"plain line\n"),
                2 => data.extend_from_slice(b"TODO and TODO again\n"),
                3 => data.extend_from_slice(b"TODO\n"),
                _ => data.extend_from_slice(format!("filler {i}\n").as_bytes()),
            }
        }
        data
    }

    #[test]
    fn parallel_matches_serial_default() {
        let data = sample_lines();
        let m = literal_matcher(b"TODO");
        let serial = collect_line_hits(&data, &m, usize::MAX, false, false, 1, 0);
        let parallel = search_content_parallel(&data, &m, usize::MAX, false, false, 4);
        assert_eq!(parallel, serial);
        assert!(!serial.is_empty());
    }

    #[test]
    fn parallel_matches_serial_only_matching() {
        let data = sample_lines();
        let m = literal_matcher(b"TODO");
        let serial = collect_line_hits(&data, &m, usize::MAX, true, false, 1, 0);
        let parallel = search_content_parallel(&data, &m, usize::MAX, true, false, 4);
        assert_eq!(parallel, serial);
    }

    #[test]
    fn parallel_matches_serial_invert() {
        let data = sample_lines();
        let m = literal_matcher(b"TODO");
        let serial = collect_line_hits(&data, &m, usize::MAX, false, true, 1, 0);
        let parallel = search_content_parallel(&data, &m, usize::MAX, false, true, 4);
        assert_eq!(parallel, serial);
    }

    #[test]
    fn parallel_matches_serial_case_insensitive() {
        let data = sample_lines();
        let m = Matcher::Literal {
            needle: b"todo".to_vec(),
            case_insensitive: true,
            whole_word: false,
            word_unicode: true,
        };
        let serial = collect_line_hits(&data, &m, usize::MAX, false, false, 1, 0);
        let parallel = search_content_parallel(&data, &m, usize::MAX, false, false, 4);
        assert_eq!(parallel, serial);
    }

    #[test]
    fn collect_line_hits_multiline_regex_span() {
        let data = b"foo\nbar foo\nbaz\n";
        let m = Matcher::Regex(regex::bytes::Regex::new("foo\nbar").unwrap());
        let hits = collect_line_hits(data, &m, usize::MAX, false, false, 1, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].text, "foo\\nbar");
        assert_eq!(hits[0].match_ranges, vec![(0, 8)]);
    }

    #[test]
    fn line_hit_column_and_byte_offset() {
        // `café` is 5 bytes, so TODO on line 2 sits at byte column 7 and
        // the line starts at byte offset 12 ("hello world\n").
        let data = "hello world\ncafé TODO here\nsecond TODO\n".as_bytes();
        let m = literal_matcher(b"TODO");
        let hits = collect_line_hits(data, &m, usize::MAX, false, false, 1, 0);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line, 2);
        assert_eq!(hits[0].column, 7);
        assert_eq!(hits[0].byte_offset, 12);
        assert_eq!(hits[1].line, 3);
        assert_eq!(hits[1].column, 8);
        assert_eq!(hits[1].byte_offset, 12 + 16);
        // -o: one row per match, column/offset of the match itself.
        let hits = collect_line_hits(data, &m, usize::MAX, true, false, 1, 0);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].column, 7);
        assert_eq!(hits[0].byte_offset, 12 + 6);
        assert_eq!(hits[1].column, 8);
        assert_eq!(hits[1].byte_offset, 12 + 16 + 7);
        // -v: non-matching lines carry no column but keep line offsets.
        let hits = collect_line_hits(data, &m, usize::MAX, false, true, 1, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].column, 0);
        assert_eq!(hits[0].byte_offset, 0);
    }

    #[test]
    fn read_for_search_mmaps_large_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        let mut data = Vec::new();
        for i in 0..20000 {
            data.extend_from_slice(format!("line {i} TODO here\n").as_bytes());
        }
        assert!(data.len() > 256 * 1024);
        std::fs::write(&path, &data).unwrap();
        let content = read_for_search(&path, false).unwrap().unwrap();
        assert_eq!(&*content, &data[..]);
    }

    #[test]
    fn read_for_search_large_binary_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.bin");
        let mut data = vec![b'a'; 300 * 1024];
        data[100] = 0u8;
        std::fs::write(&path, &data).unwrap();
        assert!(read_for_search(&path, false).unwrap().is_none());
        // -a still searches it.
        let content = read_for_search(&path, true).unwrap().unwrap();
        assert_eq!(content.len(), data.len());
    }

    #[test]
    fn read_for_search_large_utf16_transcodes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large-utf16.txt");
        let mut data = vec![0xFF, 0xFE];
        let text = "hello world\n".repeat(20000);
        for u in text.encode_utf16() {
            data.extend_from_slice(&u.to_le_bytes());
        }
        assert!(data.len() > 256 * 1024);
        std::fs::write(&path, &data).unwrap();
        let content = read_for_search(&path, false).unwrap().unwrap();
        assert_eq!(&*content, text.as_bytes());
    }

    // ── find_in_chunk ───────────────────────────────────────────────────

    #[test]
    fn find_in_chunk_literal_match() {
        assert!(find_in_chunk(b"hello world", b"world", false));
        assert!(find_in_chunk(b"hello world", b"hello", false));
        assert!(!find_in_chunk(b"hello world", b"xyz", false));
    }

    #[test]
    fn find_in_chunk_empty_needle() {
        assert!(find_in_chunk(b"anything", b"", false));
    }

    #[test]
    fn find_in_chunk_case_insensitive() {
        assert!(find_in_chunk(b"Hello World", b"hello", true));
        assert!(find_in_chunk(b"Hello World", b"WORLD", true));
        assert!(!find_in_chunk(b"Hello World", b"xyz", true));
    }

    #[test]
    fn find_in_chunk_single_byte() {
        assert!(find_in_chunk(b"abcdef", b"d", false));
        assert!(!find_in_chunk(b"abcdef", b"z", false));
    }

    // ── stream_match_literal ────────────────────────────────────────────

    #[test]
    fn truncate_display_caps_columns_and_clamps_ranges() {
        let (t, r) = truncate_display("abcdefghij", &[(2, 5), (8, 10)], Some(4));
        assert_eq!(t, "abcd…");
        assert_eq!(r, vec![(2, 4)]);
        let (t, r) = truncate_display("short", &[(0, 5)], Some(20));
        assert_eq!(t, "short");
        assert_eq!(r, vec![(0, 5)]);
        let (t, _) = truncate_display("abcdefghij", &[], None);
        assert_eq!(t, "abcdefghij");
    }

    #[test]
    fn stream_match_basic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.txt");
        std::fs::write(&path, b"line one\nline two\nline three\n").unwrap();
        assert_eq!(
            stream_match_literal(&path, b"two", false, false),
            Some(true)
        );
        assert_eq!(
            stream_match_literal(&path, b"four", false, false),
            Some(false)
        );
    }

    #[test]
    fn stream_match_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.txt");
        std::fs::write(&path, b"").unwrap();
        assert_eq!(
            stream_match_literal(&path, b"anything", false, false),
            Some(false)
        );
    }

    #[test]
    fn stream_match_cross_boundary() {
        // Needle spans two 64KB chunks — verify the overlap logic works.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boundary.txt");
        // Place "NEED" at end of first chunk, "LE" at start of second.
        let mut data = vec![b'a'; 64 * 1024];
        let pos = 64 * 1024 - 4;
        data[pos..pos + 4].copy_from_slice(b"NEED");
        data.extend_from_slice(b"LEmore content here");
        std::fs::write(&path, &data).unwrap();
        assert_eq!(
            stream_match_literal(&path, b"NEEDLE", false, false),
            Some(true)
        );
        assert_eq!(
            stream_match_literal(&path, b"NEEDLENOPE", false, false),
            Some(false)
        );
    }

    #[test]
    fn stream_match_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("case.txt");
        std::fs::write(&path, b"Hello World").unwrap();
        assert_eq!(
            stream_match_literal(&path, b"hello", true, false),
            Some(true)
        );
        assert_eq!(
            stream_match_literal(&path, b"WORLD", true, false),
            Some(true)
        );
        assert_eq!(
            stream_match_literal(&path, b"xyz", true, false),
            Some(false)
        );
    }

    #[test]
    fn stream_match_missing_file() {
        let path = std::path::PathBuf::from("/nonexistent/file.txt");
        assert_eq!(stream_match_literal(&path, b"test", false, false), None);
    }

    #[test]
    fn stream_match_large_file_first_match() {
        // Verify streaming stops early (doesn't read entire 1MB file).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        let mut data = vec![b'x'; 1024 * 1024]; // 1 MB
        data[100] = b'Y';
        data[101] = b'Z';
        std::fs::write(&path, &data).unwrap();
        assert_eq!(stream_match_literal(&path, b"YZ", false, false), Some(true));
    }

    #[test]
    fn stream_match_binary_is_skipped_unless_search_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin.dat");
        let mut data = vec![b'a'; 100];
        data[10] = 0u8; // NUL in the first (only) chunk
        data.extend_from_slice(b"needle");
        std::fs::write(&path, &data).unwrap();

        // Binary heuristic active: treated as unreadable-for-matching (None).
        assert_eq!(stream_match_literal(&path, b"needle", false, false), None);
        // -a/--text: NUL bytes don't block the match.
        assert_eq!(
            stream_match_literal(&path, b"needle", false, true),
            Some(true)
        );
    }

    #[test]
    fn unreadable_classifier_counts_only_permission_denied() {
        let denied = ignore::Error::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Permission denied",
        ));
        assert!(is_unreadable(&denied));
        // The walker wraps I/O errors in WithPath.
        let wrapped = ignore::Error::WithPath {
            path: PathBuf::from("/x/no_perm"),
            err: Box::new(denied),
        };
        assert!(is_unreadable(&wrapped));
        let missing = ignore::Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "not found",
        ));
        assert!(!is_unreadable(&missing));
        assert!(!is_unreadable(&ignore::Error::InvalidDefinition));
    }
}
