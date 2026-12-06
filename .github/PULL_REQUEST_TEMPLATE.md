## Summary

<!-- Briefly explain what this PR changes and why. -->

Closes #

## Type of Change

- [ ] Bug fix (`Problem: Bug`)
- [ ] Performance improvement (`Problem: Performance`)
- [ ] New feature / enhancement (`Feedback: Feature Request`)
- [ ] Refactoring (`PR: Refactor`)
- [ ] Documentation (`PR: Documentation`)
- [ ] Maintenance / CI / build (`PR: CI/Build`)
- [ ] Dependencies (`PR: Dependencies`)
- [ ] Security hardening (`Problem: Security`)

## Affected Area

- [ ] Desktop GUI / Theme / Playback Preview (`Scope: GUI`)
- [ ] WAV RIFF Preservation / Silence Normalization / Conversion / C2PA (`Scope: Audio`)
- [ ] Direct Metadata & Artwork Editing / Templates / Undo / Presets (`Scope: Metadata`)
- [ ] Local MCP Server / PathGuard / PlanStore (`Scope: MCP`)
- [ ] NSIS Installer / LGPL Relink Kit / Packaging / xtask (`Scope: Packaging`)

## Verification Gate

Run `cargo xtask verify` locally before opening this PR:

- [ ] `cargo xtask verify` passed (all 11 gates: `stack-policy`, `docs-sync`, `third-party-notices`, plus app & `xtask` `fmt` / `clippy -D warnings` / `test` / `cargo-deny`)
- [ ] Manual check via `cargo run` completed (if UI / audio / file workflows changed)
- [ ] Non-`data` RIFF chunk byte-exact preservation verified on sample WAVs (if audio or metadata code changed)
- [ ] `THIRD_PARTY_NOTICES.md` regenerated via `cargo xtask notices` (if runtime dependencies in `Cargo.lock` changed)
- [ ] **User-facing documentation synchronized in the same PR**: if behavior, version, MCP tools/resources/prompts, supported formats, MSRV, or persistent data paths changed, updated `README.md`, `README.en.md`, `docs/*`, `CHANGELOG.md`, `THIRD_PARTY_NOTICES.md`, and `site/` (when present) together

## Security & Core Invariants

- [ ] RIFF non-`data` chunks & odd-length `0x00` padding preserved byte-exact (except explicit C2PA strip / targeted `id3 ` + `LIST/INFO` tag edits)
- [ ] Conversion remains non-destructive (`write_noclobber`), and direct Tag Edit preserves the 7-layer safety pipeline (`FileRevision` lock, post-write self-verification, atomic `persist()`, Undo journal)
- [ ] MCP trust boundaries preserved (fail-closed allowlist, `PathGuard`, `--read-only` double defense, default `dry_run: true` + one-time `plan_id`)
- [ ] No new `unsafe` outside the single approved LAME FFI site in `src/audio/mp3.rs` (`xtask/` remains `unsafe_code = "forbid"`)
- [ ] Rust-only stack policy preserved (`stack-policy` gate green)
- [ ] No real user paths, personal data, credentials, or unlicensed audio/images in code, tests, docs, or screenshots

## AI Assistance Disclosure

> AI-assisted coding is fully permitted and welcomed in this repository (see [`CONTRIBUTING.md`](https://github.com/nayuengin/noma-yeah/blob/main/CONTRIBUTING.md#ai-assisted-development-policy)), provided you disclose the AI tool(s) and scope below.

- [ ] This PR **did not** use AI coding tools or agents
- [ ] This PR **used** AI coding tools or agents (fill in the tool/model and scope below; maintainers will apply `PR: AI Authored`)

- **AI tool(s) / model(s) used**: <!-- e.g., Claude Code, Codex, GitHub Copilot, Gemini, or N/A -->
- **Scope handled by AI**: <!-- e.g., Rust implementation, unit tests, refactoring, documentation, review, or N/A -->

- [ ] I have read, understood, and locally verified every change in this PR.
- [ ] I confirmed that commit messages follow Conventional Commits and contain **no** AI co-author trailers (`Co-Authored-By`, etc.).

## Screenshots (if UI changed)

<!-- Attach before/after screenshots using synthetic demo data only (no personal paths or private media). -->
