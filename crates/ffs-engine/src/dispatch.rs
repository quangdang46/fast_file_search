//! Top-level engine — owns shared caches, runs the scanner, and dispatches
//! queries to the right backend.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use ffs_budget::{
    apply_preserving_footer, smart_truncate, AggressiveFilter, BudgetSplit, FilterLevel,
    FilterStrategy, MinimalFilter, NoFilter, TruncationOutcome,
};
use ffs_symbol::detection::is_binary;
use ffs_symbol::outline_cache::OutlineCache;
use ffs_symbol::symbol_index::SymbolLocation;
use ffs_symbol::types::QueryType;
use ffs_symbol::{BloomFilterCache, SymbolIndex};

use crate::candidates::CodeFileCache;
use crate::classify::{classify_query, ClassifiedQuery};
use crate::memory::{MemoryGuard, RepoSize};
use crate::scanner::{ScanReport, UnifiedScanner};

/// Configuration knobs for engine behavior.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    pub max_results: usize,
    pub max_bytes_per_result: usize,
    pub filter_level: FilterLevel,
    pub total_token_budget: u64,
    /// When true, [`Engine::read`] renders binary files as lossy UTF-8
    /// instead of returning the "refusing to render" notice. Set by
    /// `ffs read --full`, the documented escape hatch.
    #[serde(default)]
    pub allow_binary: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            max_results: 50,
            max_bytes_per_result: 64 * 1024,
            filter_level: FilterLevel::Minimal,
            total_token_budget: 25_000,
            allow_binary: false,
        }
    }
}

/// Bundle of shared caches managed by the engine.
#[derive(Clone)]
pub struct EngineHandles {
    pub bloom: Arc<BloomFilterCache>,
    pub symbols: Arc<SymbolIndex>,
    pub outlines: Arc<OutlineCache>,
}

/// The unified search engine.
pub struct Engine {
    pub config: EngineConfig,
    pub handles: EngineHandles,
    pub guard: MemoryGuard,
    pub scanner: UnifiedScanner,
    /// mtime-aware cache of code-file contents for navigation callers
    /// (`engine_*` MCP tools). Empty/unused for one-shot CLI scans.
    pub code_files: CodeFileCache,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(EngineConfig::default())
    }
}

impl Engine {
    /// Build a new engine with empty caches and the given config.
    #[must_use]
    pub fn new(config: EngineConfig) -> Self {
        let scanner = UnifiedScanner::new();
        let handles = EngineHandles {
            bloom: scanner.bloom.clone(),
            symbols: scanner.symbols.clone(),
            outlines: scanner.outlines.clone(),
        };
        let guard = MemoryGuard::new(
            scanner.bloom.clone(),
            scanner.symbols.clone(),
            scanner.outlines.clone(),
        );
        Self {
            config,
            handles,
            guard,
            scanner,
            code_files: CodeFileCache::default(),
        }
    }

    /// Build an engine that reuses a pre-loaded symbol index — used by the
    /// on-disk cache path so we skip the (expensive) tree-sitter parse pass.
    /// Bloom + outline caches start empty and rebuild lazily.
    #[must_use]
    pub fn with_symbols(config: EngineConfig, symbols: Arc<SymbolIndex>) -> Self {
        let scanner = UnifiedScanner::with_symbols(symbols);
        let handles = EngineHandles {
            bloom: scanner.bloom.clone(),
            symbols: scanner.symbols.clone(),
            outlines: scanner.outlines.clone(),
        };
        let guard = MemoryGuard::new(
            scanner.bloom.clone(),
            scanner.symbols.clone(),
            scanner.outlines.clone(),
        );
        Self {
            config,
            handles,
            guard,
            scanner,
            code_files: CodeFileCache::default(),
        }
    }

    /// Run the unified scanner over `root`, then apply the matching budget rules.
    pub fn index(&self, root: &Path) -> ScanReport {
        let report = self.scanner.scan(root);
        self.guard
            .apply(RepoSize::from_file_count(report.files_indexed));
        report
    }

    /// Skip the eager per-file `bloom.install` in `index()`. Only for
    /// one-shot cache builds (`ffs index`): the process writes the symbol
    /// and bigram caches and exits, so the in-memory bloom cache is never
    /// read — queries rebuild it lazily. All other callers keep the
    /// pre-populated cache for in-process symbol queries.
    #[must_use]
    pub fn with_skip_bloom_install(mut self, skip: bool) -> Self {
        self.scanner.set_skip_bloom_install(skip);
        self
    }

    /// Classify and dispatch a free-form query to the best-matching backend.
    pub fn dispatch(&self, raw: &str, cwd: &Path) -> DispatchResult {
        let classified = classify_query(raw, cwd);
        match &classified.query {
            QueryType::Symbol(name) => DispatchResult::Symbol {
                classified: classified.clone(),
                hits: self.handles.symbols.lookup_exact(name),
            },
            QueryType::SymbolGlob(prefix) => {
                // Glob sigils are not part of the symbol name: `*foo`,
                // `**foo`, `foo*` and `foo?` must all look up `foo`. The
                // lookup is prefix-based, so for interior sigils
                // (`foo*bar`, `a?b`, `foo[0-9]`) we can only use the
                // leading literal run — a mid-pattern sigil used to reach
                // `lookup_prefix` verbatim and match nothing.
                let pat = symbol_glob_prefix(prefix);
                DispatchResult::SymbolGlob {
                    classified: classified.clone(),
                    hits: self.handles.symbols.lookup_prefix(pat),
                }
            }
            QueryType::Concept(_) | QueryType::Fallthrough(_) => DispatchResult::ContentFallback {
                classified: classified.clone(),
            },
            QueryType::FilePath(p) | QueryType::FilePathLine(p, _) => DispatchResult::FilePath {
                classified: classified.clone(),
                path: p.clone(),
            },
            QueryType::Glob(pattern) => DispatchResult::Glob {
                classified: classified.clone(),
                pattern: pattern.clone(),
            },
        }
    }

    /// Read a file with token-budget-aware filtering and truncation.
    pub fn read(&self, path: &Path) -> ReadResult {
        // Bounded read: the rendered body is capped at `max_bytes_per_result`
        // anyway, so never pull more than READ_CAP bytes into memory — a
        // multi-GB file must not spike RAM before the budget logic runs.
        // Mirrors the 4 MiB indexing cap in `scanner::index_one`.
        const READ_CAP: u64 = 8 * 1024 * 1024;
        let bytes = match read_capped(path, READ_CAP) {
            Ok(b) => b,
            Err(e) => {
                return ReadResult {
                    path: path.to_path_buf(),
                    body: format!("[error reading file: {e}]"),
                    outcome: TruncationOutcome {
                        kept_lines: 0,
                        dropped_lines: 0,
                        kept_bytes: 0,
                        footer_bytes: 0,
                    },
                    is_error: true,
                    is_binary: false,
                }
            }
        };

        // UTF-16 (BOM'd or strong NUL-parity heuristic) is text, not binary —
        // transcode before the binary check so UTF-16 files render the same
        // way `rg` shows them, on every read path.
        if let Some(text) = ffs_search::bom::decode_utf16(&bytes) {
            return self.finish_read(path, text, false);
        }

        // Refuse binary content with a structured error rather than producing
        // garbled output (and risk panicking inside char-boundary slicing) —
        // unless the caller explicitly forced the read (`--full`).
        if is_binary(&bytes) && !self.config.allow_binary {
            let body = format!(
                "[binary file: {} bytes; refusing to render. Use --full to force.]",
                bytes.len()
            );
            let kept = body.len();
            return ReadResult {
                path: path.to_path_buf(),
                body,
                outcome: TruncationOutcome {
                    kept_lines: 1,
                    dropped_lines: 0,
                    kept_bytes: kept,
                    footer_bytes: 0,
                },
                is_error: false,
                is_binary: true,
            };
        }

        // Strip UTF-8 BOM from the raw bytes before decoding.
        let stripped: &[u8] = if bytes.starts_with(b"\xEF\xBB\xBF") {
            &bytes[3..]
        } else {
            &bytes[..]
        };
        let text = String::from_utf8_lossy(stripped).into_owned();
        self.finish_read(path, text, is_binary(&bytes) && self.config.allow_binary)
    }

    /// Shared tail of [`Engine::read`]: comment filter + token-budget
    /// truncation. `was_binary` marks results that came from a forced
    /// binary read (still flagged so callers can label the mode).
    fn finish_read(&self, path: &Path, text: String, was_binary: bool) -> ReadResult {
        let filter: Box<dyn FilterStrategy> = match self.config.filter_level {
            FilterLevel::None => Box::new(NoFilter),
            FilterLevel::Minimal => Box::new(MinimalFilter),
            FilterLevel::Aggressive => Box::new(AggressiveFilter),
        };
        let filtered = filter.apply_path(path, &text);

        let split = BudgetSplit::default_for(self.config.total_token_budget);
        // tokens_to_bytes saturates at u64::MAX; a plain `* 4` could wrap.
        let body_budget_bytes =
            usize::try_from(ffs_budget::tokens_to_bytes(split.body)).unwrap_or(usize::MAX);

        let max_bytes = body_budget_bytes.min(self.config.max_bytes_per_result);
        let mut buf = String::new();
        let footer = "[truncated to budget]\n";
        let outcome = if filtered.len() <= max_bytes {
            let (out, oc) = smart_truncate(&filtered, max_bytes);
            buf.push_str(&out);
            oc
        } else {
            apply_preserving_footer(&mut buf, max_bytes, footer, |target, budget| {
                // Clip to a UTF-8 char boundary, then back off to the last
                // newline so output never ends mid-line.
                let mut take = floor_char_boundary(&filtered, filtered.len().min(budget));
                if take < filtered.len() {
                    if let Some(nl) = filtered[..take].rfind('\n') {
                        take = nl + 1;
                    }
                }
                target.push_str(&filtered[..take]);
                take
            })
        };

        ReadResult {
            path: path.to_path_buf(),
            body: buf,
            outcome,
            is_error: false,
            is_binary: was_binary,
        }
    }
}

/// Read at most `cap` bytes from `path`. Always streams through `take` —
/// a metadata-then-`fs::read` fast path raced file growth (TOCTOU) and
/// could pull an unbounded buffer into memory.
fn read_capped(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(cap.min(1024 * 1024) as usize);
    f.by_ref().take(cap).read_to_end(&mut buf)?;
    Ok(buf)
}

// Round `idx` down to the nearest UTF-8 char boundary so slicing `&s[..idx]`
// can never panic, even when `s` came from `from_utf8_lossy`.
fn floor_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Result of [`Engine::dispatch`] — points to the right backend.
#[derive(Debug, Clone)]
pub enum DispatchResult {
    Symbol {
        classified: ClassifiedQuery,
        hits: Vec<SymbolLocation>,
    },
    SymbolGlob {
        classified: ClassifiedQuery,
        hits: Vec<(String, SymbolLocation)>,
    },
    Glob {
        classified: ClassifiedQuery,
        pattern: String,
    },
    FilePath {
        classified: ClassifiedQuery,
        path: PathBuf,
    },
    ContentFallback {
        classified: ClassifiedQuery,
    },
}

/// Extract the literal prefix usable for [`SymbolIndex::lookup_prefix`]
/// from a glob-ish symbol query. `is_glob_pattern` treats `*`, `?` and
/// `[` as sigils, so the prefix ends at the first one; patterns that open
/// with sigils fall back to their first literal run (the old
/// `trim_matches` behavior for `*foo*`).
fn symbol_glob_prefix(pat: &str) -> &str {
    const SIGILS: &[char] = &['*', '?', '['];
    let end = pat.find(SIGILS).unwrap_or(pat.len());
    let head = &pat[..end];
    if !head.is_empty() {
        return head;
    }
    pat.split(['*', '?', '[', ']'])
        .find(|run| !run.is_empty())
        .unwrap_or("")
}

/// Output of [`Engine::read`].
#[derive(Debug, Clone)]
pub struct ReadResult {
    pub path: PathBuf,
    pub body: String,
    pub outcome: TruncationOutcome,
    /// True when the read failed (e.g. file not found, is a directory).
    pub is_error: bool,
    /// True when the path resolved to a binary file and was refused.
    pub is_binary: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_indexes_and_dispatches_symbol() {
        let dir = tempfile::tempdir().unwrap();
        // `do_alpha` (snake_case) classifies as Symbol; a bare lowercase
        // word like `alpha` now routes to content search by design.
        std::fs::write(dir.path().join("a.rs"), "fn do_alpha() {}\nfn beta() {}").unwrap();
        let engine = Engine::default();
        let report = engine.index(dir.path());
        assert!(report.files_indexed >= 1);

        let result = engine.dispatch("do_alpha", dir.path());
        match result {
            DispatchResult::Symbol { hits, .. } => {
                assert_eq!(hits.len(), 1);
                assert!(hits[0].path.ends_with("a.rs"));
            }
            other => panic!("expected Symbol dispatch, got {other:?}"),
        }
    }

    #[test]
    fn engine_reads_with_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        let content: String = (0..1000).map(|i| format!("// line {i}\n")).collect();
        std::fs::write(&path, &content).unwrap();
        let engine = Engine::new(EngineConfig {
            max_bytes_per_result: 200,
            total_token_budget: 50,
            ..EngineConfig::default()
        });
        let res = engine.read(&path);
        assert!(res.body.len() <= 200 + "[truncated to budget]\n".len());
    }

    #[test]
    fn engine_read_refuses_binary_with_structured_message() {
        // Bug 1: previously panicked inside the comment filter when slicing
        // a `from_utf8_lossy`'d binary buffer at a non-char boundary.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logo.png");
        // Real-world PNG-ish bytes (with NULs) so `is_binary` triggers.
        let bytes: Vec<u8> = (0..256u32).map(|b| b as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let engine = Engine::default();
        let res = engine.read(&path);
        assert!(res.is_binary);
        assert!(!res.is_error);
        assert!(res.body.starts_with("[binary file"));
    }

    #[test]
    fn engine_read_handles_invalid_utf8_without_panic() {
        // `from_utf8_lossy` materializes U+FFFD where invalid bytes sat;
        // make sure the comment filter never tries to `&body[i..i+2]`
        // across a multi-byte boundary.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("garbled.rs");
        let mut bytes = b"let s = \"\xc3"[..].to_vec(); // invalid UTF-8 tail
        bytes.extend_from_slice(b"#oops\n");
        std::fs::write(&path, &bytes).unwrap();
        let engine = Engine::default();
        let res = engine.read(&path);
        // is_binary may or may not trigger (no NUL byte here); either way,
        // the call must not panic and must produce a body.
        assert!(!res.is_error);
        assert!(!res.body.is_empty());
    }

    #[test]
    fn engine_read_missing_file_marks_error() {
        let engine = Engine::default();
        let res = engine.read(std::path::Path::new("/no/such/file/xyz.rs"));
        assert!(res.is_error);
        assert!(res.body.starts_with("[error reading file"));
    }

    #[test]
    fn symbol_glob_prefix_strips_interior_sigils() {
        // Leading/trailing sigils (old trim_matches behavior).
        assert_eq!(symbol_glob_prefix("*foo"), "foo");
        assert_eq!(symbol_glob_prefix("**foo**"), "foo");
        assert_eq!(symbol_glob_prefix("foo*"), "foo");
        assert_eq!(symbol_glob_prefix("foo?"), "foo");
        // Interior sigils: only the leading literal run is a usable prefix.
        assert_eq!(symbol_glob_prefix("foo*bar"), "foo");
        assert_eq!(symbol_glob_prefix("a?b"), "a");
        assert_eq!(symbol_glob_prefix("foo[0-9]"), "foo");
        // Pattern opening with sigils falls back to first literal run.
        assert_eq!(symbol_glob_prefix("*foo*bar"), "foo");
        assert_eq!(symbol_glob_prefix("?foo"), "foo");
        // All-sigil pattern degrades to "" (matches everything, as before).
        assert_eq!(symbol_glob_prefix("***"), "");
    }
}
