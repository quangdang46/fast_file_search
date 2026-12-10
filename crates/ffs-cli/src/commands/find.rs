use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Parser, ValueEnum};
use serde::Serialize;

use crate::cli::OutputFormat;
use crate::commands::pagination::{footer, Page};
use ffs_search::role::detect_role;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SearchMode {
    /// Search files only (default).
    Files,
    /// Search directories only.
    Directories,
    /// Search both files and directories.
    Mixed,
}

#[derive(Debug, Parser)]
pub struct Args {
    /// Path-substring or fuzzy needle.
    pub needle: String,

    /// Maximum results returned in this page.
    #[arg(long, default_value_t = 50)]
    pub limit: usize,

    /// Skip this many results before starting the page.
    #[arg(long, default_value_t = 0)]
    pub offset: usize,

    /// Search in an additional directory. May be given multiple times.
    #[arg(long)]
    pub scope: Vec<PathBuf>,

    /// Force fuzzy / typo-resistant matching from the start (skip exact pass).
    #[arg(long)]
    pub fuzzy: bool,

    /// Disable the zero-match fuzzy fallback. Pure substring only.
    #[arg(long)]
    pub no_fuzzy: bool,

    /// Search hidden files and directories (like `rg --hidden`).
    #[arg(long)]
    pub hidden: bool,

    /// Don't respect `.gitignore` / `.ignore` files (like `rg --no-ignore`).
    #[arg(long)]
    pub no_ignore: bool,

    /// Print results separated by NUL bytes instead of newlines, and omit
    /// the footer (for safe piping to `xargs -0` with newline filenames).
    #[arg(short = '0', long)]
    pub null: bool,

    /// Search mode: files, directories, or mixed (both).
    #[arg(long, value_enum, default_value_t = SearchMode::Files)]
    pub mode: SearchMode,

    /// Annotate results with role and score.
    #[arg(long)]
    pub scored: bool,
}

#[derive(Debug, Serialize)]
struct FindResult {
    needle: String,
    matches: Vec<String>,
    total: usize,
    offset: usize,
    has_more: bool,
    /// Set when the result came from the fuzzy fallback rather than an exact
    /// substring match. Lets agents reason about confidence.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    fuzzy_fallback: bool,
    /// "file", "directory", or "mixed".
    mode: &'static str,
    schema: &'static str,
}

#[derive(Debug, Serialize)]
struct ScoredMatch {
    path: String,
    score: i32,
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role_bonus: Option<i32>,
}

fn resolve_scopes(scopes: &[PathBuf], root: &Path) -> Vec<PathBuf> {
    if scopes.is_empty() {
        return vec![root.to_path_buf()];
    }
    let mut out: Vec<PathBuf> = Vec::with_capacity(scopes.len() + 1);
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let root_buf = root.to_path_buf();
    if seen.insert(root_buf.clone()) {
        out.push(root_buf);
    }
    for p in scopes {
        let resolved = if p.is_absolute() {
            p.clone()
        } else {
            root.join(p)
        };
        if !resolved.exists() {
            continue;
        }
        if seen.insert(resolved.clone()) {
            out.push(resolved);
        }
    }
    out
}

/// Path to match against: the path relative to its scope (the search
/// root), never the absolute path — a needle matching a root-path
/// component (e.g. `find tree` from inside `/tmp/…/tree`) must not match
/// every file. Falls back to the full path when stripping fails.
fn rel_str(scope: &Path, p: &Path) -> String {
    p.strip_prefix(scope)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

pub(crate) fn search_matches(scopes: &[PathBuf], needle: &str) -> Vec<String> {
    search_matches_opts(scopes, needle, false, false)
}

pub(crate) fn search_matches_opts(
    scopes: &[PathBuf],
    needle: &str,
    hidden: bool,
    no_ignore: bool,
) -> Vec<String> {
    let smart_case = needle.chars().any(|c| c.is_uppercase());
    let needle_norm = if smart_case {
        needle.to_string()
    } else {
        needle.to_lowercase()
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut all: Vec<String> = Vec::new();
    for scope in scopes {
        for p in super::walk_files_opts(scope, hidden, no_ignore) {
            let Some(s) = p.to_str() else { continue };
            // Match against the scope-relative path, not the absolute one.
            let rel = rel_str(scope, &p);
            let hit = if smart_case {
                rel.contains(needle_norm.as_str())
            } else {
                rel.to_lowercase().contains(needle_norm.as_str())
            };
            if hit && seen.insert(s.to_string()) {
                all.push(s.to_string());
            }
        }
    }
    all.sort();
    all
}

pub(crate) fn fuzzy_search_matches(scopes: &[PathBuf], needle: &str) -> Vec<String> {
    fuzzy_search_matches_opts(scopes, needle, false, false)
}

pub(crate) fn fuzzy_search_matches_opts(
    scopes: &[PathBuf],
    needle: &str,
    hidden: bool,
    no_ignore: bool,
) -> Vec<String> {
    // Haystacks are scope-relative paths, so root components can no longer
    // contribute matching letters; results are ranked basename-first.
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for scope in scopes {
        for p in super::walk_files_opts(scope, hidden, no_ignore) {
            if let Some(s) = p.to_str() {
                if seen.insert(s.to_string()) {
                    entries.push((s.to_string(), rel_str(scope, &p)));
                }
            }
        }
    }

    if entries.is_empty() {
        return Vec::new();
    }

    let haystacks: Vec<&str> = entries.iter().map(|(_, rel)| rel.as_str()).collect();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(8);
    let config = neo_frizbee::Config {
        max_typos: Some(2),
        sort: true,
        ..Default::default()
    };
    let matches = neo_frizbee::match_list_parallel(needle, &haystacks, &config, threads);

    let needle_lower = needle.to_lowercase();
    let needle_len = needle_lower.chars().count();
    let min_run = ((needle_len as f64) * 0.5).ceil() as usize;
    let min_run = min_run.max(3);

    let top_score = matches.iter().map(|m| m.score).max().unwrap_or(0);
    let score_floor = (top_score as f64 * 0.5) as u16;

    // Keep a match only when the needle's characters appear in order in
    // the relative path (≥2 of them) and either the basename matches
    // strongly or the fuzzy score is near the best — this rejects junk
    // like `find hello` → `big_single_line.txt` (no `h` in the rel path).
    let scored: Vec<(String, u16, usize)> = matches
        .into_iter()
        .filter_map(|m| {
            let (path, rel) = entries.get(m.index as usize)?;
            let basename = std::path::Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(path)
                .to_lowercase();
            let run_base = longest_in_order_run(&basename, &needle_lower);
            let run_rel = longest_in_order_run(&rel.to_lowercase(), &needle_lower);
            let min_rel_run = if needle_len <= 2 { needle_len } else { 2 };
            // Floor (N3): the alignment must cover all but at most one
            // needle character. Scattered subsequences pass the run check
            // but align only a few letters (`secret` matching `file with
            // spaces.txt` on s/e/c/t); genuine typo matches align nearly
            // the whole needle, transpositions included.
            if needle_len >= 3 && fuzzy_aligned_len(needle, rel, &config) + 1 < needle_len {
                return None;
            }
            if (run_rel >= min_rel_run && (run_base >= 2 || m.score >= score_floor))
                || run_rel >= min_run
            {
                Some((path.clone(), m.score, run_base))
            } else {
                None
            }
        })
        .collect();
    // Rank basename matches above path-only matches. A subsequence count
    // would reward long names (every letter of `mian` appears in order in
    // `big_many_lines`), so rank by the fuzzy score against the basename
    // alone — it favours contiguous/word-boundary matches like `main`.
    let base_haystacks: Vec<String> = scored
        .iter()
        .map(|(p, _, _)| {
            std::path::Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(p)
                .to_string()
        })
        .collect();
    let base_refs: Vec<&str> = base_haystacks.iter().map(String::as_str).collect();
    let base_matches = neo_frizbee::match_list_parallel(needle, &base_refs, &config, threads);
    let mut base_scores = vec![0u16; scored.len()];
    for m in base_matches {
        if let Some(slot) = base_scores.get_mut(m.index as usize) {
            *slot = m.score;
        }
    }
    let mut ranked: Vec<(String, u16, u16)> = scored
        .into_iter()
        .enumerate()
        .map(|(i, (p, score, _))| (p, base_scores[i], score))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
    ranked.into_iter().map(|(p, _, _)| p).collect()
}

/// Compute the fuzzy-matched byte ranges of `needle` within `path`, for
/// terminal highlighting. Uses `neo_frizbee::match_list_indices`, which
/// returns per-matched-char byte offsets into the haystack (reverse order).
/// Returns coalesced `(start, end)` byte spans, or empty if there is no match
/// or the path is unchanged by the match (exact-path edge cases).
fn fuzzy_highlight_ranges(path: &str, needle: &str) -> Vec<(u32, u32)> {
    let config = neo_frizbee::Config {
        max_typos: Some(2),
        sort: false,
        ..Default::default()
    };
    let haystacks = [path];
    let mut matches = neo_frizbee::match_list_indices(needle, &haystacks, &config);
    // match_list_indices returns results for ALL haystacks; keep the first.
    let Some(m) = matches.pop() else {
        return Vec::new();
    };
    if m.indices.is_empty() {
        return Vec::new();
    }
    // `indices` are byte offsets into `path`, in reverse order. Sort ascending.
    let mut idx: Vec<usize> = m.indices;
    idx.sort_unstable();
    // Coalesce contiguous runs: a run covers idx[i] ..= idx[j] when each step
    // is adjacent. The value is a byte position; highlight [pos, pos+1) per
    // matched byte, merging runs.
    let mut spans: Vec<(u32, u32)> = Vec::new();
    let mut run_start: Option<usize> = None;
    let mut prev: Option<usize> = None;
    for &p in &idx {
        if let (Some(ps), Some(pr)) = (run_start, prev) {
            if p == pr || p == pr + 1 {
                prev = Some(p);
                continue;
            }
            spans.push((ps as u32, (pr + 1) as u32));
            run_start = Some(p);
            prev = Some(p);
            continue;
        }
        if run_start.is_none() {
            run_start = Some(p);
        }
        prev = Some(p);
    }
    if let (Some(ps), Some(pr)) = (run_start, prev) {
        spans.push((ps as u32, (pr + 1) as u32));
    }
    spans
}

/// Matched-character count of the fuzzy alignment of `needle` against
/// `haystack` (0 when the matcher finds no alignment). Used as a quality
/// floor for the fuzzy fallback: genuine typo matches align nearly the
/// whole needle, while junk matches only scatter a few letters.
fn fuzzy_aligned_len(needle: &str, haystack: &str, config: &neo_frizbee::Config) -> usize {
    let mut matches =
        neo_frizbee::match_list_indices(needle, std::slice::from_ref(&haystack), config);
    matches.pop().map(|m| m.indices.len()).unwrap_or(0)
}

fn longest_in_order_run(haystack: &str, needle: &str) -> usize {
    let mut best = 0usize;
    let h: Vec<char> = haystack.chars().collect();
    let n: Vec<char> = needle.chars().collect();
    if n.is_empty() {
        return 0;
    }
    for start in 0..h.len() {
        let mut hi = start;
        let mut ni = 0usize;
        while hi < h.len() && ni < n.len() {
            if h[hi] == n[ni] {
                ni += 1;
            }
            hi += 1;
        }
        if ni > best {
            best = ni;
        }
    }
    best
}

pub(crate) fn search_dir_matches_opts(
    scopes: &[PathBuf],
    needle: &str,
    hidden: bool,
    no_ignore: bool,
) -> Vec<String> {
    let smart_case = needle.chars().any(|c| c.is_uppercase());
    let needle_norm = if smart_case {
        needle.to_string()
    } else {
        needle.to_lowercase()
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut all: Vec<String> = Vec::new();
    for scope in scopes {
        for p in super::walk_dirs_opts(scope, hidden, no_ignore) {
            let Some(s) = p.to_str() else { continue };
            // Match against the scope-relative path, not the absolute one.
            let rel = rel_str(scope, &p);
            let hit = if smart_case {
                rel.contains(needle_norm.as_str())
            } else {
                rel.to_lowercase().contains(needle_norm.as_str())
            };
            if hit && seen.insert(s.to_string()) {
                all.push(s.to_string());
            }
        }
    }
    all.sort();
    all
}

pub(crate) fn fuzzy_search_dir_matches_opts(
    scopes: &[PathBuf],
    needle: &str,
    hidden: bool,
    no_ignore: bool,
) -> Vec<String> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for scope in scopes {
        for p in super::walk_dirs_opts(scope, hidden, no_ignore) {
            if let Some(s) = p.to_str() {
                if seen.insert(s.to_string()) {
                    entries.push((s.to_string(), rel_str(scope, &p)));
                }
            }
        }
    }

    if entries.is_empty() {
        return Vec::new();
    }

    let haystacks: Vec<&str> = entries.iter().map(|(_, rel)| rel.as_str()).collect();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(8);
    let config = neo_frizbee::Config {
        max_typos: Some(2),
        sort: true,
        ..Default::default()
    };
    let matches = neo_frizbee::match_list_parallel(needle, &haystacks, &config, threads);

    let needle_lower = needle.to_lowercase();
    let needle_len = needle_lower.chars().count();
    let min_run = ((needle_len as f64) * 0.5).ceil() as usize;
    let min_run = min_run.max(3);

    let top_score = matches.iter().map(|m| m.score).max().unwrap_or(0);
    let score_floor = (top_score as f64 * 0.5) as u16;

    let scored: Vec<(String, u16, usize)> = matches
        .into_iter()
        .filter_map(|m| {
            let (path, rel) = entries.get(m.index as usize)?;
            let basename = std::path::Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(path)
                .to_lowercase();
            let run_base = longest_in_order_run(&basename, &needle_lower);
            let run_rel = longest_in_order_run(&rel.to_lowercase(), &needle_lower);
            let min_rel_run = if needle_len <= 2 { needle_len } else { 2 };
            // Floor (N3): the alignment must cover all but at most one
            // needle character. Scattered subsequences pass the run check
            // but align only a few letters (`secret` matching `file with
            // spaces.txt` on s/e/c/t); genuine typo matches align nearly
            // the whole needle, transpositions included.
            if needle_len >= 3 && fuzzy_aligned_len(needle, rel, &config) + 1 < needle_len {
                return None;
            }
            if (run_rel >= min_rel_run && (run_base >= 2 || m.score >= score_floor))
                || run_rel >= min_run
            {
                Some((path.clone(), m.score, run_base))
            } else {
                None
            }
        })
        .collect();
    // Rank by the fuzzy score against the basename alone (see the file
    // variant: a subsequence count rewards long names).
    let base_haystacks: Vec<String> = scored
        .iter()
        .map(|(p, _, _)| {
            std::path::Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(p)
                .to_string()
        })
        .collect();
    let base_refs: Vec<&str> = base_haystacks.iter().map(String::as_str).collect();
    let base_matches = neo_frizbee::match_list_parallel(needle, &base_refs, &config, threads);
    let mut base_scores = vec![0u16; scored.len()];
    for m in base_matches {
        if let Some(slot) = base_scores.get_mut(m.index as usize) {
            *slot = m.score;
        }
    }
    let mut ranked: Vec<(String, u16, u16)> = scored
        .into_iter()
        .enumerate()
        .map(|(i, (p, score, _))| (p, base_scores[i], score))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
    ranked.into_iter().map(|(p, _, _)| p).collect()
}

pub fn run(args: Args, root: &Path, format: OutputFormat) -> Result<()> {
    if args.needle.is_empty() {
        return Err(anyhow::anyhow!(
            "ffs find: needle is empty; pass a non-empty path substring"
        ));
    }

    let resolved_scopes = resolve_scopes(&args.scope, root);
    let mode_label: &'static str = match args.mode {
        SearchMode::Files => "file",
        SearchMode::Directories => "directory",
        SearchMode::Mixed => "mixed",
    };

    let (all, fuzzy_fallback) = match args.mode {
        SearchMode::Files => {
            if args.fuzzy {
                (
                    fuzzy_search_matches_opts(
                        &resolved_scopes,
                        &args.needle,
                        args.hidden,
                        args.no_ignore,
                    ),
                    true,
                )
            } else {
                let exact = search_matches_opts(
                    &resolved_scopes,
                    &args.needle,
                    args.hidden,
                    args.no_ignore,
                );
                if exact.is_empty() && !args.no_fuzzy {
                    (
                        fuzzy_search_matches_opts(
                            &resolved_scopes,
                            &args.needle,
                            args.hidden,
                            args.no_ignore,
                        ),
                        true,
                    )
                } else {
                    (exact, false)
                }
            }
        }
        SearchMode::Directories => {
            if args.fuzzy {
                (
                    fuzzy_search_dir_matches_opts(
                        &resolved_scopes,
                        &args.needle,
                        args.hidden,
                        args.no_ignore,
                    ),
                    true,
                )
            } else {
                let exact = search_dir_matches_opts(
                    &resolved_scopes,
                    &args.needle,
                    args.hidden,
                    args.no_ignore,
                );
                if exact.is_empty() && !args.no_fuzzy {
                    (
                        fuzzy_search_dir_matches_opts(
                            &resolved_scopes,
                            &args.needle,
                            args.hidden,
                            args.no_ignore,
                        ),
                        true,
                    )
                } else {
                    (exact, false)
                }
            }
        }
        SearchMode::Mixed => {
            let mut files = if args.fuzzy {
                fuzzy_search_matches_opts(
                    &resolved_scopes,
                    &args.needle,
                    args.hidden,
                    args.no_ignore,
                )
            } else {
                let exact = search_matches_opts(
                    &resolved_scopes,
                    &args.needle,
                    args.hidden,
                    args.no_ignore,
                );
                if exact.is_empty() && !args.no_fuzzy {
                    fuzzy_search_matches_opts(
                        &resolved_scopes,
                        &args.needle,
                        args.hidden,
                        args.no_ignore,
                    )
                } else {
                    exact
                }
            };
            let mut dirs = if args.fuzzy {
                fuzzy_search_dir_matches_opts(
                    &resolved_scopes,
                    &args.needle,
                    args.hidden,
                    args.no_ignore,
                )
            } else {
                let exact = search_dir_matches_opts(
                    &resolved_scopes,
                    &args.needle,
                    args.hidden,
                    args.no_ignore,
                );
                if exact.is_empty() && !args.no_fuzzy {
                    fuzzy_search_dir_matches_opts(
                        &resolved_scopes,
                        &args.needle,
                        args.hidden,
                        args.no_ignore,
                    )
                } else {
                    exact
                }
            };
            files.append(&mut dirs);
            files.sort();
            files.dedup();
            (files, args.fuzzy)
        }
    };

    let page = Page::paginate(all, args.offset, args.limit);
    let payload = FindResult {
        needle: args.needle,
        total: page.total,
        offset: page.offset,
        has_more: page.has_more,
        matches: page.items,
        fuzzy_fallback,
        mode: mode_label,
        schema: "v1",
    };
    // When --scored is set, annotate with role and score
    if args.scored {
        let scored: Vec<ScoredMatch> = payload
            .matches
            .iter()
            .map(|m| {
                let pbuf = std::path::PathBuf::from(m);
                let rel = pbuf.strip_prefix(root).unwrap_or(&pbuf);
                let mrel = rel.to_string_lossy().into_owned();
                let path = std::path::Path::new(&mrel);
                let role = detect_role(path);
                ScoredMatch {
                    path: mrel,
                    score: role.score_bonus(),
                    role: role.as_str().to_string(),
                    role_bonus: Some(role.score_bonus()),
                }
            })
            .collect();
        if format == OutputFormat::Json {
            println!("{}", serde_json::to_string_pretty(&scored)?);
        } else {
            if scored.is_empty() {
                println!("[no matches for `{}`]", payload.needle);
            }
            for s in &scored {
                let bonus = if s.score > 0 {
                    format!("+{}", s.score)
                } else {
                    s.score.to_string()
                };
                println!("{}  [{}] ({})", s.path, s.role, bonus);
            }
        }
        return Ok(());
    }

    let null_sep = args.null;
    super::emit(format, &payload, |p| {
        let mut out = String::new();
        if p.fuzzy_fallback && !p.matches.is_empty() && !null_sep {
            out.push_str("# fuzzy fallback (no exact match)\n");
        }
        if p.total == 0 {
            out.push_str(&format!("[no matches for `{}`]\n", p.needle));
        }
        let path_spec = super::render::path_spec();
        let fuzzy_spec = super::render::match_spec();
        for m in &p.matches {
            let pbuf = std::path::PathBuf::from(m);
            let rel = pbuf.strip_prefix(root).unwrap_or(&pbuf);
            let mrel = rel.to_string_lossy().into_owned();
            if p.fuzzy_fallback {
                // Fuzzy tier: color the whole path, overlay the matched spans.
                let ranges = fuzzy_highlight_ranges(&mrel, &p.needle);
                out.push_str(&super::render::colorize_with_base(
                    &mrel,
                    &ranges,
                    &path_spec,
                    &fuzzy_spec,
                ));
            } else {
                out.push_str(&super::render::colorize(&mrel, &path_spec));
            }
            out.push(if null_sep { '\0' } else { '\n' });
        }
        if p.total > 0 && !null_sep {
            out.push_str(&footer(p.total, p.offset, p.matches.len(), p.has_more));
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_scope_matches_paths() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        std::fs::write(root.join("foo.rs"), "x").unwrap();
        std::fs::write(root.join("bar.rs"), "y").unwrap();

        let args = Args {
            scored: false,
            needle: "foo".into(),
            limit: 50,
            offset: 0,
            scope: vec![],
            fuzzy: false,
            no_fuzzy: false,
            hidden: false,
            no_ignore: false,
            null: false,
            mode: SearchMode::Files,
        };
        run(args, root, OutputFormat::Json).unwrap();
    }

    #[test]
    fn multi_scope_dedups() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        let a = root.join("a");
        let b = root.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("shared.rs"), "x").unwrap();
        std::fs::write(b.join("unique.rs"), "y").unwrap();

        let scopes = resolve_scopes(&[a, b], root);
        let hits_shared = search_matches(&scopes, "shared");
        let hits_unique = search_matches(&scopes, "unique");
        assert_eq!(hits_shared.len(), 1);
        assert_eq!(hits_unique.len(), 1);
    }

    #[test]
    fn relative_scope_bound_to_root() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/inside.rs"), "x").unwrap();

        let scopes = resolve_scopes(&[PathBuf::from("src")], root);
        assert_eq!(scopes, vec![root.to_path_buf(), root.join("src")]);
        let hits = search_matches(&scopes, "inside");
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn absolute_scope_outside_root_unions_with_root() {
        let td = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = td.path();
        let scopes = resolve_scopes(&[outside.path().to_path_buf()], root);
        assert_eq!(
            scopes,
            vec![root.to_path_buf(), outside.path().to_path_buf()]
        );
    }

    #[test]
    fn nonexistent_scope_silently_dropped() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        let scopes = resolve_scopes(&[PathBuf::from("/no/such/path/xyz")], root);
        assert_eq!(scopes, vec![root.to_path_buf()]);
    }

    #[test]
    fn exact_match_ignores_root_path_components() {
        // F1: a needle matching a component of the absolute root path must
        // not match every file under it.
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        std::fs::write(root.join("a.txt"), "x").unwrap();
        std::fs::write(root.join("b.txt"), "y").unwrap();
        let root_name = root.file_name().unwrap().to_str().unwrap().to_string();
        let hits = search_matches(&[root.to_path_buf()], &root_name);
        assert!(hits.is_empty(), "root component leaked: {hits:?}");
        // Same via a nested scope: needle = scope dir name, file rel path
        // does not contain it.
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/c.txt"), "z").unwrap();
        let hits = search_matches(&[root.join("sub")], "sub");
        assert!(hits.is_empty(), "scope component leaked: {hits:?}");
    }

    #[test]
    fn fuzzy_ranks_basename_match_first() {
        // F2: `mian` must rank src/main.txt above big_many_lines.txt.
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.txt"), "x").unwrap();
        std::fs::write(root.join("big_many_lines.txt"), "y").unwrap();
        let hits = fuzzy_search_matches(&[root.to_path_buf()], "mian");
        assert!(!hits.is_empty(), "fuzzy found nothing for mian");
        assert!(
            Path::new(&hits[0]).ends_with(Path::new("src").join("main.txt")),
            "expected src/main.txt first, got: {hits:?}"
        );
    }

    #[test]
    fn fuzzy_rejects_unrelated_needle() {
        // F2: `hello` resembles no filename here — no junk fallback.
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        std::fs::write(root.join("big_single_line.txt"), "x").unwrap();
        std::fs::write(root.join("notes.txt"), "y").unwrap();
        let hits = fuzzy_search_matches(&[root.to_path_buf()], "hello");
        assert!(hits.is_empty(), "junk fuzzy fallback: {hits:?}");
    }

    #[test]
    fn hidden_and_no_ignore_flags() {
        // F4: hidden / gitignored files are opt-in, not invisible.
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        std::fs::write(root.join(".hidden.txt"), "x").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.join("ignored.txt"), "y").unwrap();
        std::fs::write(root.join("visible.txt"), "z").unwrap();
        let scopes = vec![root.to_path_buf()];
        assert!(search_matches_opts(&scopes, "hidden", false, false).is_empty());
        assert_eq!(search_matches_opts(&scopes, "hidden", true, false).len(), 1);
        assert!(search_matches_opts(&scopes, "ignored", false, false).is_empty());
        assert_eq!(
            search_matches_opts(&scopes, "ignored", false, true).len(),
            1
        );
    }

    #[test]
    fn directory_mode_finds_dirs() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        std::fs::create_dir_all(root.join("src/components")).unwrap();
        std::fs::write(root.join("src/components/button.rs"), "x").unwrap();

        let args = Args {
            scored: false,
            needle: "components".into(),
            limit: 50,
            offset: 0,
            scope: vec![],
            fuzzy: false,
            no_fuzzy: false,
            hidden: false,
            no_ignore: false,
            null: false,
            mode: SearchMode::Directories,
        };
        run(args, root, OutputFormat::Json).unwrap();
    }

    #[test]
    fn fuzzy_rejects_scattered_subsequence() {
        // N3: `secret` shares scattered letters with these names but is not
        // really in any of them — the fallback must return nothing, not junk.
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        std::fs::write(root.join("file with spaces.txt"), "x").unwrap();
        std::fs::write(root.join("big_single_line.txt"), "y").unwrap();
        std::fs::create_dir_all(root.join("deep/nested")).unwrap();
        std::fs::write(root.join("deep/nested/nested.txt"), "z").unwrap();
        let hits = fuzzy_search_matches(&[root.to_path_buf()], "secret");
        assert!(hits.is_empty(), "scattered junk fallback: {hits:?}");
        // Genuine typo matches still work in the same tree.
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.txt"), "w").unwrap();
        std::fs::write(root.join("big_many_lines.txt"), "v").unwrap();
        let hits = fuzzy_search_matches(&[root.to_path_buf()], "mian");
        assert!(!hits.is_empty(), "fuzzy found nothing for mian");
        assert!(
            Path::new(&hits[0]).ends_with(Path::new("src").join("main.txt")),
            "expected src/main.txt first, got: {hits:?}"
        );
    }
}
