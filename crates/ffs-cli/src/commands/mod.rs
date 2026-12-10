pub mod callees;
pub(crate) mod callees_bfs;
pub(crate) mod callees_detail;
pub(crate) mod callees_format;
pub(crate) mod callees_resolve;
pub mod callers;
pub(crate) mod callers_bfs;
pub(crate) mod dedup;
pub mod deps;
pub(crate) mod deps_resolve;
pub(crate) mod did_you_mean;
pub(crate) mod expand;
pub(crate) mod facets;
pub mod find;
pub mod flow;
pub mod glob;
pub mod grep;
pub mod guide;
pub mod impact;
pub mod index;
pub mod map;
pub mod mcp;
pub mod mention;
pub mod multi_grep;
pub mod outline;
pub(crate) mod outline_format;
pub mod overview;
pub(crate) mod pagination;
pub mod read;
pub mod refs;
pub(crate) mod render;
pub mod session;
pub mod siblings;
pub mod symbol;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use serde::Serialize;

use crate::cli::OutputFormat;

/// True when a walker error means "could not read this entry"
/// (permission denied). Mirrors `grep::is_unreadable`; duplicated here
/// so the shared walkers can classify without touching grep.rs.
fn is_unreadable(err: &ignore::Error) -> bool {
    err.io_error()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Warn on stderr about directories skipped for permission reasons.
/// Same text as grep's N2 warning; exit code and stdout unchanged.
fn warn_unreadable_dirs(skipped: usize) {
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
}

/// Helper: emit either a human text rendering or JSON.
///
/// This is the single color gate for the CLI. Render closures may build ANSI
/// colored strings; we strip them unless stdout is a tty and `NO_COLOR` is
/// unset, so piped output and `--format json` stay byte-clean.
pub(crate) fn emit<T, R>(format: OutputFormat, payload: &T, render_text: R) -> Result<()>
where
    T: Serialize,
    R: FnOnce(&T) -> String,
{
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(payload)?);
        }
        OutputFormat::Text => {
            let text = render_text(payload);
            if render::color_enabled() {
                print!("{text}");
            } else {
                print!("{}", render::strip_ansi(&text));
            }
        }
    }
    Ok(())
}

/// Walk all files under `root` honoring `.gitignore` and return their paths.
///
/// Uses `ignore::WalkBuilder::build_parallel` with up to 8 threads — capped
/// to avoid IO thrash on consumer SSDs while still giving a ~2x speedup over
/// the single-threaded walker on multi-core hardware. The returned vector is
/// in arrival order (non-deterministic across runs); callers that need
/// stable ordering must sort the result themselves.
pub(crate) fn walk_files(root: &Path) -> Vec<std::path::PathBuf> {
    use ignore::WalkState;
    use std::sync::Mutex;

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(8);

    let out: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::with_capacity(1024));
    let unreadable_dirs = AtomicUsize::new(0);
    let walker = ignore::WalkBuilder::new(root)
        .standard_filters(true)
        .follow_links(false)
        .threads(threads)
        .build_parallel();
    walker.run(|| {
        let out = &out;
        let unreadable_dirs = &unreadable_dirs;
        Box::new(move |entry| {
            match entry {
                Ok(e) => {
                    if e.file_type().is_some_and(|t| t.is_file()) {
                        if let Ok(mut guard) = out.lock() {
                            guard.push(e.into_path());
                        }
                    }
                }
                Err(err) => {
                    if is_unreadable(&err) {
                        unreadable_dirs.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            WalkState::Continue
        })
    });
    warn_unreadable_dirs(unreadable_dirs.load(Ordering::Relaxed));
    out.into_inner().unwrap_or_default()
}

/// Walk all files under `root`, honoring `.gitignore` unless `no_ignore`,
/// and skipping hidden files/dirs unless `hidden`. Same filter expansion
/// as `grep` (`--hidden`/`--no-ignore`); the default `walk_files` keeps
/// `standard_filters(true)` unchanged for its existing callers.
pub(crate) fn walk_files_opts(
    root: &Path,
    hidden: bool,
    no_ignore: bool,
) -> Vec<std::path::PathBuf> {
    use ignore::WalkState;
    use std::sync::Mutex;

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(8);

    let out: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::with_capacity(1024));
    let unreadable_dirs = AtomicUsize::new(0);
    let walker = ignore::WalkBuilder::new(root)
        .hidden(!hidden)
        .git_ignore(!no_ignore)
        .git_exclude(!no_ignore)
        .git_global(!no_ignore)
        .ignore(!no_ignore)
        // Apply .gitignore even outside a git checkout (temp dirs,
        // exported trees) — `glob_matcher` behaves the same way.
        .require_git(false)
        .follow_links(false)
        .threads(threads)
        .build_parallel();
    walker.run(|| {
        let out = &out;
        let unreadable_dirs = &unreadable_dirs;
        Box::new(move |entry| {
            match entry {
                Ok(e) => {
                    if e.file_type().is_some_and(|t| t.is_file()) {
                        if let Ok(mut guard) = out.lock() {
                            guard.push(e.into_path());
                        }
                    }
                }
                Err(err) => {
                    if is_unreadable(&err) {
                        unreadable_dirs.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            WalkState::Continue
        })
    });
    warn_unreadable_dirs(unreadable_dirs.load(Ordering::Relaxed));
    out.into_inner().unwrap_or_default()
}

/// Walk all directories under `root`, honoring `.gitignore` unless
/// `no_ignore`, and skipping hidden dirs unless `hidden`.
pub(crate) fn walk_dirs_opts(
    root: &Path,
    hidden: bool,
    no_ignore: bool,
) -> Vec<std::path::PathBuf> {
    use ignore::WalkState;
    use std::sync::Mutex;

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(8);

    let out: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::with_capacity(256));
    let unreadable_dirs = AtomicUsize::new(0);
    let walker = ignore::WalkBuilder::new(root)
        .hidden(!hidden)
        .git_ignore(!no_ignore)
        .git_exclude(!no_ignore)
        .git_global(!no_ignore)
        .ignore(!no_ignore)
        .require_git(false)
        .follow_links(false)
        .threads(threads)
        .build_parallel();
    walker.run(|| {
        let out = &out;
        let unreadable_dirs = &unreadable_dirs;
        Box::new(move |entry| {
            match entry {
                Ok(e) => {
                    if e.file_type().is_some_and(|t| t.is_dir()) {
                        if let Ok(mut guard) = out.lock() {
                            guard.push(e.into_path());
                        }
                    }
                }
                Err(err) => {
                    if is_unreadable(&err) {
                        unreadable_dirs.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            WalkState::Continue
        })
    });
    warn_unreadable_dirs(unreadable_dirs.load(Ordering::Relaxed));
    out.into_inner().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::is_unreadable;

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
