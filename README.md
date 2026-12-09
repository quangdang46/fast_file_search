# ffs — Fast File Search

<div align="center">
  <img src="fast_file_search_illustration.webp" alt="ffs — code-aware file search CLI for humans and AI agents">
</div>

<div align="center">

![Release](https://img.shields.io/github/v/release/quangdang46/fast_file_search?logo=github&label=release)
![CI](https://img.shields.io/github/actions/workflow/status/quangdang46/fast_file_search/ci.yml?branch=main&logo=github&label=CI)
![License](https://img.shields.io/badge/License-MIT-green.svg)
![Rust](https://img.shields.io/badge/Rust-stable-blue?logo=rust)

</div>

**A code-aware file search CLI for humans and AI agents. Really fast.**  
Replaces `find` + `grep` + `glob` + `cat` + tree-sitter with one binary. Typo-tolerant fuzzy matching, frecency ranking, token-budget reader, MCP server.

<div align="center">

```bash
curl -fsSL "https://raw.githubusercontent.com/quangdang46/fast_file_search/main/install.sh?$(date +%s)" | bash
```

</div>

---

## 🤖 Agent Quickstart (MCP / Robot Mode)

ffs ships a 15-tool MCP server over stdio. The installer auto-configures it for Claude Code, Codex, Cursor, Windsurf, Gemini, OpenCode, and more.

```bash
# Run as MCP server
ffs mcp

# Agent-friendly JSON queries
ffs grep 'fn main' --format json
ffs symbol FilePicker --format json
ffs read crates/ffs-engine/src/lib.rs --budget 5000 --format json
ffs map --depth 3 --format json
ffs overview --format json
ffs deps path/to/file.rs --format json
```

**Output conventions**
- stdout = structured data (JSON or text)
- stderr = diagnostics, warnings
- exit 0 = success — including "no matches" for `grep` (a search that ran
  cleanly but found nothing is not an error); pass
  `grep --exit-no-match` to exit 1 on no-match, like `rg`
- exit 1 = runtime error (bad regex with `-r`, empty needle, bad `--root`,
  failed `ffs index` cache write, …)
- exit 2 = usage error (bad flags / arguments, from clap)

**MCP tools exposed:** `ffs_find`, `ffs_grep`, `ffs_multi_grep`, `ffs_symbol`, `ffs_callers`, `ffs_callees`, `ffs_refs`, `ffs_flow`, `ffs_impact`, `ffs_outline`, `ffs_siblings`, `ffs_deps`, `ffs_map`, `ffs_overview`, `ffs_read`

---

## TL;DR

### The Problem

File search and code navigation require a menagerie of tools: `find`, `fd`, `grep`, `rg`, `glob`, `cat`, plus a tree-sitter plugin for symbol queries. Each has different syntax, different startup cost, different output formats. AI agents struggle with this combinatorial explosion of invocation patterns — and every pipeline hop loses milliseconds that add up across hundreds of queries.

### The Solution

`ffs` replaces all of them with a **single binary** that understands code. Typo-resistant fuzzy matching, frecency-ranked results, tree-sitter-powered symbol/callers/callees/refs queries, and a token-budget aware file reader — all from one executable that starts in milliseconds and keeps a warm cache for sub-10 ms subsequent calls.

### Why ffs?

| Feature | What it does |
|---------|--------------|
| **One binary to rule them all** | `find` + `grep` + `glob` + `cat` + `symbol` + `callers` + `refs` in a single executable |
| **Typo-tolerant by default** | Query `*.rs !test/ shcema` works even with the typo |
| **Frecency ranking** | Files you open more often rank higher. Warm-up uses git touch history |
| **Tree-sitter symbol index** | Answers code questions across 16 languages |
| **Token-budget reader** | `ffs read path --budget 5000` clips body, preserves header and truncated footer |
| **One warm process** | After first call, every subsequent query hits warm memory — no per-call subprocess spawn |
| **MCP server** | 15-tool stdio JSON-RPC server for AI coding agents |
| **C ABI (.so/.dylib/.dll)** | Stable foreign bindings for Python, Node.js, and more |
| **zlob (fast glob)** | Zig-compiled C glob matching, enabled by default |

### How ffs Compares

| Capability | ffs | `find`/`fd` | `grep`/`rg` | `glob` | `cat` |
|-----------|-----|-------------|-------------|--------|-------|
| File-name search (fuzzy, frecency) | ✅ | ✅/✅ | — | — | — |
| Content grep (SIMD, typo-tolerant) | ✅ | — | ✅/✅ | — | — |
| **Symbol lookup** (tree-sitter) | ✅ | — | — | — | — |
| **Callers / callees / refs** | ✅ | — | — | — | — |
| **Token-budget file reader** | ✅ | — | — | — | ✅ |
| MCP server | ✅ 15 tools | — | — | — | — |
| **Single process, warm cache** | ✅ | — | — | — | — |
| Globbing | ✅ | — | — | ✅ | — |

---

## Quick Example

```bash
# Index once, query forever
ffs index                                     # ~200 ms on 10k-file repo
ffs find UnifiedScanner                       # fuzzy file-name search
ffs find grep --scored                        # role-aware ranking
ffs grep '\bTODO\b' --root crates/            # content grep
ffs grep 'fn main' --group                    # symbol-grouped grep
ffs multi-grep TODO FIXME HACK                # multi-literal OR (Aho-Corasick)
ffs symbol FilePicker                         # tree-sitter symbol lookup
ffs callers UnifiedScanner                    # who calls a symbol
ffs read crates/ffs-engine/src/lib.rs --budget 5000  # token-budget reader
ffs map --depth 3                             # workspace tree
ffs mcp                                       # run as MCP server over stdio
ffs mcp /path/to/workspace                    # pin MCP index root explicitly
```

> **MCP workspace root.** When launched without a path (as installers do for Cursor/VS Code), `ffs mcp` resolves the root from, in order: `WORKSPACE_FOLDER_PATHS` (injected by Cursor/VS Code), `VSCODE_CWD`, then `cwd`. User-level `~/.cursor/mcp.json` with `args: ["mcp"]` therefore indexes the open workspace, not the home directory. Prefer an explicit path (`args: ["mcp", "${workspaceFolder}"]`) in project-level configs when available.

---

## Design Philosophy

| Principle | Rationale |
|-----------|-----------|
| **One binary to rule them all** | `find` + `grep` + `glob` + `cat` + `symbol` + `callers` — no pipelining, no format wars |
| **Typo-tolerant by default** | Fuzzy auto-detect query mode; `shcema` still finds the right file |
| **Frecency ranking** | Files you open more often rank higher; warm-up uses git touch history |
| **Tree-sitter symbol index** | Answers code questions, not just file-name questions — across 16 languages |
| **Token-budget reader** | Clips body but always preserves header + `[truncated to budget]` footer |
| **One warm process** | After first call, every subsequent query hits warm memory — no per-call subprocess spawn |

---

## Installation

```bash
# macOS / Linux — curl pipe
curl -fsSL "https://raw.githubusercontent.com/quangdang46/fast_file_search/main/install.sh?$(date +%s)" | bash

# Windows PowerShell
irm https://raw.githubusercontent.com/quangdang46/fast_file_search/main/install.ps1 | iex

# From source — see [Building from source](#building-from-source)
cargo build --release -p ffs-cli
./target/release/ffs --version
```

The installers detect platform, fetch the matching release binary, verify SHA-256 sidecar, and atomically install to `~/.local/bin/ffs`. MCP server configs are auto-detected for Claude Code, Codex, Cursor, Windsurf, VS Code, Gemini, OpenCode, and more.

### Supported platforms

Linux x86_64/aarch64, macOS x86_64/aarch64, Windows x86_64/aarch64

---

## Building from source

A bare machine needs three things. The default build enables the `zlob`
feature, and `zlob` is what pulls in the other two — so a missing Zig or
libclang fails the build late, after minutes of compiling dependencies.

| Tool | Why it is needed | Version |
|------|------------------|---------|
| Rust (via rustup) | The implementation language. `rust-toolchain.toml` pins stable plus `clippy`, `rustfmt`, `llvm-tools`, `rust-src`, `rust-analyzer`, which rustup installs automatically. | stable |
| Zig | Compiles `zlob`, the fast glob library behind the default `zlob` feature. The build fails without it. | **0.16.0** (pinned in CI) |
| libclang | `bindgen` — a build dependency of `zlob` — needs it to generate FFI bindings. | any recent version |
| A C linker (`cc`) | Links the final binary. | system default |

```bash
# Rust (all platforms) — https://rustup.rs
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
# Windows: download and run rustup-init.exe from https://rustup.rs

# Zig 0.16.0 — download the tarball/zip for your platform from
# https://ziglang.org/download/0.16.0/ and put it on PATH, e.g. Linux x86_64:
curl -LO https://ziglang.org/download/0.16.0/zig-x86_64-linux-0.16.0.tar.xz
tar -xf zig-x86_64-linux-0.16.0.tar.xz
export PATH="$PWD/zig-x86_64-linux-0.16.0:$PATH"
# macOS: `brew install zig` works too — check `zig version` prints 0.16.0.
# Windows: unzip zig-x86_64-windows-0.16.0.zip and add it to PATH.
zig version  # must print 0.16.0

# libclang
sudo apt-get install libclang-dev   # Debian / Ubuntu
sudo dnf install clang-devel        # Fedora / RHEL
sudo pacman -S clang                # Arch
xcode-select --install              # macOS (Xcode Command Line Tools)
# Windows: install LLVM from https://releases.llvm.org/download.html
# and set LIBCLANG_PATH to C:\Program Files\LLVM\bin
```

Then build:

```bash
make build            # cargo build --release --features zlob
./target/release/ffs --version
```

A first release build takes a while (tens of minutes on a small VM — most of
it is compiling dependencies); later builds are incremental.

### Bare machines: skip Zig and libclang

If you cannot install Zig or libclang, build without the default `zlob`
feature. Glob matching falls back to `globset` (pure Rust); everything else
is identical:

```bash
cargo build --release -p ffs-cli --no-default-features
./target/release/ffs --version
```

---

## Commands

| Command | What it does |
|---------|--------------|
| `find` | Fuzzy file-name search. Frecency-ranked, glob constraints, git-aware |
| `glob` | Match files by glob pattern (replaces shell `**`) |
| `grep` | Content search — plain / regex / fuzzy auto-detect |
| `multi-grep` | OR-logic multi-pattern literal search (Aho-Corasick; alias `multigrep`) |
| `read` | Token-budget aware file read (replaces `cat`) |
| `outline` | Structural outline of a file (functions, classes, top-level decls) |
| `symbol` | Exact + prefix lookup over the tree-sitter symbol index |
| `callers` | Find call sites of a symbol. Bloom-filter narrowed candidates |
| `callees` | Symbols referenced inside a symbol body |
| `refs` | Definitions + single-hop usages in one shot |
| `flow` | Drill-down envelope per definition (def + body + callees + callers) |
| `siblings` | Peers of a symbol in its parent scope |
| `deps` | A file's imports + files that depend on it |
| `impact` | Rank workspace files by change impact for a symbol |
| `index` | Build / refresh on-disk indexes (Bigram, Bloom, Symbol, Outline) |
| `map` | Workspace tree annotated with file count and per-directory tokens |
| `overview` | High-signal repo summary (languages, top symbols, entry-points) |
| `mcp` | JSON-RPC MCP server over stdio (replaces agent built-in tools) |
| `guide` | Embedded agent guide |

---

## Performance

### Engine dispatch (256-file fixture)

Single-threaded medians on Linux x86-64 (Criterion.rs, CI runner).

| Query type | Median |
|------------|--------|
| Symbol lookup (`worker_05_3`) | **143 ns** |
| Concept / NL query | **185 ns** |
| File path (`mod_03/file_2.rs`) | **1.7 µs** |
| Glob (`**/*.rs`) | **1.1 µs** |

### Bigram index

| Index size | 2-char query | 6-char query | 14-char query |
|-----------|--------------|--------------|---------------|
| 10 K files | 37 ns | 104 ns | 120 ns |
| 500 K files | 587 ns | 1.2 µs | 1.2 µs |

### Symbol index (1 K files)

| Operation | Median |
|-----------|--------|
| Index one Rust file (50 lines) | 105 µs |
| Exact symbol lookup | 142 µs |

### ffs vs rg (`grep -l` spawn benchmark)

Full-process wall-clock (startup + walk + search + output to `/dev/null`),
**3 rounds × 30 runs each**, hyperfine median, `--shell=none`.
Only counted as "ffs wins" when ffs won ALL 3 rounds.

| Repo | Files | Needle | ffs (ms) | rg (ms) | Ratio | 3-round |
|------|-------|--------|----------|---------|-------|---------|
| tokio | 852 | `poll` | **8.7** | 13.0 | 0.67 | ✅ ffs 3/3 |
| tokio | 852 | `async` | **8.3** | 13.4 | 0.62 | ✅ ffs 3/3 |
| tokio | 852 | `spawn` | **8.9** | 12.8 | 0.69 | ✅ ffs 3/3 |
| rust-lang | 706 | `Option` | **10.9** | 16.1 | 0.68 | ✅ ffs 3/3 |
| rust-lang | 706 | `Result` | **11.5** | 15.2 | 0.76 | ✅ ffs 3/3 |
| rust-lang | 706 | `unwrap` | **10.8** | 14.6 | 0.74 | ✅ ffs 3/3 |
| serde | 208 | `serde` | **7.5** | 9.9 | 0.76 | ✅ ffs 3/3 |
| serde | 208 | `derive` | **8.2** | 9.3 | 0.89 | ✅ ffs 3/3 |
| serde | 208 | `Serialize` | 9.4 | 9.0 | 1.04 | ❌ rg 3/3 |

**ffs wins 8/9 needles consistently (all 3 rounds each), 1.1-1.6x faster.**
ffs's bigram prefilter skips non-candidate files, giving a clear advantage
on repos with 200+ files and selective needles. rg wins when the needle
appears in nearly every file (e.g. `Serialize` in serde).

> **Methodology.** Criterion numbers from `bench-track` CI (ubuntu-latest).
> Spawn benchmark on macOS ARM64 (Apple Silicon, ffs 0.1.24, rg 15.2.0),
> `hyperfine --shell=none --warmup 3 --runs 30`, repeated 3 rounds.

---

## Architecture

```
┌─────────────────────────────────────────┐
│ Frontends                               │
│ ffs-cli / ffs-mcp (MCP) / ffs-c (C ABI) │
└────────────────────┬────────────────────┘
                     │ all surfaces share one core
                     ▼
┌─────────────────────────────────────────┐
│ Engine                                  │
│ ffs-engine - dispatch / ranking /       │
│              budget enforcement         │
└────────────────────┬────────────────────┘
                     ▼
┌─────────────────────────────────────────┐
│ Capability layer                        │
│ ffs-symbol - tree-sitter / bloom        │
│ ffs-grep - SIMD literal / regex         │
│ ffs-budget - token-aware reader         │
│ ffs-query-parser - query DSL            │
└────────────────────┬────────────────────┘
                     ▼
┌─────────────────────────────────────────┐
│ Core SDK - ffs-search (crates/ffs-core) │
│ fuzzy search / scan / file_picker       │
│ score / git / frecency / watcher        │
└─────────────────────────────────────────┘
```

---

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| `ffs index` is slow | First build — expected | One-time cost. Subsequent calls skip re-parse |
| Symbol queries return empty | Index stale (git HEAD changed) | Re-run `ffs index` |
| Fuzzy search unexpected results | Query too short (1 char) | Add more characters or path qualifiers (`src/`) |
| MCP server not responding | Server process exited | Keep `ffs mcp` running as background service |

---

## Limitations

| Edge case | Reality |
|-----------|---------|
| **Pre-built index required** | Run `ffs index` once per repo. Index auto-invalidates on HEAD changes |
| **16 languages** | Tree-sitter supports 16; non-listed languages fall back to text-only queries |
| **Frecency needs git** | Warm-up uses git touch history; without git, frecency starts cold |
| **MCP stdio only** | `ffs mcp` speaks JSON-RPC over stdio — no HTTP/WebSocket transport (yet) |

---

## FAQ

### Does ffs need a pre-built index?

Yes — run `ffs index` once per repo. The index is cached in `<repo>/.ffs/` and auto-invalidates on schema bumps, git HEAD changes, or significant file-count drift.

### Can I use ffs as a library from Rust?

Yes — all crates publish via `ffs-*`. The C ABI (`ffs-c`) is stable for foreign bindings (Python, Node.js, etc.).

### What's the difference between `ffs callers` and `ffs refs`?

`callers` lists call sites (who invokes a symbol). `refs` combines definitions and usages in one shot — both call sites and other references.

### Does ffs work on non-git directories?

Yes — it falls back to a full filesystem scan. Some features (frecency warm-up, cache invalidation) require git.

### MCP vs CLI — which should agents use?

Prefer `ffs mcp` for agent contexts — 15 tools via stdio JSON-RPC, no parsing required. Use CLI with `--format json` for one-shot queries.

---

<div align="center">
  <sub>One binary. All your code-search tools. <10ms warm.</sub>
</div>
