# Contributing

## Prerequisites

- Windows 10/11 x64
- Rust stable with the MSVC toolchain (`rustup default stable-x86_64-pc-windows-msvc`)
- Amaran Desktop running for live QA (local WebSocket on `ws://127.0.0.1:12345`)

## Build and test

```powershell
cargo test
cargo build --release
```

The release binary is `target\release\amaran-tray.exe`. Put `config.json` and
(optionally) `icon.ico` next to it.

## Live QA

1. Start Amaran Desktop and make sure the lamp is paired.
2. Start `amaran-tray.exe`.
3. Check: tray left click opens/closes the popover; hotkeys step ±10 %; slider
   applies; `sleep` state is preserved; a second instance exits immediately.
4. Measure memory after the 3 s idle trim (`Get-Process amaran-tray`).

## Agents

Project agents live in `.opencode/agents/`:

| Agent | Use |
|---|---|
| `docs-devlog` | README/ADR/GLOSSARY/devlog updates |
| `code-reviewer` | independent read-only review before merge |
| `winui-designer` | modern Windows 11 / Fluent UI plan, with the < 10 MB budget |

Orchestration rules are in `AGENTS.md`. A UI change needs a spec from
`winui-designer` first; WinUI 3 vs the memory budget is a user decision.

## Pull requests

- Keep changes scoped; no unrelated refactors.
- `cargo test` and `cargo build --release` must pass.
- Add a devlog entry for behavior changes.
- Do not add heavy dependencies without discussing the memory budget.
- Do not copy code from other projects; protocol research is attributed in
  `LICENSE` and `THIRD_PARTY_LICENSES.md`.

## License

MIT. By contributing you agree to license your changes under MIT.
