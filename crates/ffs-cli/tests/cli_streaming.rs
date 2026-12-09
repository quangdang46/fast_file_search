//! End-to-end tests for streaming grep output (issue #139 / F12):
//! fd's 100 ms sort-or-stream deadline — fast walks stay sorted and
//! byte-identical, slow walks stream rows as found with a `[streamed]`
//! footer marker. `FFS_GREP_STREAM_DEADLINE_MS=0` forces streaming so the
//! streamed path is testable without timing dependence.

use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

fn binary() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_ffs"))
}

fn write_file(dir: &Path, rel: &str, body: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, body).unwrap();
}

/// Run `ffs grep` in compact text mode. `deadline_ms` overrides the
/// sort-or-stream deadline via env (None = default 100 ms).
fn grep_text(root: &Path, args: &[&str], deadline_ms: Option<&str>) -> (bool, String) {
    let mut cmd = Command::new(binary());
    cmd.args(["--root", root.to_str().unwrap(), "grep", "--compact"]);
    cmd.args(args);
    if let Some(ms) = deadline_ms {
        cmd.env("FFS_GREP_STREAM_DEADLINE_MS", ms);
    }
    let out = cmd.output().expect("run ffs grep");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn grep_json(root: &Path, args: &[&str], deadline_ms: Option<&str>) -> Value {
    let mut cmd = Command::new(binary());
    cmd.args(["--root", root.to_str().unwrap(), "--format", "json", "grep"]);
    cmd.args(args);
    if let Some(ms) = deadline_ms {
        cmd.env("FFS_GREP_STREAM_DEADLINE_MS", ms);
    }
    let out = cmd.output().expect("run ffs grep");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid json")
}

/// Small tree: 20 files, 40 matches. Finishes inside the deadline even
/// on a loaded machine, so the default path must stay sorted.
fn fixture() -> TempDir {
    let tmp = TempDir::new().unwrap();
    for d in 0..4 {
        for f in 0..5 {
            write_file(
                tmp.path(),
                &format!("mod_{d:02}/file_{f:02}.txt"),
                "alpha TODO one\nbeta two\nTODO three gamma\n",
            );
        }
    }
    tmp
}

/// Non-footer rows of compact text output (footers start with `[`).
fn rows(out: &str) -> Vec<&str> {
    out.lines().filter(|l| !l.starts_with('[')).collect()
}

#[test]
fn slow_deadline_forces_sorted_output_without_marker() {
    // A huge deadline must keep the buffered, sorted path even if the
    // machine is slow — this is the deterministic part of the contract.
    let tmp = fixture();
    let (ok, out) = grep_text(tmp.path(), &["TODO", "--limit", "100000"], Some("60000"));
    assert!(ok, "out: {out}");
    let r = rows(&out);
    assert_eq!(r.len(), 40);
    assert!(!out.contains("[streamed]"), "out: {out}");
    let mut sorted = r.clone();
    sorted.sort_unstable();
    assert_eq!(r, sorted, "sorted path must emit sorted rows");
}

#[test]
fn fast_walk_stays_sorted_without_streamed_marker() {
    let tmp = fixture();
    let (ok, out) = grep_text(tmp.path(), &["TODO", "--limit", "100000"], None);
    assert!(ok, "out: {out}");
    let r = rows(&out);
    assert_eq!(r.len(), 40);
    assert!(!out.contains("[streamed]"), "out: {out}");
    let mut sorted = r.clone();
    sorted.sort_unstable();
    assert_eq!(r, sorted, "fast walk must stay sorted");
}

#[test]
fn forced_streaming_keeps_same_rows_and_marks_footer() {
    let tmp = fixture();
    let (ok, sorted_out) = grep_text(tmp.path(), &["TODO", "--limit", "100000"], Some("60000"));
    let (ok2, streamed_out) = grep_text(tmp.path(), &["TODO", "--limit", "100000"], Some("0"));
    assert!(ok && ok2, "sorted: {sorted_out} streamed: {streamed_out}");
    let mut a = rows(&sorted_out);
    let mut b = rows(&streamed_out);
    assert_eq!(a.len(), 40);
    assert_eq!(b.len(), 40);
    a.sort_unstable();
    b.sort_unstable();
    assert_eq!(a, b, "streamed rows must be the same set as sorted rows");
    assert!(streamed_out.contains("[streamed]"), "out: {streamed_out}");
    assert!(streamed_out.contains("[1-40 of 40]"), "out: {streamed_out}");
}

#[test]
fn forced_streaming_honours_limit_and_offset() {
    let tmp = fixture();
    let (ok, out) = grep_text(
        tmp.path(),
        &["TODO", "--limit", "5", "--offset", "3"],
        Some("0"),
    );
    assert!(ok, "out: {out}");
    assert_eq!(rows(&out).len(), 5);
    assert!(out.contains("[streamed]"), "out: {out}");
    // 8 hits up to the take cutoff, so the total is a lower bound.
    assert!(out.contains("of 8+]"), "out: {out}");
}

#[test]
fn forced_streaming_files_with_matches_keeps_same_paths() {
    let tmp = fixture();
    let (ok, sorted_out) = grep_text(tmp.path(), &["TODO", "-l"], Some("60000"));
    let (ok2, streamed_out) = grep_text(tmp.path(), &["TODO", "-l"], Some("0"));
    assert!(ok && ok2, "sorted: {sorted_out} streamed: {streamed_out}");
    let mut a = rows(&sorted_out);
    let mut b = rows(&streamed_out);
    a.sort_unstable();
    b.sort_unstable();
    assert_eq!(a, b);
    assert_eq!(a.len(), 20);
    // Bare paths only: no footer (and no marker) may follow them.
    assert!(!streamed_out.contains("[streamed]"), "out: {streamed_out}");
}

#[test]
fn json_mode_ignores_the_deadline_and_stays_sorted() {
    let tmp = fixture();
    let a = grep_json(tmp.path(), &["TODO", "--limit", "100000"], Some("60000"));
    let b = grep_json(tmp.path(), &["TODO", "--limit", "100000"], Some("0"));
    assert_eq!(a, b, "JSON must stay buffered and sorted");
    assert_eq!(a["hits"].as_array().unwrap().len(), 40);
}

/// Bigger tree: 200 files, 400 matches. Its walk takes longer than 1 ms
/// on any machine, so a 1 ms deadline always engages streaming — while
/// the first batches still arrive inside the deadline. Guards the
/// pre-deadline flush: those rows must stream, not vanish.
fn big_fixture() -> TempDir {
    let tmp = TempDir::new().unwrap();
    for d in 0..10 {
        for f in 0..20 {
            write_file(
                tmp.path(),
                &format!("mod_{d:02}/file_{f:02}.txt"),
                "alpha TODO one\nbeta two\nTODO three gamma\n",
            );
        }
    }
    tmp
}

#[test]
fn tiny_deadline_never_loses_rows() {
    let tmp = big_fixture();
    let (ok, sorted_out) = grep_text(tmp.path(), &["TODO", "--limit", "100000"], Some("60000"));
    let (ok2, streamed_out) = grep_text(tmp.path(), &["TODO", "--limit", "100000"], Some("1"));
    assert!(ok && ok2, "sorted: {sorted_out} streamed: {streamed_out}");
    let mut a = rows(&sorted_out);
    let mut b = rows(&streamed_out);
    assert_eq!(a.len(), 400);
    assert_eq!(b.len(), 400);
    a.sort_unstable();
    b.sort_unstable();
    assert_eq!(a, b, "streamed rows must be the same set as sorted rows");
}

/// Run `ffs multi-grep` in compact text mode.
fn multi_grep_text(root: &Path, args: &[&str], deadline_ms: Option<&str>) -> (bool, String) {
    let mut cmd = Command::new(binary());
    cmd.args(["--root", root.to_str().unwrap(), "multi-grep", "--compact"]);
    cmd.args(args);
    if let Some(ms) = deadline_ms {
        cmd.env("FFS_GREP_STREAM_DEADLINE_MS", ms);
    }
    let out = cmd.output().expect("run ffs multi-grep");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn multi_grep_forced_streaming_keeps_same_rows() {
    let tmp = fixture();
    let (ok, sorted_out) = multi_grep_text(
        tmp.path(),
        &["TODO", "FIXME", "--limit", "100000"],
        Some("60000"),
    );
    let (ok2, streamed_out) = multi_grep_text(
        tmp.path(),
        &["TODO", "FIXME", "--limit", "100000"],
        Some("0"),
    );
    assert!(ok && ok2, "sorted: {sorted_out} streamed: {streamed_out}");
    let mut a = rows(&sorted_out);
    let mut b = rows(&streamed_out);
    assert_eq!(a.len(), 40);
    assert_eq!(b.len(), 40);
    a.sort_unstable();
    b.sort_unstable();
    assert_eq!(a, b, "streamed rows must be the same set as sorted rows");
}

#[test]
fn multi_grep_tiny_deadline_never_loses_rows() {
    let tmp = big_fixture();
    let (ok, sorted_out) = multi_grep_text(
        tmp.path(),
        &["TODO", "FIXME", "--limit", "100000"],
        Some("60000"),
    );
    let (ok2, streamed_out) = multi_grep_text(
        tmp.path(),
        &["TODO", "FIXME", "--limit", "100000"],
        Some("1"),
    );
    assert!(ok && ok2, "sorted: {sorted_out} streamed: {streamed_out}");
    let mut a = rows(&sorted_out);
    let mut b = rows(&streamed_out);
    assert_eq!(a.len(), 400);
    assert_eq!(b.len(), 400);
    a.sort_unstable();
    b.sort_unstable();
    assert_eq!(a, b, "streamed rows must be the same set as sorted rows");
}

#[test]
fn multi_grep_json_ignores_the_deadline_and_stays_sorted() {
    let tmp = fixture();
    let run = |deadline_ms: &str| {
        let mut cmd = Command::new(binary());
        cmd.args([
            "--root",
            tmp.path().to_str().unwrap(),
            "--format",
            "json",
            "multi-grep",
            "TODO",
            "FIXME",
            "--limit",
            "100000",
        ]);
        cmd.env("FFS_GREP_STREAM_DEADLINE_MS", deadline_ms);
        let out = cmd.output().expect("run ffs multi-grep");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).expect("valid json")
    };
    let a = run("60000");
    let b = run("0");
    assert_eq!(a, b, "JSON must stay buffered and sorted");
    assert_eq!(a["hits"].as_array().unwrap().len(), 40);
}

#[test]
fn forced_streaming_no_match_exits_1_with_exit_no_match() {
    let tmp = fixture();
    let mut cmd = Command::new(binary());
    cmd.args([
        "--root",
        tmp.path().to_str().unwrap(),
        "grep",
        "--compact",
        "--exit-no-match",
        "QQQ_NO_SUCH_TOKEN_ZZZ",
    ]);
    cmd.env("FFS_GREP_STREAM_DEADLINE_MS", "0");
    let out = cmd.output().expect("run ffs grep");
    assert!(!out.status.success(), "expected exit 1");
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("[no matches across"), "out: {text}");
}
