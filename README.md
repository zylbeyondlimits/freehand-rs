# Freehand (Rust CLI Rewrite)

A fast, macOS-first native Rust CLI rewrite of [Microsoft Freehand](https://github.com/microsoft/FreeHand), faithful to the paper *"Freehand: The Bitter Lesson Comes to Agent Harnesses"* ([arXiv:2612.02442](https://arxiv.org/abs/2612.02442)), while systematically resolving the architectural, POSIX/macOS, provider/gateway, transcript, concurrency, and TUI defects identified in Freehand `0.1.0`/`0.1.1`.

## Core Philosophy

> *"Give the model a shell, its own memory, and a meter—and let it decide everything else."*

1. **Minimalist ~200-word runtime prompt** (no prescriptive workflows, no mid-run reminders).
2. **Single `bash` tool** with model-controlled `timeout_s` (`1..=86400`, default `120`).
3. **Self-editable native `transcript.json`** with atomic writes, mid-turn adoption, and safe rollback.
4. **Purely informational per-turn status meter** (turn, context size, cumulative/cached tokens, cost, elapsed time).

## Specifications

- [docs/PAPER_SPEC.md](docs/PAPER_SPEC.md) — Faithful technical specification extracted from `arXiv:2612.02442v1`.
- [docs/AUDIT_0_1_0.md](docs/AUDIT_0_1_0.md) — 37-point audit of bugs and pain points in Freehand `0.1.0`/`0.1.1` plus CLI feature checklist.
- [docs/RUST_ARCHITECTURE.md](docs/RUST_ARCHITECTURE.md) — Target Rust crate layout, macOS-first design, and offline test plan.

## License

MIT License. Based on the Freehand paper and reference implementation by Microsoft Corporation (`microsoft/FreeHand`).
