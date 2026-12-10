//! End-to-end tests for the rg-style flags added to `ffs multi-grep`:
//! `--count`, `--threads`/`-j`, `--sort`, `--column`, `--byte-offset`,
//! `--files`, `--explain`/`--debug-query`, `--ndjson`.
//! Mirrors `cli_rg_flags.rs` for `ffs grep`; expected values were verified
//! against `rg 14.1.0` by hand.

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

fn run_mg(root: &Path, args: &[&str]) -> (bool, String, String) {
    let mut cmd = Command::new(binary());
    cmd.args(["--root", root.to_str().unwrap(), "multi-grep"]);
    cmd.args(args);
    let out = cmd.output().expect("run ffs multi-grep");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Compact text rows (no footer lines, which start with `[`).
fn rows(out: &str) -> Vec<&str> {
    out.lines().filter(|l| !l.starts_with('[')).collect()
}

fn run_mg_env(root: &Path, args: &[&str], deadline_ms: &str) -> (bool, String, String) {
    let mut cmd = Command::new(binary());
    cmd.env("FFS_GREP_STREAM_DEADLINE_MS", deadline_ms);
    cmd.args(["--root", root.to_str().unwrap(), "multi-grep"]);
    cmd.args(args);
    let out = cmd.output().expect("run ffs multi-grep");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Normalize path separators so Windows (`\`) and Unix (`/`) agree.
fn slash(s: &str) -> String {
    s.replace('\\', "/")
}

fn mg_json(root: &Path, args: &[&str]) -> Value {
    let mut cmd = Command::new(binary());
    cmd.args([
        "--root",
        root.to_str().unwrap(),
        "--format",
        "json",
        "multi-grep",
    ]);
    cmd.args(args);
    let out = cmd.output().expect("run ffs multi-grep");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid json")
}

/// Three files, patterns TODO + FIXME: a.txt has 3 matching lines,
/// b.txt 3, c.txt 3 (9 total). The `café` line pins byte-column
/// semantics: `café` is 5 bytes, so `TODO` sits at column 7.
fn fixture() -> TempDir {
    let tmp = TempDir::new().unwrap();
    write_file(
        tmp.path(),
        "a.txt",
        "hello world\nfoo bar baz\ncafé TODO here\nTODO first\nsecond TODO\n",
    );
    write_file(tmp.path(), "sub/b.txt", "x TODO y\nTODO\nFIXME here\n");
    write_file(
        tmp.path(),
        "c.txt",
        "TODO TODO TODO\nnope\nTODO\nFIXME FIXME\n",
    );
    tmp
}

fn abs(root: &Path, rel: &str) -> String {
    slash(&root.join(rel).to_string_lossy())
}

/// Default compact rows for `TODO FIXME`, sorted by (path, line).
fn default_rows() -> Vec<String> {
    vec![
        "a.txt:3: café TODO here".to_string(),
        "a.txt:4: TODO first".to_string(),
        "a.txt:5: second TODO".to_string(),
        "c.txt:1: TODO TODO TODO".to_string(),
        "c.txt:3: TODO".to_string(),
        "c.txt:4: FIXME FIXME".to_string(),
        "sub/b.txt:1: x TODO y".to_string(),
        "sub/b.txt:2: TODO".to_string(),
        "sub/b.txt:3: FIXME here".to_string(),
    ]
}

#[test]
fn default_output_rows_unchanged() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--compact", "TODO", "FIXME"]);
    assert!(ok, "stdout: {out}");
    let got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    assert_eq!(got, default_rows());
}

// ── --count ─────────────────────────────────────────────────────────────

#[test]
fn count_per_file_lines() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--compact", "--count", "TODO", "FIXME"]);
    assert!(ok, "stdout: {out}");
    let got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    assert_eq!(
        got,
        vec![
            "a.txt:3".to_string(),
            "c.txt:3".to_string(),
            "sub/b.txt:3".to_string(),
        ]
    );
}

#[test]
fn count_ignores_limit() {
    let tmp = fixture();
    // --limit 1 would page to a single row in normal mode; counts scan
    // the whole tree, so all three files are still reported.
    let (ok, out, _) = run_mg(
        tmp.path(),
        &["--compact", "--count", "--limit", "1", "TODO", "FIXME"],
    );
    assert!(ok, "stdout: {out}");
    assert_eq!(rows(&out).len(), 3);
}

#[test]
fn count_respects_max_count() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(
        tmp.path(),
        &["--compact", "--count", "--max-count", "1", "TODO", "FIXME"],
    );
    assert!(ok, "stdout: {out}");
    assert_eq!(rows(&out).len(), 3);
    for r in rows(&out) {
        assert!(r.ends_with(":1"), "row: {r}");
    }
}

#[test]
fn count_json_shape() {
    let tmp = fixture();
    let v = mg_json(tmp.path(), &["--count", "TODO", "FIXME"]);
    assert_eq!(v["schema"], "v1");
    assert_eq!(v["total_matches"], 9);
    assert_eq!(v["mode"], "multi-literal-or");
    let counts = v["counts"].as_array().unwrap();
    assert_eq!(counts.len(), 3);
    assert!(counts.iter().all(|c| c["count"] == 3));
}

#[test]
fn count_no_match_is_empty() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--compact", "--count", "NOMATCHXYZ"]);
    assert!(ok, "stdout: {out}");
    assert!(rows(&out).is_empty());
}

#[test]
fn count_files_with_matches_wins() {
    let tmp = fixture();
    // rg parity: -l wins over -c, paths only, no counts.
    let (ok, out, _) = run_mg(tmp.path(), &["--compact", "--count", "-l", "TODO", "FIXME"]);
    assert!(ok, "stdout: {out}");
    // Bare paths, no `:count` suffixes.
    let got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    assert_eq!(
        got,
        vec![
            "a.txt".to_string(),
            "c.txt".to_string(),
            "sub/b.txt".to_string()
        ]
    );
}

#[test]
fn files_with_matches_forced_streaming_lists_paths() {
    let tmp = fixture();
    // Regression: streamed `-l` used to print full match rows instead of
    // bare paths (the buffered path hid it via the post-processing dedup).
    let (ok, out, _) = run_mg_env(tmp.path(), &["--compact", "-l", "TODO", "FIXME"], "0");
    assert!(ok, "stdout: {out}");
    let mut got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    got.sort_unstable();
    assert_eq!(
        got,
        vec![
            "a.txt".to_string(),
            "c.txt".to_string(),
            "sub/b.txt".to_string()
        ]
    );
}

#[test]
fn count_conflicts_with_files() {
    let tmp = fixture();
    // clap rejects the combination (exit 2).
    let mut cmd = Command::new(binary());
    cmd.args([
        "--root",
        tmp.path().to_str().unwrap(),
        "multi-grep",
        "--count",
        "--files",
        "TODO",
    ]);
    assert_eq!(cmd.output().unwrap().status.code(), Some(2));
}

// ── --threads ───────────────────────────────────────────────────────────

#[test]
fn threads_one_matches_default_rows() {
    let tmp = fixture();
    let (_, out_default, _) = run_mg(tmp.path(), &["--compact", "TODO", "FIXME"]);
    let (_, out_j1, _) = run_mg(tmp.path(), &["--compact", "-j", "1", "TODO", "FIXME"]);
    assert_eq!(rows(&out_j1), rows(&out_default));
}

#[test]
fn threads_zero_is_rejected() {
    let tmp = fixture();
    let mut cmd = Command::new(binary());
    cmd.args([
        "--root",
        tmp.path().to_str().unwrap(),
        "multi-grep",
        "-j",
        "0",
        "TODO",
    ]);
    assert_eq!(cmd.output().unwrap().status.code(), Some(2));
}

// ── --sort ──────────────────────────────────────────────────────────────

#[test]
fn sort_none_same_row_set_as_sorted() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(
        tmp.path(),
        &["--compact", "--sort", "none", "TODO", "FIXME"],
    );
    assert!(ok, "stdout: {out}");
    // Walk order is nondeterministic, so only the row set is pinned.
    let mut got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    got.sort_unstable();
    let mut want = default_rows();
    want.sort_unstable();
    assert_eq!(got, want);
}

#[test]
fn sort_none_json_same_set_as_sorted() {
    let tmp = fixture();
    let v_sorted = mg_json(tmp.path(), &["TODO", "FIXME"]);
    let v_none = mg_json(tmp.path(), &["--sort", "none", "TODO", "FIXME"]);
    let mut a: Vec<String> = v_sorted["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| format!("{}:{}", h["path"], h["line"]))
        .collect();
    let mut b: Vec<String> = v_none["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| format!("{}:{}", h["path"], h["line"]))
        .collect();
    a.sort();
    b.sort();
    assert_eq!(a, b);
}

#[test]
fn sort_bad_value_is_rejected() {
    let tmp = fixture();
    let mut cmd = Command::new(binary());
    cmd.args([
        "--root",
        tmp.path().to_str().unwrap(),
        "multi-grep",
        "--sort",
        "date",
        "TODO",
    ]);
    assert_eq!(cmd.output().unwrap().status.code(), Some(2));
}

// ── --column ────────────────────────────────────────────────────────────

#[test]
fn column_compact_rows_are_byte_columns() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--compact", "--column", "TODO", "FIXME"]);
    assert!(ok, "stdout: {out}");
    let got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    // `café` is 5 bytes + 1 space, so TODO is at byte column 7.
    assert!(got.contains(&"a.txt:3:7: café TODO here".to_string()));
    assert!(got.contains(&"a.txt:4:1: TODO first".to_string()));
    assert!(got.contains(&"a.txt:5:8: second TODO".to_string()));
    assert!(got.contains(&"sub/b.txt:1:3: x TODO y".to_string()));
    assert!(got.contains(&"sub/b.txt:3:1: FIXME here".to_string()));
    assert!(got.contains(&"c.txt:1:1: TODO TODO TODO".to_string()));
}

#[test]
fn column_json_field_present_only_with_flag() {
    let tmp = fixture();
    let v = mg_json(tmp.path(), &["--column", "TODO", "FIXME"]);
    let hits = v["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| h.get("column").is_some()));
    let v2 = mg_json(tmp.path(), &["TODO", "FIXME"]);
    assert!(v2["hits"]
        .as_array()
        .unwrap()
        .iter()
        .all(|h| h.get("column").is_none()));
}

// ── --byte-offset ───────────────────────────────────────────────────────

#[test]
fn byte_offset_compact_rows_are_line_starts() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--compact", "-b", "TODO", "FIXME"]);
    assert!(ok, "stdout: {out}");
    let got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    // Line 3 starts at byte 24 (12 + 12), line 4 at 40, line 5 at 51.
    assert!(got.contains(&"a.txt:3:24: café TODO here".to_string()));
    assert!(got.contains(&"a.txt:4:40: TODO first".to_string()));
    assert!(got.contains(&"a.txt:5:51: second TODO".to_string()));
    assert!(got.contains(&"sub/b.txt:1:0: x TODO y".to_string()));
    assert!(got.contains(&"sub/b.txt:2:9: TODO".to_string()));
    assert!(got.contains(&"c.txt:3:20: TODO".to_string()));
}

#[test]
fn byte_offset_json_field_present_only_with_flag() {
    let tmp = fixture();
    let v = mg_json(tmp.path(), &["-b", "TODO", "FIXME"]);
    let hits = v["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| h.get("byte_offset").is_some()));
    let v2 = mg_json(tmp.path(), &["TODO", "FIXME"]);
    assert!(v2["hits"]
        .as_array()
        .unwrap()
        .iter()
        .all(|h| h.get("byte_offset").is_none()));
}

#[test]
fn column_and_byte_offset_combine() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(
        tmp.path(),
        &["--compact", "--column", "-b", "TODO", "FIXME"],
    );
    assert!(ok, "stdout: {out}");
    assert!(rows(&out).contains(&"a.txt:3:7:24: café TODO here"));
}

// ── --files ─────────────────────────────────────────────────────────────

#[test]
fn files_lists_searchable_files_sorted() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--files"]);
    assert!(ok, "stdout: {out}");
    let got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    assert_eq!(
        got,
        vec![
            abs(tmp.path(), "a.txt"),
            abs(tmp.path(), "c.txt"),
            abs(tmp.path(), "sub/b.txt"),
        ]
    );
}

#[test]
fn files_compact_is_relative() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--files", "--compact"]);
    assert!(ok, "stdout: {out}");
    let got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    assert_eq!(
        got,
        vec![
            "a.txt".to_string(),
            "c.txt".to_string(),
            "sub/b.txt".to_string()
        ]
    );
}

#[test]
fn files_json_shape() {
    let tmp = fixture();
    let v = mg_json(tmp.path(), &["--files"]);
    assert_eq!(v["schema"], "v1");
    assert_eq!(v["total_files"], 3);
    assert_eq!(v["files"].as_array().unwrap().len(), 3);
}

#[test]
fn files_needs_no_patterns() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--files"]);
    assert!(ok, "stdout: {out}");
    assert_eq!(rows(&out).len(), 3);
    // And bare `multi-grep` with no patterns at all is still a usage error.
    let mut cmd = Command::new(binary());
    cmd.args(["--root", tmp.path().to_str().unwrap(), "multi-grep"]);
    assert_eq!(cmd.output().unwrap().status.code(), Some(2));
}

#[test]
fn files_ignores_patterns() {
    let tmp = fixture();
    // --files lists searchable files and never searches: the pattern is
    // accepted but unused.
    let (ok, out, _) = run_mg(tmp.path(), &["--files", "TODO"]);
    assert!(ok, "stdout: {out}");
    assert_eq!(rows(&out).len(), 3);
}

// ── --explain ───────────────────────────────────────────────────────────

#[test]
fn explain_prints_plan_to_stderr() {
    let tmp = fixture();
    let (ok, out, err) = run_mg(tmp.path(), &["--compact", "--explain", "TODO", "FIXME"]);
    assert!(ok, "stdout: {out}");
    assert!(!rows(&out).is_empty(), "matches still on stdout");
    assert!(err.contains("query plan:"), "stderr: {err}");
    assert!(err.contains("patterns="), "stderr: {err}");
    assert!(err.contains("sort=path"), "stderr: {err}");
    assert!(err.contains("threads="), "stderr: {err}");
}

#[test]
fn debug_query_alias_works() {
    let tmp = fixture();
    let (ok, _, err) = run_mg(tmp.path(), &["--debug-query", "TODO"]);
    assert!(ok, "stderr: {err}");
    assert!(err.contains("query plan:"), "stderr: {err}");
}

// ── --ndjson ────────────────────────────────────────────────────────────

#[test]
fn ndjson_streams_match_objects_then_summary() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--ndjson", "TODO", "FIXME"]);
    assert!(ok, "stdout: {out}");
    let lines: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("each line is one JSON object"))
        .collect();
    assert_eq!(lines.len(), 10); // 9 matches + 1 summary
    assert!(lines[..9].iter().all(|v| v["type"] == "match"));
    for v in &lines[..9] {
        assert!(v["data"]["path"].is_string());
        assert!(v["data"]["line"].is_u64());
        assert!(
            v["data"]["text"].as_str().unwrap().contains("TODO")
                || v["data"]["text"].as_str().unwrap().contains("FIXME")
        );
    }
    let summary = &lines[9];
    assert_eq!(summary["type"], "summary");
    assert_eq!(summary["data"]["total_matches"], 9);
    assert_eq!(summary["data"]["mode"], "multi-literal-or");
}

#[test]
fn ndjson_row_set_matches_json_hits() {
    let tmp = fixture();
    let (_, out, _) = run_mg(tmp.path(), &["--ndjson", "TODO", "FIXME"]);
    let mut ndjson_rows: Vec<String> = out
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["type"] == "match")
        .map(|v| format!("{}:{}", v["data"]["path"], v["data"]["line"]))
        .collect();
    let v = mg_json(tmp.path(), &["TODO", "FIXME"]);
    let mut js: Vec<String> = v["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| format!("{}:{}", h["path"], h["line"]))
        .collect();
    ndjson_rows.sort();
    js.sort();
    assert_eq!(ndjson_rows, js);
}

#[test]
fn ndjson_files_with_matches_lists_paths() {
    let tmp = fixture();
    let (ok, out, _) = run_mg(tmp.path(), &["--ndjson", "-l", "TODO", "FIXME"]);
    assert!(ok, "stdout: {out}");
    let lines: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("each line is one JSON object"))
        .collect();
    assert_eq!(lines.len(), 4); // 3 files + 1 summary
    assert!(lines[..3].iter().all(|v| v["type"] == "match"));
    assert!(lines[..3].iter().all(|v| v["data"]["line"] == 0));
    let mut paths: Vec<String> = lines[..3]
        .iter()
        .map(|v| slash(v["data"]["path"].as_str().unwrap()))
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            abs(tmp.path(), "a.txt"),
            abs(tmp.path(), "c.txt"),
            abs(tmp.path(), "sub/b.txt"),
        ]
    );
    assert_eq!(lines[3]["data"]["total_matches"], 3);
}

#[test]
fn ndjson_conflicts_with_count() {
    let tmp = fixture();
    let mut cmd = Command::new(binary());
    cmd.args([
        "--root",
        tmp.path().to_str().unwrap(),
        "multi-grep",
        "--ndjson",
        "--count",
        "TODO",
    ]);
    assert_eq!(cmd.output().unwrap().status.code(), Some(2));
}
