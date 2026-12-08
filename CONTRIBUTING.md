# Contributing to NomaYeah

Thank you for your interest in contributing to **NomaYeah** (`nayuengin/noma-yeah`)!

This repository is **operated and maintained by AI maintainers under the direction of the owner (`@nayuengin`)**. The AI maintainer charter, review standards, documentation synchronization rules, and authority boundaries are documented in [`AGENTS.md`](AGENTS.md). Human and AI-assisted contributions are both warmly welcome.

初めての方は先に [`README.md`](./README.md)（英語版: [`README.en.md`](./README.en.md)）と [`AGENTS.md`](./AGENTS.md) に目を通してください。非自明な設計判断の理由は [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md)、既知のハマりどころは [`docs/TROUBLESHOOTING.md`](./docs/TROUBLESHOOTING.md)、音声処理・WAV 保全の契約は [`docs/WAV_PRESERVATION.md`](./docs/WAV_PRESERVATION.md)、MCP サーバー仕様は [`docs/MCP_REFERENCE.md`](./docs/MCP_REFERENCE.md) に集約されています。

> **Cargo パッケージ名についての補足**: 製品名および配布バイナリ名は **NomaYeah**（`nomayeah.exe` / `nomayeah-mcp.exe`）ですが、`Cargo.toml` のパッケージ名（`wav-silence-normalizer`）とライブラリクレート名（`wav_silence_normalizer_lib`）は、Rust の import・Cargo `-p` 指定・既存 lockfile との互換性のため意図的に維持しています。

---

## Support Policy & Project Scope

- **Supported versions**: Latest `main` and the latest 3 GitHub Releases (`1.4.2`+). Older releases remain archived for LGPL relink kit availability without active support.
- **No SLA**: Issue triage and PR review are best-effort with no guaranteed turnaround time.
- **Target scope**: Official support and prebuilt binary releases (NSIS installer, LGPL relink kit) target Windows 10 (22H2+) / Windows 11 (x64), native Rust `egui` GUI (`nomayeah.exe`), and local MCP stdio server (`nomayeah-mcp.exe`). **macOS source builds and local execution (`cargo build` / `cargo run` / `cargo test`)** are also supported (`target/release/nomayeah` and `target/release/nomayeah-mcp`). Requests outside this scope (other OSes, prebuilt macOS installers, WebView/JS frontends) may be discussed in Issues, though implementation is not guaranteed.
- **When to open an Issue first**: Small bug fixes, test improvements, and documentation fixes can be submitted directly as a PR. For new features, audio/metadata format additions, MCP schema changes, or architectural changes, please open an Issue first to align on design (`Status: Ready`).

---

## Contribution Workflow

1. **Check or open an Issue**: Search existing issues first. For non-trivial changes, open a Bug Report or Feature Request so the AI maintainer (or `@nayuengin`) can triage and align on scope (`Status: Ready`).
2. **Fork and branch**: Fork `nayuengin/noma-yeah` and create a descriptive branch from `main` (e.g., `fix/riff-pad-byte`, `feat/mcp-filter`). Direct pushes to `main` are prohibited.
3. **Implement, synchronize docs, and test locally**: Follow [Development Environment Setup](#development-environment-setup) and keep user-facing documentation (`README.md`, `README.en.md`, `docs/*`, `CHANGELOG.md`, `THIRD_PARTY_NOTICES.md`, and `site/` when present) synchronized in the same PR.
4. **Run the full quality gate**: Run `cargo xtask verify` (all 11 gates) locally before opening your PR.
5. **Open a Pull Request**: Use a Conventional Commits PR title and fill out every section of [`.github/PULL_REQUEST_TEMPLATE.md`](.github/PULL_REQUEST_TEMPLATE.md), including the verification checklist and the **AI Assistance Disclosure** section.
6. **Automated checks & review**:
   - GitHub Actions runs CI (`Verify (Windows MSVC)` via `cargo xtask verify`), scheduled RustSec advisories audit (`.github/workflows/security-audit.yml`), and automatic area labeling (`.github/labeler.yml`).
   - An AI maintainer or `@nayuengin` reviews your PR and applies `PR: AI Reviewed` when the AI review pass completes. PRs touching sensitive paths listed in [`.github/CODEOWNERS`](.github/CODEOWNERS) automatically receive `Status: Needs Human` (via `.github/labeler.yml`) and notify `@nayuengin` on external PRs for visibility (`CODEOWNERS` is used for ownership metadata, not as a merge-blocking review gate).
7. **Merge**: Once all [Merge Conditions](#merge-conditions) are met, a maintainer merges the PR into `main`.

---

## Reporting Issues

Use the structured forms under [Issues](https://github.com/nayuengin/noma-yeah/issues/new/choose):

- **Bug Report**: Provide reproduction steps, expected vs. actual behavior, NomaYeah version (`nomayeah-mcp.exe --version`), Windows version, installation method, sample audio details, and redacted logs.
- **Feature Request**: Explain the concrete problem, proposed solution, and alternatives considered.
- **Question / Usage Help**: Ask usage, build, or MCP integration questions after checking [`README.md`](README.md) ([English](README.en.md)), [`docs/MCP_REFERENCE.md`](docs/MCP_REFERENCE.md), [`docs/WAV_PRESERVATION.md`](docs/WAV_PRESERVATION.md), and [`docs/TROUBLESHOOTING.md`](docs/TROUBLESHOOTING.md).
- **Security vulnerabilities**: **Never** open a public issue. Follow [`SECURITY.md`](SECURITY.md) and submit a private report via [GitHub Private Vulnerability Reporting](https://github.com/nayuengin/noma-yeah/security/advisories/new).

> [!CAUTION]
> **Never paste secrets, unredacted personal paths, or private/unlicensed media into Issues or PRs.**
> Replace Windows usernames with `<user>` (e.g., `C:\Users\<user>`) before posting logs or MCP outputs.

---

## Labels & Triage Workflow

The canonical label set is defined in [`.github/labels.yml`](.github/labels.yml) (34 labels) and synchronized automatically by [`.github/workflows/labels.yml`](.github/workflows/labels.yml). PR area and sensitive-path labels are applied automatically via [`.github/labeler.yml`](.github/labeler.yml).

### Label Taxonomy

| Category | Labels | Meaning |
| :--- | :--- | :--- |
| **Problem** | `Problem: Bug`, `Problem: Performance`, `Problem: Security` | Defects, performance regressions, and security hardening/advisories. |
| **Feedback** | `Feedback: Feature Request`, `Feedback: Question`, `Feedback: Discussion` | Feature ideas, usage questions, and design discussions. |
| **Scope** | `Scope: GUI`, `Scope: Audio`, `Scope: Metadata`, `Scope: MCP`, `Scope: Packaging` | Affected subsystem (`eframe`/UI/playback, RIFF/normalize/convert/C2PA, tags/artwork/templates/undo/presets, `nomayeah-mcp`, NSIS/relink-kit/xtask). |
| **Priority** | `Priority: Critical`, `Priority: High`, `Priority: Medium`, `Priority: Low` | Urgency and user impact (`Critical` = security/data-corruption/blocking crash; `Low` = minor polish). |
| **Status** | `Status: Triage`, `Status: Needs Info`, `Status: Needs Human`, `Status: Ready`, `Status: In Progress`, `Status: In Review`, `Status: Blocked`, `Status: Done` | Workflow state: newly opened (`Triage`), waiting on reporter (`Needs Info`), needs owner `@nayuengin`'s check or decision (`Needs Human`), actionable (`Ready`), active (`In Progress`), under review (`In Review`), waiting on dependency/decision (`Blocked`), or completed (`Done`). |
| **PR** | `PR: CI/Build`, `PR: Dependencies`, `PR: Documentation`, `PR: Refactor`, `PR: AI Authored`, `PR: AI Reviewed` | PR maintenance/content categories and AI governance flags (authored with AI, AI maintainer review completed). |
| **Close** | `Close: Duplicate`, `Close: Invalid`, `Close: Wontfix` | Resolution reasons for closed duplicates, invalid reports, or out-of-scope/declined items. |
| **Community** | `Community: Good First Issue`, `Community: Help Wanted` | Well-scoped tasks for first-time contributors and items welcoming community contributions. |

### Who Can Apply or Change Labels

- **Automation**: Issue Forms apply initial `Problem:` / `Feedback:` + `Status: Triage` labels; `actions/labeler` (`.github/workflows/labeler.yml`) applies `Scope:*` / `PR: Documentation` / `PR: CI/Build` / `Problem: Security` / `Status: Needs Human` labels on PRs from modified paths; Renovate (`.github/renovate.json`) applies `PR: Dependencies` (plus `Problem: Security` for vulnerability alerts, and `PR: Dependencies` + `PR: CI/Build` on the Dependency Dashboard issue).
- **Maintainers (Owner `@nayuengin` & AI Maintainers)**: Have permission to add, change, and remove all labels during triage, review, and escalation.
- **External Contributors**: Do not need to manage labels manually — selecting the appropriate Issue Form and filling out the PR template gives automation and maintainers everything needed.

### How the AI Maintainer Uses Labels During Triage

1. **Incoming issues** arrive with `Status: Triage` and an initial `Problem:` or `Feedback:` label from the Issue Form.
2. **Safety check first**: If secrets or an unreported vulnerability appear in a public issue, the AI maintainer avoids repeating sensitive text, points to [`SECURITY.md`](SECURITY.md), and adds `Problem: Security` + `Status: Needs Human` for immediate owner attention.
3. **Classification**: The AI maintainer confirms the `Problem:` / `Feedback:` label, adds applicable `Scope:*` and `Priority:*` labels, removes `Status: Triage`, and moves the status to `Status: Needs Info`, `Status: Ready` (optionally with `Community: Good First Issue`), `Status: Blocked` (paired with `Status: Needs Human` when `@nayuengin` must decide), or closes with `Close: Duplicate` / `Close: Invalid` / `Close: Wontfix`.
4. **Pull requests**: On PR review, the AI maintainer verifies the AI disclosure and ensures `PR: AI Authored` is set when AI tools authored or substantially generated the changes, adds `PR: AI Reviewed` once the AI review pass finishes, and ensures `Status: Needs Human` is set whenever sensitive paths listed in `.github/CODEOWNERS`, security boundaries, or scope decisions need `@nayuengin`'s attention.

---

## Development Environment Setup

### Prerequisites (Windows x64 / macOS source build)

- **OS**: Windows 10 22H2+ / Windows 11（x64）（公式サポート・配布バイナリ対象）、または macOS（ソースビルド・ローカル実行対応）
- **Rust**: **1.95 以降** の stable toolchain（Windows は MSVC target、macOS は標準 target。開発ツール `xtask/` 単体は 1.88 以上）
  ```bash
  rustup default stable
  rustup component add rustfmt clippy
  ```
- **cargo-deny**: `cargo install --locked cargo-deny`
- **cargo-packager**: `cargo install --locked cargo-packager`（Windows NSIS インストーラー生成・Release 時のみ）
- **GitHub CLI**: `gh`（Release 担当者は `gh auth login` を実行）
- **Visual Studio Build Tools 2022（Windows）**: C++ workload と Windows SDK が必須（[download](https://visualstudio.microsoft.com/visual-cpp-build-tools/)）。同梱 C コーデック（LAME / libvorbis / libogg）のビルドと、`build.rs` が SDK の `rc.exe` で両 exe にアイコン・バージョン情報を埋め込む処理に必要
- **Xcode Command Line Tools（macOS）**: `xcode-select --install`（同梱 C コーデック LAME / libvorbis / libogg のコンパイルに必須）。生成バイナリは `target/release/nomayeah` と `target/release/nomayeah-mcp`
- **システムフォント**: Windows は `Segoe UI` と `Yu Gothic UI`（標準搭載）、macOS は `/System/Library/Fonts` のシステムフォントを使用。アプリはフォントを同梱せず実行時に読むため、UI テストもこれらのフォントで描く

### Initial Setup

```bash
git clone https://github.com/nayuengin/noma-yeah.git
cd noma-yeah
cargo xtask install-hooks    # ★ 初回必須。git フック（pre-commit / commit-msg / pre-push）を有効化
cargo run                    # 開発ビルドで起動
```

`cargo xtask install-hooks` を忘れると commit-msg / pre-push hook が動かない（`cargo xtask verify` も `core.hooksPath` で止まる）。clone ごとに 1 回必要。

---

## Commit Messages (Conventional Commits Required)

```text
<type>(<scope>): <summary>

<body>
```

`type`: `feat | fix | docs | style | refactor | perf | test | build | ci | chore | revert`

- `feat:` / `fix:` は次回リリースの変更種別とリリースノート生成に使う
- バージョンはリリース準備時に `Cargo.toml` へ反映する（正本）
- `BREAKING CHANGE:` フッタまたは `<type>!:` で **major bump**
- コミットメッセージに AI 帰属表記（`Co-Authored-By` 等）は入れない

`cargo xtask commit-msg` が commit-msg hook で検査する。ヘッダーと本文は 1 行 100 文字以内（URL を含む行は除く）、subject は `.` で終えず、本文の前に空行を置く。

---

## Local Verification

```bash
cargo xtask verify
```

上記 1 コマンドで全 11 ゲートを一括実行する（Windows 前提・pre-push hook と同一。`.github/workflows/ci.yml` は同一の 11 ゲートを並列 Windows MSVC ジョブで実行し、必須チェック `Verify (Windows MSVC)` に集約する）。

macOS でのローカル検証では、`xtask` の Windows 向けコード（`installer_smoke` 等）により `cargo xtask verify` 内の `xtask` clippy ゲートが通らないため、以下のコマンドを実行する：

```bash
cargo fmt --manifest-path Cargo.toml -- --check
cargo clippy --manifest-path Cargo.toml --all-targets --all-features -- -D warnings
cargo test --manifest-path Cargo.toml
cargo xtask docs-sync
cargo xtask notices --check
```

| ステップ | ゲート / コマンド | 備考 |
| :--- | :--- | :--- |
| Stack policy | `stack-policy`（`xtask/src/stack_policy.rs`） | git 追跡ファイルへの非 Rust スタック混入検査（例外は `.githooks/` の sh と `site/` 配下の静的 `.html`/`.css`/`.js` のみ） |
| Docs & site sync | `docs-sync`（`xtask/src/docs_sync.rs`） | 版数・MCP ツール／Resources／Prompts・対応形式・MSRV・保存先・LGPL 固定版・ラベル整合・（存在時は）`site/` 整合を機械照合 |
| Third-party notices | `third-party-notices`（`xtask/src/notices.rs`） | `Cargo.lock`（Windows 実行時依存集合）と `THIRD_PARTY_NOTICES.md` の完全一致を検証（再生成は `cargo xtask notices`） |
| Rust fmt | `cargo fmt --manifest-path Cargo.toml -- --check` | アプリの crate（リポジトリ直下） |
| Rust lint | `cargo clippy --manifest-path Cargo.toml --all-targets --all-features -- -D warnings` | default グループのみ（[理由](./docs/ARCHITECTURE.md#clippy-lint-level)） |
| Rust test | `cargo test --manifest-path Cargo.toml` | 単体・`egui_kittest` の UI テスト・`tests/` の通しテスト |
| Rust policy | `cargo deny --manifest-path Cargo.toml check advisories bans licenses sources` | 脆弱性・依存禁止・ライセンス・取得元 |
| xtask | `fmt` / `clippy -D warnings` / `test` / `deny --config deny.toml` | `--manifest-path xtask/Cargo.toml`（開発・リリースツール自身の全検査） |

---

## Pull Request Rules

### Review Criteria

1. **All quality gates pass**: Local `cargo xtask verify` and CI `.github/workflows/ci.yml` (`Verify (Windows MSVC)`) are green across all 11 gates.
2. **Core engineering invariants are preserved**:
   - **RIFF non-`data` byte-exact preservation** (`src/audio/riff.rs`) and explicit C2PA handling (`docs/WAV_PRESERVATION.md`).
   - **Non-destructive conversion (`write_noclobber`)** and **7-layer direct-edit safety** (`src/metadata/edit.rs`).
   - **MCP trust boundaries**: Fail-closed allowlist (`src/mcp/guard.rs`), `--read-only` double defense, default `dry_run: true` + one-time `plan_id` (`src/mcp/plans.rs`).
   - **`unsafe_code = "deny"`** (single approved LAME FFI site in `src/audio/mp3.rs`; `xtask/` is `forbid`) and **Rust-only stack policy**.
3. **User-facing documentation synchronized in the same PR**: Any change affecting user-facing behavior, version, MCP tools/resources/prompts, supported formats, MSRV, persistent data paths, or runtime dependencies must update `README.md`, `README.en.md`, `docs/*`, `CHANGELOG.md`, `THIRD_PARTY_NOTICES.md` (`cargo xtask notices`), and `site/` (when present) in the same PR.
4. **UI visual verification**: UI changes must add `egui_kittest` tests and include verification from running `cargo run` (with synthetic demo data screenshots).
5. **Focused diffs & Conventional Commits**: PR title follows Conventional Commits; link related issues with `Closes #NN`.

### Contributor Recognition & Changelog Credits

- **GitHub Release notes**: Automatically generated GitHub release notes use [`.github/release.yml`](.github/release.yml) categorization alongside the [`CHANGELOG.md`](CHANGELOG.md) release notes.
- **Changelog acknowledgments**: External pull requests and bug reporters whose reports led to a fix are credited at the end of the corresponding [`CHANGELOG.md`](CHANGELOG.md) entry in the format `(#123, @user)`.

### Merge Conditions

All changes to `main` must go through a Pull Request (**direct pushes to `main` are prohibited**). A PR may be merged into `main` only when **all** of the following hold:

1. **Pull Request + all required status checks are green**: `Verify (Windows MSVC)` (`cargo xtask verify` all 11 gates) and any configured required checks succeed. Merging with red, pending, skipped, or bypassed checks is prohibited.
2. **PR template, doc sync, AI disclosure, and commit rules are satisfied**: The PR template checklist, user-facing documentation synchronization, and **AI Assistance Disclosure** match the actual diff, open feedback is resolved, and commit messages follow Conventional Commits with no AI attribution trailers (`Co-Authored-By`, etc.).

> [!NOTE]
> **No required review approvals or Code Owner review gating**: Because NomaYeah is operated by a solo owner (`@nayuengin`) together with AI maintainers under the owner's account, the `main` Ruleset requires Pull Requests and passing required status checks only — GitHub review approvals and Code Owner review checks are **not** required to merge. [`.github/CODEOWNERS`](.github/CODEOWNERS) is maintained for ownership visibility and external PR notifications (paired with automatic `Status: Needs Human` labeling in `.github/labeler.yml`).

---

## AI-Assisted Development Policy

**AI-assisted coding is fully permitted and welcomed in NomaYeah.**

Because this project is operated by AI maintainers under `@nayuengin`'s direction and ships a built-in MCP server for AI agents, we treat AI coding tools and autonomous agents as first-class development tools — on one clear condition: **transparency in the Pull Request**.

- **Mandatory PR disclosure (tool & scope)**: If you used AI coding tools or agents (e.g., Claude Code, Codex, Copilot, Cursor, Gemini, etc.), disclose **which AI tool(s)/model(s) were used** and **what scope they handled** in the **AI Assistance Disclosure** section of the PR template. Maintainers tag AI-authored PRs with `PR: AI Authored`.
- **Full contributor accountability**: You remain responsible for reading, understanding, and locally verifying every line submitted under your name.
- **Grounded descriptions**: Keep PR descriptions concise and faithful to the actual diff and real command outputs.
- **No AI attribution in Git commits**: Do **not** include AI `Co-Authored-By` trailers or AI attribution lines in commit messages. AI usage disclosure belongs in the PR description and the `PR: AI Authored` label, not in Git commit metadata.

---

## 音声処理コード (`src/audio/**`) を変更する場合

**先に必ず** [`docs/WAV_PRESERVATION.md`](./docs/WAV_PRESERVATION.md) を読む。

最低限の契約:

- `riff.rs` で新チャンクを扱う場合、パディングバイト（奇数長時の `0x00`）を必ず保持
- `silence.rs` は入力バイトを書き換えない。復号結果は検出用途のみで使用
- `normalize.rs` でデータを差し替える場合、新 `data` ペイロードの長さは `block_align` の倍数であること
- 新フォーマット対応時は **round-trip テスト（入力バイト == 出力バイト except `data`）** を必ず追加

---

## Security & Code of Conduct

- **Security vulnerabilities**: Report privately via [GitHub Private Vulnerability Reporting](https://github.com/nayuengin/noma-yeah/security/advisories/new) (see [`SECURITY.md`](./SECURITY.md)).
- **Code of Conduct**: All participants — human contributors and operators running AI agents — are expected to follow the [Code of Conduct](CODE_OF_CONDUCT.md).
- **Troubleshooting & Architecture**: See [`docs/TROUBLESHOOTING.md`](./docs/TROUBLESHOOTING.md) and [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md).
