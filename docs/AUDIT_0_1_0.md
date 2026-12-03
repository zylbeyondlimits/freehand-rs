# Freehand 0.1.0 / 0.1.1 Audit & Rewrite Checklist

Audited against `microsoft/FreeHand` (`0.1.0` -> `0.1.1`, commit `b185820`) plus open GitHub issues/PRs (`#9`, `#11`, `#12`, `#15`, `#16`, `#19`, `#24`).

Every item below MUST be addressed and verified by automated tests in the Rust CLI rewrite (`freehand-rs`).

---

## 1. Process, Shell Execution & macOS POSIX Defects

1. **macOS `bash -lc` invokes ancient Bash 3.2 & lets `/usr/libexec/path_helper` clobber `PATH`:**
   - Original: `agent.py:1498,1502` (`[shell, "-lc", cmd]`), `inputs.py:234` (hardcoded `["bash", "-lc", command]`).
   - On macOS, `/bin/bash` is Bash 3.2 (2007), login `bash -lc` ignores `~/.zshrc`/`~/.zprofile`, and `/etc/profile` calls `/usr/libexec/path_helper -s` which reorders `PATH` (pushing `/opt/homebrew/bin`, `uv`, `nvm`, `cargo`, active venvs behind `/usr/bin`).
   - **Fix:** Prefer modern bash (`/opt/homebrew/bin/bash`, `/usr/local/bin/bash`, then `/bin/bash`, fallback `/bin/sh`), and preserve the inherited/user `PATH` cleanly on macOS (e.g. avoid `path_helper` clobbering user `PATH`, prepend/preserve user PATH while honoring `shell_environment_policy`).
2. **Immediate `SIGKILL` without `SIGTERM` + uncaught `PermissionError` (`EPERM`) + unbounded `wait()`:**
   - Original: `agent.py:798,1510-1529` sends `SIGKILL` immediately (leaving `.git/index.lock` and temp files), misses `PermissionError` in `KeyboardInterrupt`/`TimeoutExpired`, and calls `p.wait()` with no timeout.
   - **Fix:** Spawn child in its own process group (`setpgid(0, 0)` / `setsid`). On timeout or cancel, send `SIGTERM` to `-pgid`, wait a short grace period (e.g. 1s, configurable), then send `SIGKILL` to `-pgid`, ignoring `ESRCH`/`EPERM`, and reap with a bounded timeout.
3. **`!command` shell escape hangs on backgrounded children & OOMs on large output:**
   - Original: `inputs.py:234-250` buffers unbounded chunks in RAM and hangs on `proc.stdout.read1()` if a background child (`server &`) inherits the stdout pipe FD.
   - **Fix:** Stream to a temp/session file or bounded ring buffer (hard cap), run in own process group, close/timeout cleanly after shell exits so inherited FDs never hang the CLI.
4. **`tool_bash` TOCTOU file growth race, UTF-8 bisection, NUL/control leak, silent `mkdir`:**
   - Original: `agent.py:1489,1540-1548` silently `mkdir -p`s nonexistent `workdir`, reads `size - 2_000_000` racing with detached writers, can bisect UTF-8 multi-byte chars, and passes raw NUL bytes into `transcript.json`.
   - **Fix:** Validate `workdir` exists (clear error if missing), read bounded head + tail using UTF-8 boundary alignment (`from_utf8_lossy` / char boundary scan), strip/escape NUL bytes, middle-truncate cleanly to `tool_output_max_chars`.
5. **Hooks leak orphaned grandchildren, block Ctrl-C, and re-read `config.json` per call:**
   - Original: `hooks.py:30,60-63` lacks process-group isolation, ignores `Agent.cancel()`, and reloads config every bash call.
   - **Fix:** Run hooks in isolated process groups with cancel token + `SIGTERM`->`SIGKILL` timeout; cache/reload config cleanly.
6. **Headless mode attaches hooks & renderer with wrong `workdir` (`/app`) and drops events on cancel:**
   - Original: `ui.py:3036-3042,3063-3068` reads `workdir` before `load_config()`, skips `post_turn` hooks, doesn't catch `SessionBusy`, and omits final `--json` result on Ctrl-C.
   - **Fix:** Resolve `workdir` after session config load; wire all hooks (`on_session_start`, `pre_bash`, `post_bash`, `post_turn`) in headless mode too; emit structured final `--json` event even on cancel/error; return clean exit codes (`0`, `1`, `2`, `130`).
7. **Unbounded output file reads in `export` and live TUI tail (`Ctrl-O`):**
   - Original: `export.py:170`, `ui.py:603,1608-1616` read entire multi-hundred-MB `log/outputs/tNNN_cK.txt` every 0.5s.
   - **Fix:** Seek and read only bounded head/tail slices (e.g. last 64 KB for live tail, bounded preview for export) using event/mtime checks, not 0.5s full-file polling.
8. **Boolean accepted as integer (`timeout_s`, `context_window`, etc.):**
   - Original: `agent.py:395,1350`, `compaction.py:96`, `providers.py:937`, `session.py:358`.
   - **Fix:** Rust's strict serde typing automatically prevents `bool` from deserializing as `u64`/`usize`, and validates `timeout_s` in `1..=86400`.

---

## 2. Transcript Self-Editing, Context & Recovery Defects

9. **Non-atomic / colliding `.tmp` writes without `fsync`:**
   - Original: `agent.py:336-341` uses fixed `.tmp` suffix without `fsync`; `ui.py:1979,2035`, `session.py:619`, `snapshots.py:112` do direct `write_text()`.
   - **Fix:** Central atomic writer (`tempfile::NamedTempFile` in target dir -> `write_all` -> `sync_all` -> `persist`) used everywhere (`transcript.json`, `config.json`, `auth.json`, `session.json`, `meta.json`, `messages.json`, `snapshots.json`).
10. **HTTP 400 revert of edited transcript silently deletes user's new message & completed turns:**
    - Original: `agent.py:1708-1716` blindly restores pre-turn `last_good.json`, wiping user messages submitted via `/context` + `submit()` or mid-turn completed tool outputs; also misses HTTP `422`.
    - **Fix:** Snapshot `last_good` **after** each accepted user message and after each completed turn; when reverting a bad edit on HTTP `400` or `422`, restore the pre-edit snapshot while preserving any newly appended user prompt / current-turn tool results, and inject clear error feedback.
11. **`load_state()` rejects bare JSON array transcripts & crashes on missing/corrupt `last_good.json`:**
    - Original: `agent.py:1074-1079`.
    - **Fix:** Accept both `{"items": [...]}` and bare `[...]` consistently in both initial load and mid-turn reload; gracefully fall back if `last_good.json` is missing/corrupt instead of panicking.
12. **Corrupt JSON edit syncs `transcript_sha` to corrupt bytes:**
    - Original: `agent.py:1015-1018` leaves corrupt JSON on disk if interrupted before next save.
    - **Fix:** Immediately rewrite valid `transcript.json` (or restore last valid version) upon detecting malformed JSON and emit error feedback to the model.
13. **Turn counter inflated & `max_turns` burned on internal retries:**
    - Original: `agent.py:1682` increments `turn` before recovery `continue`s (compaction, revert, repair, image strip, reasoning strip, empty reply).
    - **Fix:** Track internal recovery attempts separately from logical model turns so `max_turns` and the status meter reflect real turns accurately.
14. **Mid-turn crash loses executed tool outputs:**
    - Original: `agent.py:1786-1825` only saves `transcript.json` after all parallel bash calls complete.
    - **Fix:** Checkpoint `transcript.json` after each completed tool call (while still preserving mid-turn user/model edits properly).
15. **CallTrace corruption & O(N) re-hashing + CJK compaction underestimation:**
    - Original: `calltrace.py:78-79,96,101` indexes truncated JSONL lines and re-hashes every transcript item including multi-MB images on every request; `compaction.py:111-123,148-161` underestimates CJK tokens by 6-8x and jams on missing call IDs.
    - **Fix:** Validate complete JSON lines on trace load; memoize per-item blob hashes so unchanged prefix items aren't re-hashed every turn; use CJK-aware token estimation (e.g. ~1.5 chars/token for CJK/non-ASCII, ~4 chars/token for ASCII); handle missing/null tool-call IDs safely in compaction.

---

## 3. Provider, Streaming, Gateway & Retry Defects

16. **HTTP 429 never retried without specific error codes / `Retry-After`, and uncapped backoff:**
    - Original: `agent.py:1270-1273,658` drops Gemini/OpenRouter/DeepSeek/Groq/LiteLLM 429s immediately and allows unbounded `0.2 * 2^attempt` sleep.
    - **Fix:** Retry ALL HTTP 429, 408, 409, 5xx (500, 502, 503, 504, 529), and transient network/stream drops; honor `Retry-After` (seconds or HTTP-date); cap exponential backoff (e.g. max 60s + jitter); enforce `retry_budget_s` and cancellation during backoff sleep!
17. **Ollama / local / OpenAI-compatible gateway failures (incl. GitHub Issue #9):**
    - Original: `providers.py:648-705,776-780,864-900,979-1010`:
      - Injects vendor-specific `reasoning_effort`/`thinking` fields on `localhost` Ollama/vLLM/LM Studio based solely on model slug.
      - Narrow `stream_options` fallback misses HTTP 422 / generic errors.
      - Appends consecutive `role: "user"` messages (`[harness]` status line + `progress_updates` reminder) and `user` immediately after `tool`, violating strict chat templates (Ollama/Llama/Gemma/vLLM/Mistral).
      - Streaming tool-call merging breaks when `index` is missing (splits calls) or repeated as `0` with distinct IDs (concatenates `bashbash`).
      - Sends `"tools": []` when empty (rejected by Gemini/gateways).
      - Ignores `finish_reason: "error"` (OpenRouter mid-stream failures).
      - Forces required `bash.description` parameter (hurts local models).
      - `progress_updates` breaks local/Ollama models (Issue #9).
    - **Fix:** Fix ALL seven cleanly: gate vendor reasoning params by known vendor host/provider (not blind localhost slug matching, while still allowing explicit `request_extra` / `model_options`); fall back from `stream_options` on any 400/422; normalize message role alternation cleanly for Chat Completions (merge consecutive user/harness notes, bridge `tool` -> `user` when required); key streamed tool calls robustly by `(id, index)` transitions; omit `"tools"` when empty; treat `finish_reason == "error"` as an error; make `bash.description` optional; disable `progress_updates` by default on local/Ollama endpoints (and allow opting in/out via config).
18. **Anthropic provider compatibility & connection pooling defects:**
    - Original: `providers.py:1052-1053,1154,1241-1316` unconditionally uses beta streaming + `eager_input_streaming` + `adaptive` thinking + `max_tokens: 128000` (breaking older Claude models & Bedrock/Vertex/LiteLLM/custom proxies), ignores `effort: none/off`, requires API key even for `auth: none`, emits separate `user` messages per parallel `tool_result`, reconstructs HTTP/TLS client every single request, and monkey-patches `httpx`/`httpcore` internals; ignores `request_extra` on both Anthropic and Responses; Responses breaks non-reasoning models (`gpt-4o`/`gpt-4.1`) by always sending `reasoning`/`include`.
    - **Fix:** Pure `reqwest` pooled HTTP client with native SSE parsing and `CancellationToken`; gate adaptive thinking & beta headers/params on model capability + gateway compatibility; group parallel `tool_result` blocks into ONE `user` message; support `effort: none/off` and `auth: none`; merge `request_extra` across ALL 3 providers; only send `reasoning`/`include` on reasoning-capable Responses models.
19. **WebSocket client deadlocks, leaks & partial-chain accounting bugs:**
    - Original: `wsclient.py:57,93-94,104,108-124,148-151,181-202` + `providers.py:324,434-436`: `_send_lock` deadlock on `close()`/`cancel()`, TLS socket leak, userinfo leaked in `Host` header, `JSONDecodeError` skips HTTPS fallback, steered chain loses response #1 usage/cost if response #2 drops.
    - **Fix:** Async `tokio-tungstenite` with `tokio::select!` cancellation (zero mutex deadlock!), safe URL host header without credentials, fallback to HTTPS on ANY WS/protocol/JSON/close error before output commit, account each completed WS response immediately as it finishes.
20. **SSE, gateway routing, pricing & CLI flag bugs:**
    - Original: `providers.py:71-91,601,1539-1542`, `session.py:176-181,222-234`, `agent.py:179-191,1341`, `cli.py:67,1016,1120,1141`, `ui.py:2886-2892`.
    - **Fix:** Strip UTF-8 BOM in SSE parser; only parse SSE when `Content-Type` is `text/event-stream` (not `text/plain` errors); fix `responses_to_chat` assistant/tool adjacency; make `gateway_route` case-insensitive and route non-OpenAI/non-Claude models (DeepSeek/Qwen/Kimi/Grok/Llama) intelligently (`openai-chat` vs `openai-responses` based on model/config); preserve user's `/effort` across `/model` switches unless incompatible; normalize date suffixes in `base_model()`; load `models.json` pricing once into memory; deduplicate `/v1/models` fetch; support `--effort none|off|low|medium|high|xhigh|max`; allow `--provider` to inherit `api_base`/`model` from `config.json`; allow LAN `http://` endpoints.

---

## 4. TUI, CLI & macOS Terminal Defects

21. **OSC 11 startup theme detection stalls 200ms, drops user type-ahead, leaks escape garbage (Issue #11 / PR #15):**
    - Original: `style.py:66-94`, `terminal_theme.py:33-58,118-123`.
    - **Fix:** Non-blocking theme detection (check `COLORFGBG` / macOS `defaults read -g AppleInterfaceStyle` immediately + optional async OSC 11 / DEC mode 2031 handled inside the TUI event parser without ever swallowing user keystrokes or leaking late escape replies on exit).
22. **30-60 FPS idle redraw loops & leaked daemon threads:**
    - Original: `tui.py:737-746,845-856`, `ui.py:1579,1608-1616`.
    - **Fix:** Strictly event-driven `tokio::select!` TUI loop; redraw ONLY on input events, agent events, resize, or active animation/spinner ticks (at reasonable cadence like 10-15 FPS while spinning, 0 FPS when idle!). Clean structured task shutdown on exit.
23. **O(N²) `SIGWINCH` reflow freezes & unbounded scrollback / broken selection copy:**
    - Original: `tui.py:246-247,310,378,394-402,412-498`.
    - **Fix:** Bounded/virtualized scrollback buffer with incremental/viewport-focused reflow on terminal resize (smooth corner-drag resize on macOS!), preserve indentation on clipboard copy (no destructive `dedent`), don't overwrite the last visible text line with the scroll indicator banner.
24. **Alternate screen / mouse tracking / bracketed paste left dirty on exit or crash:**
    - Original: `tui.py:125-149,1052-1056`, `ui.py:1589-1597`.
    - **Fix:** RAII `TerminalGuard` (`Drop`) + panic hook that unconditionally disables mouse capture, disables bracketed paste, shows cursor, leaves alternate screen, and disables raw mode. Proper `SIGTSTP`/`SIGCONT` (`Ctrl-Z`/`fg`) suspend/resume handling.
25. **`/context` runs `$EDITOR` in raw mode without suspending TUI:**
    - Original: `ui.py:2360-2371`.
    - **Fix:** Share a single `run_in_external_terminal()` helper between `Ctrl-G` and `/context` that cleanly leaves raw mode & alt-screen, runs `$EDITOR` (with safe shell-word splitting), then re-enters alt-screen and triggers full repaint.
26. **Slash commands fail on Tab/Newline args & `/copy` extra whitespace (PR #24):**
    - Original: `ui.py:1689,2235,2664`, `usercommands.py:70`, `inputs.py:151`.
    - **Fix:** Parse command name and arguments uniformly via Unicode whitespace splitting across built-in commands, custom `.md` commands, and skills; `.trim()` sub-arguments like `/copy code 2`.
27. **macOS clipboard, image handling, Unicode/CJK width & Vi mode conflicts:**
    - Original: `inputs.py:174,187-202`, `ui.py:1415,1443,1450,1676-1680,1877,2471`, `tui.py:384-391,860,1135,1396-1400,1566-1575`, `style.py:25-41`.
    - **Fix:**
      - macOS clipboard image paste supporting PNG, TIFF, JPEG, AND Finder-copied image file URLs (`furl`), checking file size cap before reading, proper escaping in `osascript`, checking `sips` exit code, single read/base64 encode, pruning raw bytes after send!
      - True `unicode-width` + `unicode-segmentation` grapheme handling (including CJK Extension B-G, emoji ZWJ, fullwidth ASCII), guarding `width == 0`, preventing 2-cell char column overflow.
      - Support bracketed paste in modal pickers (`/model`, `/resume`); don't break Vi visual-block `Ctrl-V` in normal mode; expand paste tokens before writing history; don't silently clobber clipboard on `/login`; properly escape macOS turn notification strings and catch subprocess errors.
28. **Synchronous `@` file scan freezes UI, fragile Markdown fences & `!cmd` queue desync:**
    - Original: `inputs.py:57-81`, `ui.py:584-589,716-727,1264-1267,1777,2692`, `tui.py:527-535`.
    - **Fix:** Run `@` file indexing (`git ls-files` / walk) asynchronously on a background Tokio task; use `pulldown-cmark` for real Markdown parsing (nested backtick/tilde fences, multi-paragraph lists/blockquotes); keep `!cmd` queued notifications separate from user-queued messages so `↑` take-back never desyncs; run `pbcopy` asynchronously with bounded OSC 52 fallback.

---

## 5. Session, Concurrency, Snapshots, Hooks & MCP Defects

29. **CLI never calls `Snapshots.finish()`, breaking conflict checks & undo:**
    - Original: `ui.py:1899-1971,2090-2153`, `snapshots.py:186-189`.
    - **Fix:** Always record `finish(commit, end)` under lock after every CLI turn; handle `SnapshotError` gracefully in UI without crashing.
30. **Snapshot bloat, slowness & fragile `alternates` object borrowing:**
    - Original: `snapshots.py:29-30,123-154,241,251`.
    - **Fix:** Expand default excludes (`target/`, `node_modules/`, `build/`, `dist/`, `.next/`, `Pods/`, `DerivedData/`, `.venv/`, `__pycache__/`, `.git/`), enforce size limits on BOTH tracked and untracked files, avoid creating throwaway commits just to compute `diff()`, avoid fragile cross-repo `alternates` links that break on `git gc`.
31. **Rewind / `messages.json` / HTML export image mapping desync & unlocked `interrupted()`:**
    - Original: `ui.py:1905,1913-1925,2057`, `export.py:290`.
    - **Fix:** Key messages/checkpoints/images by stable turn/message ID (not brittle array-length offset); save images only on accepted submit; run `interrupted()` under `session.lock` after awaiting pending checkpoint task.
32. **Cross-process lock contention & races:**
    - Original: `control.py:370-381`, `auth.py:113-124,378-412`, `session.py:596-611`, `cli.py:573,925`.
    - **Fix:** Lock `auth.json` across `login()`, `logout()`, and token refresh; handle corrupt `auth.json` gracefully; hold `session.lock` across `trash`/`rm`/`gc` checks.
33. **O(N × transcript) session listing, macOS `/tmp` vs `/private/tmp` symlink mismatch & runaway `auto_title`:**
    - Original: `session.py:488-507,631-667,757,887`, `cli.py:579`.
    - **Fix:** Store short title + first-message preview in `session.json` so `sessions list` never parses multi-MB `transcript.json` files; use `std::fs::canonicalize()` when matching `cwd` on macOS; run `auto_title` with NO tools and strict bounded timeout/retries; handle unreadable `AGENTS.md`/`CLAUDE.md` cleanly.
34. **MCP client process leaks, SSE hangs & daemon startup races:**
    - Original: `mcp.py:77,121-132,154-191,222-229,295-366,418`.
    - **Fix:** Process-group spawn + `SIGTERM`->`SIGKILL` + `wait()` reap for stdio MCP; overall request deadline (not reset by notifications); Streamable HTTP stops reading SSE as soon as matching JSON-RPC response arrives, case-insensitive `Content-Type`, sends HTTP `DELETE` for `Mcp-Session-Id` on close; file-locked persistent Unix-socket daemon startup, monotonic timers, auto-restart dead child, `std::env::current_exe()` for self-spawn, clean up temp media dirs.

---

## 6. Packaging, Startup Latency & Clean CLI Decoupling

35. **Slow startup & heavy Python dependency chain -> Instant native Rust binary:**
    - Single compiled Mach-O binary (`arm64` / `x86_64` on macOS, plus Linux), `<15ms` cold start, no Python/uv/PyInstaller/venv runtime required, solves Issue #19 (Intel Mac) cleanly too.
36. **Decouple CLI from Web Workbench & Electron Desktop:**
    - Pure CLI crate with zero web server / Electron / sqlite workbench bloat, while staying 100% compatible with `~/.freehand/` on-disk layout (`config.json`, `auth.json`, `models.json`, `history`, `sessions/`, `trace/`, `snapshots/`, `trash/`), preserving unknown JSON keys on read-modify-write!
37. **CLI Feature Parity Checklist:**
    - Modes: Interactive TUI (`freehand ["first msg"]`, `-c`, `--resume [ID]`, `--fork`, `--model`, `--effort`, `--provider`, `--api-base`, `--api-key-env`), Headless (`-p TASK` / `-p -`, `--json` schema v1, `-c -p`, `--resume ID -p`).
    - Subcommands: `login`, `logout`, `status`, `models` (`--provider`, `--sync`), `sessions` (`list`/`export`/`rm`), `trace` (`--request`/`--verify`), `skills`, `mcp` (`list`/`add`/`remove`/`tools`/`call`/`_daemon`), `stats` (Freehand + Codex + Claude Code), `doctor`, `gc`, `check`, `version`.
    - Interactive TUI: Streaming Markdown + syntax highlighting, collapsible bash runs (`Ctrl-O`), reasoning display (`/thinking`), meter bar, all 22 slash commands (`/diff`, `/undo`, `/copy`, `/fork`/`/branch`, `/context`, `/thinking`, `/export`, `/new`/`/clear`, `/resume`, `/rename`, `/status`, `/quit`/`/exit`, `/model`, `/effort`, `/usage`, `/login`, `/logout`, `/mcp`, `/skills`, `/theme`, `/vim`, `/mouse`, `/help`), custom commands (`.freehand/commands/*.md`, `~/.freehand/commands/*.md`, `/init`, `/review`, `$ARGUMENTS`), skills (`.agents/skills`, `.freehand/skills`), `!`/`!!` shell escape, async `@` file mentions, `/` menu, collapsed paste & image tokens, macOS clipboard image paste (`Ctrl-V`), `Ctrl-G` & `/context` `$EDITOR`, `Ctrl-R` history, `Ctrl-F` search, `Alt-↑/↓` jump, `Alt-P` model picker, `Esc`/`Ctrl-C` cancel, `Esc Esc` rewind, mid-turn message queue + `↑` take-back, Emacs/Vi modes, non-blocking theme detection, macOS notifications.
