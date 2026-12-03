# Freehand Rust CLI Architecture (`freehand-rs`)

## 1. Why Rust (vs. TypeScript)

We evaluated TypeScript (Node/Bun + Ink) vs. Rust (`tokio` + `reqwest` + `ratatui` + `crossterm`):

1. **Cold startup & `freehand mcp` speed:** Freehand accesses MCP servers via `freehand mcp call` inside `bash` loops. Rust starts in ~5–10 ms vs. 150–400 ms (Node/Ink), eliminating per-call harness friction.
2. **macOS & POSIX correctness:** Most critical 0.1.0 bugs are systems bugs—process-group cleanup (`SIGTERM`→`SIGKILL` to `-pgid`), `flock(2)` concurrency, atomic `fsync` writes, abortable streaming sockets without mutex deadlocks, RAII terminal/mouse-tracking teardown (`Drop` even on panic), and Unix-socket MCP daemons. Rust + `tokio` + `libc`/`nix` handle all of these deterministically.
3. **Zero-flicker TUI & CJK/IME width:** Ink/React has well-known flicker, broken scrollback, and CJK width issues in long agent sessions. `ratatui` + `crossterm` + `unicode-width` + `unicode-segmentation` gives full control over event-driven rendering (0 FPS when idle), virtualized scrollback, smooth macOS window resize, and exact CJK/emoji cell layout.
4. **Type safety & single-binary distribution:** `serde` + exhaustive enums eliminate dynamic-typing bugs (`bool`-as-`int`, missing `tool_call.index`, schema mismatches across 3 provider APIs). `cargo build --release` yields a single standalone Mach-O binary (`arm64` / `x86_64`) with zero Python/Node/venv runtime dependencies.

---

## 2. Target Crate & Module Layout

Single Cargo package (`freehand`, binary name `freehand`, library `freehand` for clean integration testing):

```text
Cargo.toml
src/
  main.rs                 # Thin entrypoint, panic hook + tokio runtime + exit codes
  lib.rs                  # Library root re-exporting core modules for tests
  cli.rs                  # clap CLI definition & subcommand dispatch
  fs_util.rs              # Atomic write (NamedTempFile + fsync + persist), flock guards, path canonicalize
  config.rs               # ~/.freehand/config.json (round-trip preserving unknown keys), presets, gateway routing, trust
  auth.rs                 # auth.json (0600), locked OAuth2+PKCE ChatGPT login/refresh, API key resolution
  prompt.rs               # Verbatim prompt.md, dynamic {transcript_path}/{image_part}, interactive/progress notes, context_block
  bash.rs                 # macOS-first POSIX bash executor (process group, PATH preservation, SIGTERM->SIGKILL, bounded UTF-8 capture)
  transcript.rs           # Native-format editable transcript.json, SHA-256 adoption, tail preservation, safe rollback & auto-recovery
  meter.rs                # Built-in pricing table + tiered long-context pricing + cached models.json + status line
  providers/
    mod.rs                # Provider trait, unified streaming events, retry/backoff (429/5xx/Retry-After/capped), cross-API convert()
    sse.rs                # BOM-safe SSE parser
    responses.rs          # OpenAI Responses (HTTP SSE + tokio-tungstenite WS + response.steer + HTTPS fallback)
    anthropic.rs          # Anthropic Messages (pure reqwest SSE, capability-gated adaptive thinking, grouped tool_results, caching)
    chat.rs               # OpenAI-compatible Chat Completions (16 presets + Ollama/vLLM/custom, fixed tool-call merge, role alternation)
  agent.rs                # ReAct loop (headless + interactive + mid-turn queue/steer + cancel + incremental checkpoints + journal)
  calltrace.rs            # Lossless content-addressed trace (~/.freehand/trace/<id>) with memoized blob hashing & --verify
  compaction.rs           # Opt-in rolling compaction with CJK-aware token estimation
  session.rs              # Session lifecycle, fast session.json listing, fork, locked trash, bounded auto_title, md/html export
  snapshots.rs            # Per-workdir private git snapshots with turn finish(), expanded ignores, conflict detection, diff/undo/rewind
  hooks.rs                # User-only lifecycle hooks (on_session_start, pre_bash, post_bash, post_turn) in process groups
  mcp.rs                  # MCP client (stdio, Streamable HTTP, locked persistent Unix-socket daemon)
  commands.rs             # 22 built-in slash commands + .freehand/commands/*.md + skills (Unicode whitespace splitting)
  stats.rs                # Usage statistics across Freehand, Codex (~/.codex/sessions), and Claude Code (~/.claude/projects)
  clipboard.rs            # macOS clipboard text & image (PNG/TIFF/JPEG/Finder furl) + OSC 52 fallback + macOS notifications
  tui/
    mod.rs                # RAII TerminalGuard, event-driven tokio::select! loop, suspend/resume, external $EDITOR helper
    theme.rs              # Non-blocking theme detection (macOS AppleInterfaceStyle, COLORFGBG, async OSC 11/DEC 2031)
    markdown.rs           # pulldown-cmark + syntect streaming Markdown renderer (nested fences, lists, tables)
    scrollback.rs         # Virtualized scrollback buffer, incremental SIGWINCH reflow, search (Ctrl-F), turn jump (Alt-Up/Down)
    input.rs              # Multi-line Unicode/grapheme editor, Emacs/Vi modes, collapsed paste/image tokens, history (Ctrl-R)
    picker.rs             # Filterable modal pickers (/model, /resume, /theme, /skills, /mcp) with bracketed paste
    file_index.rs         # Async background @ file completion (git ls-files / walk)
    app.rs                # Full interactive TUI state machine wiring Agent, Snapshots, Commands, !cmd, Esc-Esc rewind, Ctrl-O
tests/
  unit_and_integration... # Comprehensive offline unit, mock HTTP/WS server, real macOS POSIX, MCP, snapshot, and PTY E2E tests
```

---

## 3. Recommended Dependencies (Lean, Mature, Pure-Rust TLS)

- Async & HTTP/WS: `tokio` (`full`), `tokio-util` (`CancellationToken`), `reqwest` (`rustls-tls`, `stream`, `json`, `gzip`, `brotli`), `tokio-tungstenite` (`rustls-tls-webpki-roots`), `futures-util`, `http`, `url`
- CLI & Serialization: `clap` (`derive`), `serde`, `serde_json`, `sha2`, `hex`, `base64`, `chrono`, `uuid`, `tempfile`, `fs2` (or `libc::flock`), `libc`, `dirs`, `glob`, `regex`, `shell-words`
- TUI & Text: `ratatui`, `crossterm` (`event-stream`), `pulldown-cmark`, `syntect` (with `default-fancy` / `onig`-free regex engine `regex-fancy` so macOS builds need zero C Oniguruma dependency!), `unicode-width`, `unicode-segmentation`
- Error handling: `anyhow`, `thiserror`
- Dev/Test: `wiremock` or raw `tokio::net::TcpListener` fake HTTP/WS servers, `portable-pty` (for real macOS PTY E2E tests!)

> **Important build note for macOS:** Use `rustls` (not OpenSSL) and `syntect`'s `regex-fancy` (not Oniguruma C FFI) so `cargo build` and `cargo test` require **zero external C libraries** on both Apple Silicon and Intel Macs!

---

## 4. Compatibility Contract with Existing `~/.freehand/`

Must interoperate cleanly with existing user setups:
- Reads and writes `~/.freehand/config.json` (preserving unknown fields like `connections`, `active_connection`, `model_options`, `gateway`, `projects`, `hooks`, `mcp_servers`, `compaction`, `shell_environment_policy`).
- Example real-world multi-family gateway config that MUST work seamlessly out of the box:
  ```json
  {
    "gateway": {
      "api_base": "http://127.0.0.1:4000/v1",
      "anthropic_api_base": "http://127.0.0.1:4000",
      "api_key_env": "GATEWAY_API_KEY"
    },
    "model": "vendor/claude-opus-5.5",
    "reasoning_effort": "high",
    "model_options": {
      "vendor/claude-opus-5.5": { "context_window": 1000000, "max_output_tokens": 64000 }
    }
  }
  ```
- Reads/writes `~/.freehand/auth.json` (`0600`), `~/.freehand/models.json`, `~/.freehand/history`, `~/.freehand/sessions/<id>/`, `~/.freehand/trace/<id>/`, `~/.freehand/snapshots/`, `~/.freehand/trash/`.
- Headless `--json` output matches `JSON_SCHEMA = 1`.

---

## 5. Verification & Acceptance Criteria (macOS First)

Before declaring completion, ALL of the following MUST pass on macOS:
1. `cargo fmt --check` passes cleanly.
2. `cargo clippy --all-targets -- -D warnings` passes with ZERO warnings.
3. `cargo test` passes 100% offline (zero real external API calls), covering:
   - Paper invariants (verbatim prompt, single `bash` tool, optional `description`, model-controlled `timeout_s`, native `transcript.json` self-edit + mid-turn tail preservation + safe 400/422 rollback without dropping user message, status meter).
   - All 3 providers (OpenAI Responses HTTP SSE + WS `response.steer` + WS→HTTPS fallback, Anthropic Messages SSE + grouped `tool_result` + capability-gated thinking, OpenAI Chat Completions + Ollama/local gateway compat + fixed tool-call merge + role alternation + `finish_reason: "error"`).
   - Retries (429 with/without `Retry-After`, 5xx, capped backoff, instant `CancellationToken` abort).
   - Real macOS POSIX `bash` tests (Homebrew/user `PATH` preserved, `SIGTERM`→`SIGKILL` process-group cleanup with zero orphaned grandchildren, backgrounded `&` child does not hang, UTF-8 safe truncation, NUL stripping).
   - Real `flock` concurrency, atomic writes, hooks in both headless & interactive modes with true `workdir`, snapshots (`checkpoint` + `finish` + `diff` + `undo` + conflict check), MCP (stdio + Streamable HTTP + persistent Unix-socket daemon), `calltrace --verify`, `sessions`, `stats`, `doctor`, `gc`, `export` (md + html).
   - Real PTY end-to-end tests on macOS (startup latency, TUI clean teardown with zero leaked mouse/paste escape sequences, slash commands with tab/newline args, CJK text width/wrapping, headless `-p` + `--json`).
4. `cargo build --release` succeeds and the compiled `target/release/freehand` binary passes live CLI smoke tests (`--version`, `--help`, `doctor`, `check`, `sessions list`, mock-server `-p --json` end-to-end run).
