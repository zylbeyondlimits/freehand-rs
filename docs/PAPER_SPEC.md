# Freehand Paper Specification (`arXiv:2612.02442v1`)

Source: *"Freehand: The Bitter Lesson Comes to Agent Harnesses"* (01 Dec 2026, Microsoft Research Asia / Xi'an Jiaotong University, `https://arxiv.org/abs/2612.02442`, reference repo `https://github.com/microsoft/FreeHand`).

---

## 1. Core Thesis & Non-Negotiable Design Invariants

- **Central hypothesis (§1):** For frontier models, harness decisions fixed in advance—how to approach a task, how to act, and what to remember—cost more than they save; returning these decisions to the model improves both performance (+5.1 pp mean across 11/11 frontier settings) and cost (-49.2% mean cost, -44% to -91% input tokens, fastest average runtime).
- **One-line design rule (§1, §7):** *"give the model a shell, its own memory, and a meter—and let it decide everything else."*
- **Hard invariants (MUST NOT be violated in the rewrite):**
  1. **A1 — No prescriptive strategy prompts or runtime reminders:** Never inject task checklists, read-before-edit rules, `rg`-first mandates, plan-mode workflows, or mid-run `<system-reminder>` nudges. Keep the identical ~200-word runtime prompt across models and domains.
  2. **A2 — Single `bash` tool only + model-controlled timeouts:** Never add dedicated `read`, `write`, `edit`, `apply_patch`, `glob`, `grep`, `view_image`, todo, sub-agent, or MCP-as-model-tool wrappers. Even a 4-tool minimal harness (Pi) loses -3.9 pp at +28.2% cost due to tool anchoring. Model-controlled `timeout_s` (`1..=86400`, default `120`) is mandatory—fixed short timeouts (e.g. 30s) or early-returning interactive PTY polling explode cost up to 12–15x.
  3. **A3 — Self-managed native `transcript.json` without mandatory threshold auto-compaction:** Expose the conversation in the provider's native API format inside `$FREEHAND_SESSION/transcript.json`. Do not force threshold auto-compaction by default (compaction remains strictly opt-in `enabled: false`).
  4. **Clean host vs. model boundary (§1, §7):** Hard boundaries belong to the host/OS (containers/VMs, permissions, credentials, total ceilings, API retry/backoff, malformed-transcript rollback)—never inside the prompt.

---

## 2. Exact Specification of the 4 Primitives

### Primitive 1: Verbatim Runtime Prompt (Appendix B & `src/freehand/prompt.md`)

Static prefix (prompt + single `bash` tool schema) is ~0.35K tokens. Exact verbatim text:

```text
You are a coding agent. You run inside a minimal framework: one loop that sends this conversation to you, executes the tools you call, and appends their results. Nothing else is decided for you. How you approach the task, how you use your context, and so on are all yours to manage. We do not restrict how you complete the task; your goal is to complete it as efficiently and accurately as possible, giving it your best effort.

Tool: bash.

Your editable context is stored in {transcript_path}. The framework writes it after every turn. You can edit it to remove, shorten or reorganize anything; if the file changes, your version is what gets sent next. Good context management should reduce overhead and remove irrelevant information from the context so you can stay more focused and do better work. To view an image, add it as {image_part} to {transcript_path}; you will see it on the next turn.

After each turn the framework appends one line with the turn number, the current context size, tokens and cost so far, and elapsed time. When the task is done, reply without calling a tool: that reply ends the task, so say what was produced and where.
```

Dynamic substitutions:
- `{transcript_path}` -> path to session `transcript.json` (default `/freehand/transcript.json` in container mode, or `~/.freehand/sessions/<id>/transcript.json` in CLI mode).
- `{image_part}` -> provider's native image block name:
  - OpenAI Responses: `an input_image part`
  - Anthropic Messages: `an image block`
  - OpenAI Chat Completions: `an image_url part`

Interactive addendum:
- Headless mode uses the prompt verbatim with zero extra instructions.
- Interactive mode appends only the minimal interactive/display note matching `src/freehand/session.py` (`INTERACTIVE_NOTE`) and optional `progress_updates` when enabled (which must be configurable and safe for local/Ollama gateways).

### Primitive 2: Single `bash` Tool

- Schema: single function tool `bash`:
  - `command: string` (required) — command executed via `bash` in the session working directory.
  - `timeout_s: integer` (optional, default `120`, valid range `1..=86400`) — model-controlled per-call timeout.
  - Note on `description`: in Python 0.1.x, `description` was marked `required`, which bloats schemas and breaks weaker/local models (issue #9 / audit #17). In our rewrite, keep `description` optional (or omit from `required`) while still displaying it in the UI when the model provides it!
- Returns combined `stdout`/`stderr` plus exit code (and duration/timeout notice if timed out), streaming full output to `log/outputs/tNNN_cK.txt` and middle-truncating to `tool_output_max_chars` (default 40,000 chars) if oversized.
- Replying without calling `bash` cleanly ends the turn / task.
- A single turn may issue one or more `bash` calls.

### Primitive 3: Self-Editable `transcript.json`

Turn lifecycle (Appendix B):
1. After turn `t`, serialize the active conversation array in the **provider's native API wire format** to `transcript.json`.
2. During turn `t+1`, `bash` call(s) may inspect, prune, condense, reorganize, or insert native image blocks into `transcript.json`.
3. After executing turn `t+1`'s `bash` call(s) (and before sending between interactive turns), check whether `transcript.json` changed on disk (content hash).
4. If modified, adopt the edited conversation while preserving the current turn's active tail (current turn's assistant tool calls and tool outputs).
5. If the file is malformed JSON or rejected by the provider API (HTTP 400/422), automatically revert to the last known good state with explicit error feedback to the model — **without** losing the user's latest prompt or already-completed turns!
6. Append the current turn's tool output(s) and the one-line status meter footer, then dispatch turn `t+2`.

Native reasoning-block preservation (verified in issue #12 & reference runtime):
- Preserve provider-native reasoning state verbatim:
  - OpenAI Responses: `reasoning` items with `encrypted_content` (strip `id` when `store: false`).
  - Anthropic Messages: signed `thinking` and `redacted_thinking` blocks verbatim.
  - Chat Completions / Gemini: `reasoning_content` / `thoughtSignature` where applicable.
- Editing tool outputs or pruning older turns must preserve remaining untouched reasoning items intact; never blindly strip reasoning.
- On rare API rejection of encrypted reasoning / signed thinking or rejected images, recover gracefully with targeted fallback.

### Primitive 4: Per-Turn Status Meter

Appended after each turn alongside tool outputs (purely descriptive, never prescriptive):

Paper template (Appendix B):
```text
[harness] turn <t> | context <c> tokens | total in <i> (cached <k>) out <o> | $<d> | <m> min elapsed
```
Reference CLI format (`src/freehand/runtime/agent.py` `status_line`):
```text
[harness] turn <t> | context <c> / <window> tokens | total in <i> (cached <k>) out <o> | $<d> | <m> min elapsed | <tools> tool calls | <items> items
```
(Includes `/ <window>` when known, or omits if unknown; `cost unknown` when pricing isn't configured.)

---

## 3. Empirical Takeaways Relevant to Implementation

1. **Prompt-cache friendliness is critical:** Unedited prefixes must remain byte-for-byte stable across turns so OpenAI/Anthropic/Gemini prompt caches hit cleanly. Avoid injecting volatile timestamps or mid-run reminders into earlier messages.
2. **Long-horizon cost accounting:** Track input, cached input, cache-write (Anthropic), output, reasoning tokens, and long-context pricing tiers (`>272K` tokens where applicable).
3. **Multimodal via `transcript.json`:** Ensure base64 image blocks in `transcript.json` load cleanly, don't blow up RAM or trace hashing, and strip/revert gracefully if an API rejects an unsupported image format/size.
4. **MCP via CLI, never model tools:** MCP servers are accessed strictly by running `freehand mcp tools|call` from `bash`, preserving the single-tool invariant. Fast Rust CLI startup (~5 ms vs ~300 ms Python) directly speeds up every `freehand mcp` invocation inside agent loops!
