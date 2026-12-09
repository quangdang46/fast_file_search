//! End-to-end regression tests for the 2026-12-09 audit fixes (F1–F11).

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

fn run(root: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(binary());
    cmd.args(["--root", root.to_str().unwrap()]);
    cmd.args(args);
    cmd.output().expect("run ffs")
}

fn run_json(root: &Path, args: &[&str]) -> Value {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let out = run(root, &full);
    assert!(
        out.status.success(),
        "args {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid json")
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

// ── F3: truncated footer renders the lower bound with `+` ───────────────

#[test]
fn grep_truncated_footer_shows_plus() {
    let tmp = TempDir::new().unwrap();
    for i in 0..5 {
        write_file(tmp.path(), &format!("f{i}.txt"), "hello\n");
    }
    let out = run(tmp.path(), &["grep", "--limit", "3", "hello"]);
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("[1-3 of 3+]"),
        "got: {:?}",
        stdout(&out)
    );
}

#[test]
fn glob_truncated_footer_shows_plus() {
    let tmp = TempDir::new().unwrap();
    for i in 0..5 {
        write_file(tmp.path(), &format!("f{i}.txt"), "x\n");
    }
    let out = run(tmp.path(), &["glob", "--limit", "2", "*.txt"]);
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("[1-2 of 2+]"),
        "got: {:?}",
        stdout(&out)
    );
}

#[test]
fn grep_exact_footer_has_no_plus() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "a.txt", "hello\n");
    let out = run(tmp.path(), &["grep", "hello"]);
    assert!(
        stdout(&out).contains("[1-1 of 1]"),
        "got: {:?}",
        stdout(&out)
    );
}

// ── F1/F2: find matches the root-relative path, basename ranked first ───

#[test]
fn find_does_not_match_root_path_component() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "a.txt", "x");
    write_file(tmp.path(), "b.txt", "y");
    let root_name = tmp.path().file_name().unwrap().to_str().unwrap();
    let v = run_json(tmp.path(), &["find", root_name]);
    assert_eq!(v["matches"].as_array().unwrap().len(), 0, "got: {v}");
}

#[test]
fn find_fuzzy_ranks_main_first_and_rejects_junk() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "src/main.txt", "x");
    write_file(tmp.path(), "big_many_lines.txt", "y");
    let v = run_json(tmp.path(), &["find", "mian"]);
    let matches = v["matches"].as_array().unwrap();
    assert!(!matches.is_empty(), "got: {v}");
    assert!(
        Path::new(matches[0].as_str().unwrap()).ends_with(Path::new("src").join("main.txt")),
        "got: {v}"
    );
    let v = run_json(tmp.path(), &["find", "hello"]);
    assert_eq!(v["matches"].as_array().unwrap().len(), 0, "got: {v}");
}

// ── F4: --hidden / --no-ignore on find and glob ─────────────────────────

#[test]
fn find_and_glob_hidden_and_no_ignore() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), ".hidden.txt", "x");
    write_file(tmp.path(), ".gitignore", "ignored.txt\n");
    write_file(tmp.path(), "ignored.txt", "y");
    write_file(tmp.path(), "visible.txt", "z");

    let v = run_json(tmp.path(), &["find", "hidden"]);
    assert_eq!(v["matches"].as_array().unwrap().len(), 0);
    let v = run_json(tmp.path(), &["find", "--hidden", "hidden"]);
    assert_eq!(v["matches"].as_array().unwrap().len(), 1, "got: {v}");
    let v = run_json(tmp.path(), &["find", "--no-ignore", "ignored"]);
    assert_eq!(v["matches"].as_array().unwrap().len(), 1, "got: {v}");

    let v = run_json(tmp.path(), &["glob", "*.txt"]);
    let names: Vec<&str> = v["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert!(!names.contains(&".hidden.txt"), "got: {names:?}");
    assert!(!names.contains(&"ignored.txt"), "got: {names:?}");
    let v = run_json(tmp.path(), &["glob", "--hidden", "--no-ignore", "*.txt"]);
    let names: Vec<&str> = v["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert!(names.contains(&".hidden.txt"), "got: {names:?}");
    assert!(names.contains(&"ignored.txt"), "got: {names:?}");
}

// ── F5: invalid regex in auto-detect mode warns on stderr ───────────────

#[test]
fn invalid_regex_auto_detect_warns_instead_of_silent_no_match() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "a.txt", "foo(bar\n");
    let out = run(tmp.path(), &["grep", "foo("]);
    assert!(
        out.status.success(),
        "exit should stay 0 for literal fallback"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning:") && stderr.contains("foo("),
        "got stderr: {stderr:?}"
    );
}

// ── F6: --exit-no-match ──────────────────────────────────────────────────

#[test]
fn exit_no_match_flag() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "a.txt", "hello\n");
    let out = run(tmp.path(), &["grep", "zzz_no_such_needle"]);
    assert!(out.status.success(), "default no-match exit is 0");
    let out = run(
        tmp.path(),
        &["grep", "--exit-no-match", "zzz_no_such_needle"],
    );
    assert_eq!(out.status.code(), Some(1), "got: {:?}", out.status);
    assert!(
        stdout(&out).contains("[no matches"),
        "got: {:?}",
        stdout(&out)
    );
    let out = run(tmp.path(), &["grep", "--exit-no-match", "hello"]);
    assert!(out.status.success(), "match + flag must exit 0");
}

// ── F7: -a keeps UTF-16 files findable ───────────────────────────────────

fn write_utf16le(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    let mut bytes: Vec<u8> = vec![0xFF, 0xFE];
    for u in text.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(p, bytes).unwrap();
}

#[test]
fn text_flag_keeps_utf16_findable() {
    let tmp = TempDir::new().unwrap();
    write_utf16le(tmp.path(), "utf16.txt", "utf16 needle here\n");
    for extra in [&[] as &[&str], &["-a"] as &[&str]] {
        let mut args = vec!["grep"];
        args.extend_from_slice(extra);
        args.push("utf16 needle");
        let out = run(tmp.path(), &args);
        assert!(out.status.success());
        assert!(
            stdout(&out).contains("utf16.txt"),
            "args {extra:?} lost UTF-16: {:?}",
            stdout(&out)
        );
    }
    // -l path too, with -a.
    let out = run(tmp.path(), &["grep", "-a", "-l", "utf16 needle"]);
    assert!(
        stdout(&out).contains("utf16.txt"),
        "got: {:?}",
        stdout(&out)
    );
}

// ── F8: index exits non-zero when a cache write fails ────────────────────

#[test]
fn index_exits_nonzero_on_cache_write_failure() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "a.rs", "fn main() {}\n");
    let ffs_dir = tmp.path().join(".ffs");
    std::fs::create_dir_all(&ffs_dir).unwrap();
    // Block the symbol-cache rename by making its target a directory.
    std::fs::create_dir(ffs_dir.join("symbol_index.postcard.zst")).unwrap();
    let out = run(tmp.path(), &["index"]);
    assert!(
        !out.status.success(),
        "index must fail, got: {:?}",
        out.status
    );
}

// ── F9: JSON-mode errors printed exactly once ────────────────────────────

#[test]
fn json_mode_error_printed_once() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "a.txt", "x\n");
    let mut cmd = Command::new(binary());
    cmd.args([
        "--root",
        tmp.path().to_str().unwrap(),
        "--format",
        "json",
        "grep",
        "-r",
        "foo(",
    ]);
    let out = cmd.output().expect("run ffs");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("invalid regex").count(),
        1,
        "error must appear exactly once, got: {stderr:?}"
    );
    assert!(
        !stderr.contains("Error:"),
        "duplicate plain error: {stderr:?}"
    );
    assert!(stderr.trim_start().starts_with('{'), "got: {stderr:?}");
}

// ── F10: --null / -0 ─────────────────────────────────────────────────────

#[test]
fn null_separated_paths() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "alpha.txt", "newline name needle\n");
    write_file(tmp.path(), "plain.txt", "newline name needle\n");
    let out = run(tmp.path(), &["grep", "-l", "--null", "newline name needle"]);
    assert!(out.status.success());
    // Paths are NUL-separated: exactly two records plus the trailing empty
    // one after the final NUL.
    let records: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    assert_eq!(records.len(), 3, "got: {:?}", out.stdout);
    assert_eq!(records[2], b"");
    let mut names = vec![records[0], records[1]];
    names.sort_unstable();
    // grep -l prints absolute paths; only the basenames are asserted.
    assert!(
        names[0].ends_with(b"alpha.txt") && names[1].ends_with(b"plain.txt"),
        "got: {names:?}"
    );

    let out = run(tmp.path(), &["find", "--null", "--no-fuzzy", "plain"]);
    assert_eq!(out.stdout, b"plain.txt\0", "got: {:?}", out.stdout);
    let out = run(tmp.path(), &["glob", "--null", "plain.txt"]);
    assert_eq!(out.stdout, b"plain.txt\0", "got: {:?}", out.stdout);
}

// Windows forbids control characters (including `\n`) in file names, so
// the newline-filename case only runs on Unix.
#[test]
#[cfg(not(windows))]
fn null_separated_paths_newline_filename() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "weird\nname.txt", "newline name needle\n");
    write_file(tmp.path(), "plain.txt", "newline name needle\n");
    let out = run(tmp.path(), &["grep", "-l", "--null", "newline name needle"]);
    assert!(out.status.success());
    // Paths are NUL-separated: exactly two records, the newline inside the
    // first filename is data, not a separator.
    let records: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    assert_eq!(records.len(), 3, "got: {:?}", out.stdout);
    assert_eq!(records[2], b"");
    assert!(records[0].ends_with(b"name.txt") || records[1].ends_with(b"name.txt"));
}

// ── F11: --max-columns ───────────────────────────────────────────────────

#[test]
fn max_columns_truncates_long_lines() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "long.txt", &format!("{}\n", "x".repeat(5000)));
    let out = run(tmp.path(), &["grep", "--max-columns", "20", "xxx"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains('…'), "no truncation marker: {text:?}");
    assert!(
        text.lines().next().unwrap().len() < 100,
        "line not truncated: {} bytes",
        text.len()
    );
    // JSON output is never truncated.
    let v = run_json(tmp.path(), &["grep", "--max-columns", "20", "xxx"]);
    let hit = &v["hits"][0];
    assert_eq!(hit["text"].as_str().unwrap().len(), 5000);
}
