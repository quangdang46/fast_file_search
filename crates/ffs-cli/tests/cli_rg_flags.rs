//! End-to-end tests for the rg-style flags added to `ffs grep` (re-audit
//! finding N1): `--count`, `--threads`/`-j`, `--sort`, `--column`,
//! `--byte-offset`, `--files`, `--explain`/`--debug-query`, `--ndjson`.
//! Expected values were verified against `rg 14.1.0` by hand; the tests
//! assert ffs behaviour directly (no rg binary needed at test time).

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

fn run_grep(root: &Path, args: &[&str]) -> (bool, String, String) {
    let mut cmd = Command::new(binary());
    cmd.args(["--root", root.to_str().unwrap(), "grep"]);
    cmd.args(args);
    let out = cmd.output().expect("run ffs grep");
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

/// Normalize path separators so Windows (`\`) and Unix (`/`) agree.
fn slash(s: &str) -> String {
    s.replace('\\', "/")
}

fn grep_json(root: &Path, args: &[&str]) -> Value {
    let mut cmd = Command::new(binary());
    cmd.args(["--root", root.to_str().unwrap(), "--format", "json", "grep"]);
    cmd.args(args);
    let out = cmd.output().expect("run ffs grep");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid json")
}

/// Three files, known TODO counts: a.txt has 3 matching lines, b.txt 2,
/// c.txt 2 (4 matches with `-o`: 3 on line 1, 1 on line 3). The `café`
/// line pins byte-column
/// semantics: `café` is 5 bytes, so `TODO` sits at column 7.
fn fixture() -> TempDir {
    let tmp = TempDir::new().unwrap();
    write_file(
        tmp.path(),
        "a.txt",
        "hello world\nfoo bar baz\ncafé TODO here\nTODO first\nsecond TODO\n",
    );
    write_file(tmp.path(), "sub/b.txt", "x TODO y\nTODO\n");
    write_file(tmp.path(), "c.txt", "TODO TODO TODO\nnope\nTODO\n");
    tmp
}

fn abs(root: &Path, rel: &str) -> String {
    slash(&root.join(rel).to_string_lossy())
}

// ── --count ─────────────────────────────────────────────────────────────

#[test]
fn count_per_file_lines() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--count", "TODO"]);
    assert!(ok, "stdout: {out}");
    let got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    assert_eq!(
        got,
        vec![
            "a.txt:3".to_string(),
            "c.txt:2".to_string(),
            "sub/b.txt:2".to_string(),
        ]
    );
}

#[test]
fn count_only_matching_counts_matches() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--count", "-o", "TODO"]);
    assert!(ok, "stdout: {out}");
    let got: Vec<String> = rows(&out).iter().map(|r| slash(r)).collect();
    assert_eq!(
        got,
        vec![
            "a.txt:3".to_string(),
            "c.txt:4".to_string(),
            "sub/b.txt:2".to_string(),
        ]
    );
}

#[test]
fn count_respects_max_count() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--count", "-m", "1", "TODO"]);
    assert!(ok, "stdout: {out}");
    assert_eq!(rows(&out).len(), 3);
    for r in rows(&out) {
        assert!(r.ends_with(":1"), "row: {r}");
    }
}

#[test]
fn count_ignores_limit() {
    let tmp = fixture();
    // --limit 1 would page to a single row in normal mode; counts scan
    // the whole tree, so all three files are still reported.
    let (ok, out, _) = run_grep(
        tmp.path(),
        &["--compact", "--count", "--limit", "1", "TODO"],
    );
    assert!(ok, "stdout: {out}");
    assert_eq!(rows(&out).len(), 3);
}

#[test]
fn count_json_shape() {
    let tmp = fixture();
    let v = grep_json(tmp.path(), &["--count", "TODO"]);
    assert_eq!(v["schema"], "v1");
    assert_eq!(v["total_matches"], 7);
    let counts = v["counts"].as_array().unwrap();
    assert_eq!(counts.len(), 3);
    assert_eq!(counts[0]["count"], 3);
    assert_eq!(counts[1]["count"], 2);
    assert_eq!(counts[2]["count"], 2);
}

#[test]
fn count_no_match_is_empty() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--count", "NOMATCHXYZ"]);
    assert!(ok, "stdout: {out}");
    assert!(rows(&out).is_empty());
    let (ok, _, _) = run_grep(
        tmp.path(),
        &["--compact", "--count", "--exit-no-match", "NOMATCHXYZ"],
    );
    assert!(!ok);
}

#[test]
fn count_files_with_matches_wins() {
    let tmp = fixture();
    // rg parity: -l wins over -c, paths only, no counts.
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--count", "-l", "TODO"]);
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
fn count_conflicts_with_group() {
    let tmp = fixture();
    // clap rejects the combination (exit 2).
    let mut cmd = Command::new(binary());
    cmd.args([
        "--root",
        tmp.path().to_str().unwrap(),
        "grep",
        "--count",
        "--group",
        "TODO",
    ]);
    assert_eq!(cmd.output().unwrap().status.code(), Some(2));
}

// ── --threads ───────────────────────────────────────────────────────────

#[test]
fn threads_one_matches_default_rows() {
    let tmp = fixture();
    let (_, out_default, _) = run_grep(tmp.path(), &["--compact", "TODO"]);
    let (_, out_j1, _) = run_grep(tmp.path(), &["--compact", "-j", "1", "TODO"]);
    assert_eq!(rows(&out_j1), rows(&out_default));
}

#[test]
fn threads_zero_is_rejected() {
    let tmp = fixture();
    let mut cmd = Command::new(binary());
    cmd.args([
        "--root",
        tmp.path().to_str().unwrap(),
        "grep",
        "-j",
        "0",
        "TODO",
    ]);
    assert_eq!(cmd.output().unwrap().status.code(), Some(2));
}

// ── --sort ──────────────────────────────────────────────────────────────

#[test]
fn sort_none_streams_in_walk_order_with_marker() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--sort", "none", "TODO"]);
    assert!(ok, "stdout: {out}");
    // Forced streaming: the footer carries the marker, and the row set is
    // identical to the sorted run (only the order may differ).
    assert!(out.contains(" [streamed]"), "stdout: {out}");
    let mut got = rows(&out);
    got.sort_unstable();
    let (_, out_sorted, _) = run_grep(tmp.path(), &["--compact", "TODO"]);
    let mut want = rows(&out_sorted);
    want.sort_unstable();
    assert_eq!(got, want);
}

#[test]
fn sort_none_json_keeps_arrival_order_but_same_set() {
    let tmp = fixture();
    let v_sorted = grep_json(tmp.path(), &["TODO"]);
    let v_none = grep_json(tmp.path(), &["--sort", "none", "TODO"]);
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
        "grep",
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
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--column", "TODO"]);
    assert!(ok, "stdout: {out}");
    let got = rows(&out);
    // `café` is 5 bytes + 1 space, so TODO is at byte column 7.
    let a = "a.txt";
    assert!(got.contains(&format!("{a}:3:7: café TODO here").as_str()));
    assert!(got.contains(&format!("{a}:4:1: TODO first").as_str()));
    assert!(got.contains(&format!("{a}:5:8: second TODO").as_str()));
}

#[test]
fn column_only_matching_is_per_match() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--column", "-o", "TODO"]);
    assert!(ok, "stdout: {out}");
    let c = "c.txt";
    assert!(rows(&out).contains(&format!("{c}:1:1: TODO").as_str()));
    assert!(rows(&out).contains(&format!("{c}:1:6: TODO").as_str()));
    assert!(rows(&out).contains(&format!("{c}:1:11: TODO").as_str()));
}

#[test]
fn column_omitted_for_invert_rows() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--column", "-v", "TODO"]);
    assert!(ok, "stdout: {out}");
    let a = "a.txt";
    // rg parity: -v rows have no column, just path:line:text.
    assert!(rows(&out).contains(&format!("{a}:1: hello world").as_str()));
    assert!(rows(&out).contains(&format!("{a}:2: foo bar baz").as_str()));
}

#[test]
fn column_json_field_present_only_with_flag() {
    let tmp = fixture();
    let v = grep_json(tmp.path(), &["--column", "TODO"]);
    let hits = v["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| h.get("column").is_some()));
    let v2 = grep_json(tmp.path(), &["TODO"]);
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
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "-b", "TODO"]);
    assert!(ok, "stdout: {out}");
    let a = "a.txt";
    // Line 3 starts at byte 24 (12 + 12), line 4 at 40, line 5 at 51.
    assert!(rows(&out).contains(&format!("{a}:3:24: café TODO here").as_str()));
    assert!(rows(&out).contains(&format!("{a}:4:40: TODO first").as_str()));
    assert!(rows(&out).contains(&format!("{a}:5:51: second TODO").as_str()));
}

#[test]
fn byte_offset_only_matching_is_match_offset() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "-b", "-o", "TODO"]);
    assert!(ok, "stdout: {out}");
    let c = "c.txt";
    assert!(rows(&out).contains(&format!("{c}:1:0: TODO").as_str()));
    assert!(rows(&out).contains(&format!("{c}:1:5: TODO").as_str()));
    assert!(rows(&out).contains(&format!("{c}:1:10: TODO").as_str()));
    assert!(rows(&out).contains(&format!("{c}:3:20: TODO").as_str()));
}

#[test]
fn byte_offset_invert_rows_are_line_starts() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "-b", "-v", "TODO"]);
    assert!(ok, "stdout: {out}");
    let a = "a.txt";
    assert!(rows(&out).contains(&format!("{a}:1:0: hello world").as_str()));
    assert!(rows(&out).contains(&format!("{a}:2:12: foo bar baz").as_str()));
}

#[test]
fn column_and_byte_offset_combine() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--compact", "--column", "-b", "TODO"]);
    assert!(ok, "stdout: {out}");
    let a = "a.txt";
    assert!(rows(&out).contains(&format!("{a}:3:7:24: café TODO here").as_str()));
}

// ── --files ─────────────────────────────────────────────────────────────

#[test]
fn files_lists_searchable_files_sorted() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--files"]);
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
    let (ok, out, _) = run_grep(tmp.path(), &["--files", "--compact"]);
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
fn files_respects_glob_and_hidden() {
    let tmp = fixture();
    write_file(tmp.path(), ".hidden.txt", "TODO\n");
    let (ok, out, _) = run_grep(tmp.path(), &["--files", "-g", "*.txt"]);
    assert!(ok, "stdout: {out}");
    assert!(!rows(&out).iter().any(|r| r.contains(".hidden")));
    let (ok, out, _) = run_grep(tmp.path(), &["--files", "--hidden", "-g", "*.txt"]);
    assert!(ok, "stdout: {out}");
    assert!(rows(&out).iter().any(|r| r.contains(".hidden")));
}

#[test]
fn files_json_shape() {
    let tmp = fixture();
    let v = grep_json(tmp.path(), &["--files"]);
    assert_eq!(v["schema"], "v1");
    assert_eq!(v["total_files"], 3);
    assert_eq!(v["files"].as_array().unwrap().len(), 3);
}

#[test]
fn files_needs_no_needle_but_grep_does() {
    let tmp = fixture();
    let mut cmd = Command::new(binary());
    cmd.args(["--root", tmp.path().to_str().unwrap(), "grep"]);
    assert_eq!(cmd.output().unwrap().status.code(), Some(2));
}

// ── --explain ───────────────────────────────────────────────────────────

#[test]
fn explain_prints_plan_to_stderr() {
    let tmp = fixture();
    let (ok, out, err) = run_grep(tmp.path(), &["--compact", "--explain", "TODO"]);
    assert!(ok, "stdout: {out}");
    assert!(!rows(&out).is_empty(), "matches still on stdout");
    assert!(err.contains("query plan:"), "stderr: {err}");
    assert!(err.contains("mode=literal"), "stderr: {err}");
    assert!(err.contains("sort=path"), "stderr: {err}");
    assert!(err.contains("threads="), "stderr: {err}");
}

#[test]
fn debug_query_alias_works() {
    let tmp = fixture();
    let (ok, _, err) = run_grep(tmp.path(), &["--debug-query", "TODO"]);
    assert!(ok, "stderr: {err}");
    assert!(err.contains("query plan:"), "stderr: {err}");
}

// ── --ndjson ────────────────────────────────────────────────────────────

#[test]
fn ndjson_streams_match_objects_then_summary() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--ndjson", "TODO"]);
    assert!(ok, "stdout: {out}");
    let lines: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("each line is one JSON object"))
        .collect();
    assert_eq!(lines.len(), 8); // 7 matches + 1 summary
    assert!(lines[..7].iter().all(|v| v["type"] == "match"));
    for v in &lines[..7] {
        assert!(v["data"]["path"].is_string());
        assert!(v["data"]["line"].is_u64());
        assert!(v["data"]["text"].as_str().unwrap().contains("TODO"));
    }
    let summary = &lines[7];
    assert_eq!(summary["type"], "summary");
    assert_eq!(summary["data"]["total_matches"], 7);
    assert_eq!(summary["data"]["mode"], "literal");
}

#[test]
fn ndjson_row_set_matches_json_hits() {
    let tmp = fixture();
    let (_, out, _) = run_grep(tmp.path(), &["--ndjson", "TODO"]);
    let mut ndjson_rows: Vec<String> = out
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["type"] == "match")
        .map(|v| format!("{}:{}", v["data"]["path"], v["data"]["line"]))
        .collect();
    let v = grep_json(tmp.path(), &["TODO"]);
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
fn ndjson_exit_no_match() {
    let tmp = fixture();
    let (ok, out, _) = run_grep(tmp.path(), &["--ndjson", "--exit-no-match", "NOMATCHXYZ"]);
    assert!(!ok);
    let lines: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["data"]["total_matches"], 0);
}

#[test]
fn ndjson_conflicts_with_count_and_group() {
    let tmp = fixture();
    for extra in [&["--count"][..], &["--group"][..]] {
        let mut cmd = Command::new(binary());
        cmd.args(["--root", tmp.path().to_str().unwrap(), "grep", "--ndjson"]);
        cmd.args(extra);
        cmd.arg("TODO");
        assert_eq!(cmd.output().unwrap().status.code(), Some(2));
    }
}
