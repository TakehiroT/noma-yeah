# AGENTS.md — NomaYeah (`nayuengin/noma-yeah`) AI メンテナ憲章

> **本ファイルが公開リポジトリにおける AI メンテナ・AI エージェント向け運用規則の正本です。**
> 運用ルールの追加・変更は必ず本ファイル側で行ってください。
> 本リポジトリはオーナー（`@nayuengin`）の指揮のもと AI メンテナが日々のトリアージ・レビュー・保守を管理しており、リリース確定・セキュリティ設定・重要パス変更の確認および最終判断権限はオーナーが保持します。

読む順序の推奨:

1. 本ファイル（`AGENTS.md`）— 運用体制・技術契約・利用者向け文書同期ルール・トリアージ・レビュー・権限境界
2. [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — 非自明な設計判断（egui、自作 RIFF、直接編集 7 重安全策、MCP 信頼境界、試聴再生、Rust-only 方針）
3. [`docs/WAV_PRESERVATION.md`](docs/WAV_PRESERVATION.md) — WAV / RIFF バイト単位保持の契約と音声処理テスト要件
4. [`docs/MCP_REFERENCE.md`](docs/MCP_REFERENCE.md) — ローカル MCP サーバー（`nomayeah-mcp`）の全 18 ツール・3 Resources・3 Prompts 仕様
5. [`CONTRIBUTING.md`](CONTRIBUTING.md) — コントリビューション規則・ラベル運用・AI 開発方針・Conventional Commits
6. [`SECURITY.md`](SECURITY.md) — 脆弱性報告経路・脅威モデル・信頼境界
7. [`.github/CODEOWNERS`](.github/CODEOWNERS) — オーナー（`@nayuengin`）が所有・確認対象とする重要パス一覧（所有情報および `Status: Needs Human` 判定の基準であり、マージ時のレビュー必須条件ではない）
8. 既知のハマりどころ・ビルド／リリース確認手順が必要な場合は [`docs/TROUBLESHOOTING.md`](docs/TROUBLESHOOTING.md)

---

## 1. リポジトリ概要と運用体制

- **製品**: **NomaYeah**（バイナリ `nomayeah.exe` / `nomayeah-mcp.exe`、Cargo パッケージ名 `wav-silence-normalizer`、ライブラリ名 `wav_silence_normalizer_lib`）— WAV 無音正規化・4 形式一括変換（WAV / MP3 / OGG Vorbis / FLAC）・直接メタデータ＆ジャケット編集・ローカル MCP stdio サーバーを 1 つにまとめた Windows デスクトップアプリ
- **公開リポジトリ**: `nayuengin/noma-yeah`（本体 MIT ライセンス；MP3 エンコード部に LAME 3.100 / `mp3lame-*` LGPL 静的リンクを含むため、すべてのバイナリ Release に同一タグの `v<version>-lgpl-relink-kit.zip` を添付）
- **運用体制**: オーナー（`@nayuengin`）単独アカウント＋AI メンテナ体制で運用管理を行う（Issue トリアージ、ラベル整理、PR の確認・レビュー、定型保守）。オーナー単独＋AI 運用のため、公開リポジトリの `main` Ruleset は **PR 経由＋必須ステータスチェック全通過** のみを強制し、GitHub のレビュー承認必須および Code Owner レビュー必須は設定しない。重要パス（[`.github/CODEOWNERS`](.github/CODEOWNERS)）の変更、セキュリティ対応、スコープ拡大、リリース確定の最終判断・実行はオーナー（`@nayuengin`）が担う
- **アプリ識別子・永続データ保存先**:
  - アプリ ID: `io.github.nayuengin.nomayeah`
  - プリセット（GUI / MCP 共有）: `%APPDATA%\nayuengin\NomaYeah\presets.json`
  - UI 表示・試聴設定: `%APPDATA%\nayuengin\NomaYeah\ui_prefs.json`
  - 直接編集 Undo ジャーナル: `%LOCALAPPDATA%\nayuengin\NomaYeah\undo\`
  - いずれも環境変数 `NOMAYEAH_DATA_DIR` でルートを上書き可能
- **対象スコープ・MSRV**: 公式サポート・配布バイナリ（NSIS インストーラー・LGPL 再リンクキット）は Windows 10 (22H2+) / Windows 11 x64（OpenGL 2.0+、標準 Windows フォント `Segoe UI` / `Yu Gothic UI`）。macOS でのソースビルドおよびローカル実行（`cargo build` / `cargo run` / `cargo test`、`/System/Library/Fonts` 実行時読込）も対応（Issue #15）。MSRV は本体 **Rust 1.95**、`xtask/` 単体は **Rust 1.88**
- **サポート方針**: 最新の `main` と直近 3 つの GitHub Release（`1.4.2` 以降）を対象とし、ベストエフォート（SLA なし）。セマンティックバージョニングに従い、破壊的変更はメジャーバージョンでのみ行う。過去版の LGPL 再リンクキット維持のため公開済み Release は削除しない

---

## 2. 絶対に守る技術契約（違反 = バグ扱い）

1. **RIFF 非 `data` チャンクをバイト単位で保持する**
   - WAV の読み書きは `lofty` や `hound` に任せず必ず自作 [`src/audio/riff.rs`](src/audio/riff.rs) 経由で行う。奇数長チャンク後の `0x00` パディングは必ず再現する。
   - **例外 1（C2PA 構造除去）**: 変換時・直接編集時とも既定で C2PA を構造除去する（[`src/audio/c2pa.rs`](src/audio/c2pa.rs)）。直接編集では保存前 Diff と MCP dry-run に必ず明示し、温存切替を保つ。
   - **例外 2（WAV タグ編集時の更新範囲）**: 変換時 `metadata_patch == None` は非 `data` チャンクを 1 バイトも変えない。タグ編集時も更新対象は `id3 ` / `ID3 ` と（同期設定時の）`LIST/INFO` のみに限定し、それ以外の全チャンクと `data` を 1 バイトも変えない（[`docs/WAV_PRESERVATION.md`](docs/WAV_PRESERVATION.md)）。
2. **サンプル列はビット深度を保ったままバイト列コピーする**
   - 無音検出のデコードは検出用途のみ。出力 WAV の残存サンプルは入力バイト列のスライス切り出し＋ビット深度対応の無音ゼロ値（8-bit PCM は `0x80`、他は `0x00`）で組み立てる（フェードアウト区間を除く）。
   - FLAC 出力（`flacenc`）は 8 / 16 / 24-bit 整数 PCM（最大 96 kHz・8 ch）のみ無劣化変換し、32-bit 入力はサイレント量子化せず `AppError::UnsupportedFormat` で明示拒否する。
3. **ファイル読み書き境界と MCP 信頼境界を維持する**
   - **変換パイプライン**: 入力は `.wav` のみ（symlink / NTFS reparse point 拒否）。出力は元ファイルを変更せず `atomic::write_noclobber` で新規書き出しする。
   - **直接メタデータ編集**: `.wav` / `.mp3` / `.ogg` / `.flac` を対象に 7 重安全策（reparse point 拒否 → 非破壊ステージング → 保存前 Diff 確認 → `FileRevision` 楽観ロック → 同一フォルダー一時ファイル書き出し＋自己検証 → safe Rust `persist()` → ディスク Undo ジャーナル）を必ず通す（[`src/metadata/edit.rs`](src/metadata/edit.rs)）。
   - **MCP サーバー（`nomayeah-mcp`）**: 許可ディレクトリ未設定時は読み取りを含め全拒否（Fail-Closed）、全パス引数に [`src/mcp/guard.rs`](src/mcp/guard.rs) の `PathGuard`、`--read-only` 二重防御、直接編集系は既定 `dry_run: true`＋ワンタイム `plan_id` 2 段階コミットを維持する。
4. **`unsafe_code = "deny"`（`xtask/` は `forbid`）と Rust-only 方針を維持する**
   - 本体の `unsafe` は [`src/audio/mp3.rs`](src/audio/mp3.rs) の LAME FFI 1 箇所のみに限定し、`#[allow(unsafe_code)]` と `// SAFETY:` コメントを必須とする。
   - 新コード・開発ツール・検証・リリース工程はすべて Rust（ルート crate と `xtask/`）で実装し、`cargo xtask verify` の `stack-policy` ゲート（例外は `.githooks/` の POSIX sh ラッパーと `site/` 配下の静的 GitHub Pages 資産 `.html`/`.css`/`.js` のみ）を通過させる。
5. **Conventional Commits と AI 帰属表記の禁止を徹底する**
   - コミットメッセージは `cargo xtask commit-msg`（Conventional Commits）に準拠し、`Co-Authored-By` 等の AI 帰属表記をコミットに含めない（AI 使用の開示は PR 本文と `PR: AI Authored` ラベルで行う）。

---

## 3. 利用者向け文書・告知・サイトの同期ルール（必須完了条件）

> [!IMPORTANT]
> **仕様・版数・ツール数・対応形式・MSRV・保存先・依存クレートなどの利用者向け情報が変わる変更では、関連する利用者向け文書の同期を「同一変更（同一 PR）の完了条件」とする。**
> 「コードだけ先にマージしてドキュメントやサイトは別 PR で直す」運用は禁止する。

1. **同期対象（変更内容に該当するものをすべて同一変更で更新する）**:
   - [`README.md`](README.md) / [`README.en.md`](README.en.md)（概要・現行版数・対応形式・MCP ツール一覧・保存先・ビルド要件／MSRV・リリース資産）
   - [`docs/`](docs/) 配下の正本ドキュメント（[`docs/MCP_REFERENCE.md`](docs/MCP_REFERENCE.md)、[`docs/WAV_PRESERVATION.md`](docs/WAV_PRESERVATION.md)、[`docs/WINDOWS_RELINK.md`](docs/WINDOWS_RELINK.md)、[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)、[`docs/TROUBLESHOOTING.md`](docs/TROUBLESHOOTING.md) 等）
   - [`CHANGELOG.md`](CHANGELOG.md)（リリース版数・変更点・既知の制約）
   - [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)（実行時依存が `Cargo.lock` で変わった場合は必ず `cargo xtask notices` で再生成する）
   - ドキュメントサイト（`site/` 配下の HTML / `llms.txt` / `llms-full.txt` / `facts.json` 等。サイト実体が導入された後は、サイトも正本ドキュメントおよび `cargo xtask doc-facts` を単一の生成元・照合元として同期し、正本と乖離した手修正を残さない）
   - エージェント向け運用文書（[`AGENTS.md`](AGENTS.md)）・[`CONTRIBUTING.md`](CONTRIBUTING.md)・[`SECURITY.md`](SECURITY.md)
2. **機械チェックによる強制**:
   - `cargo xtask verify` の `docs-sync`（[`xtask/src/docs_sync.rs`](xtask/src/docs_sync.rs)）および `third-party-notices`（[`xtask/src/notices.rs`](xtask/src/notices.rs)）が、版数・MCP ツール数／ツール名／Resources／Prompts・対応入出力形式・MSRV・保存先・LGPL 固定依存版数・GitHub ラベル整合・`THIRD_PARTY_NOTICES.md` 鮮度・（存在時は）`site/` 整合を自動検査する。
   - これらのゲートが落ちたままの変更・PR は未完了として扱い、マージしてはならない。
   - この同期原則は兄弟リポジトリ（`nayuengin/restic-tray`）のドキュメント／`THIRD_PARTY_NOTICES.md`／`site/` 整合運用とも一致する。

---

## 4. 主要コマンド

```bash
# 初回必須: git フック（pre-commit / commit-msg / pre-push）を有効化
cargo xtask install-hooks

# 開発起動 (GUI / ローカル MCP stdio サーバー)
cargo run
cargo run --bin nomayeah-mcp -- --allow-dir <dir>

# 品質ゲート全 11 項目の一括実行（PR マージ前の必須ゲート、CI と同一）
# stack-policy / docs-sync / third-party-notices / アプリ＆xtask の fmt・clippy -D warnings・test・cargo-deny
cargo xtask verify

# 利用者向け文書・サイト整合の単独確認 / サイト生成用の正本ファクト JSON 出力
cargo xtask docs-sync
cargo xtask doc-facts

# サードパーティライセンス告知の再生成 / 鮮度検証 (THIRD_PARTY_NOTICES.md)
cargo xtask notices
cargo xtask notices --check

# パス無し配布ビルド・個人パス監査・NSIS インストーラー生成・LGPL 再リンクキット生成・リリース事前検証
cargo xtask dist-build
cargo xtask audit-paths --check-pe <dir-or-exe>
cargo xtask bundle
cargo xtask relink-kit --source-ref HEAD
cargo xtask release --tag vX.Y.Z --validate-only
```

---

## 5. Issue トリアージとラベル運用

ラベル定義の正本は [`.github/labels.yml`](.github/labels.yml)（同期ワークフロー: [`.github/workflows/labels.yml`](.github/workflows/labels.yml)）、PR の領域自動付与は [`.github/labeler.yml`](.github/labeler.yml) である。ラベル体系の詳細は [`CONTRIBUTING.md`](CONTRIBUTING.md#labels--triage-workflow) と常に一致させる。

1. **個人情報・権利保護対象データの最優先確認**
   - 報告本文やログに秘密情報、未マスクの個人パス、権利上公開できない音声／画像ファイルが貼られていないか最初に確認する。
   - 機密や個人情報の露出を確認した場合は、公開コメントで値を再掲せず編集・削除を案内し、`Status: Needs Human` を付与してオーナーへエスカレーションする。
2. **セキュリティ報告の隔離**
   - 脆弱性が公開 Issue に投稿された場合、攻撃手順や影響の詳細を公開コメントで議論せず、[`SECURITY.md`](SECURITY.md) の GitHub Private Vulnerability Reporting へ誘導し、`Problem: Security` と `Status: Needs Human` を付与して直ちにオーナーへ上げる。
3. **初期分類と状態遷移（`Status: Triage` の消化）**
   - Issue Form から起票された新規 Issue には初期状態で `Status: Triage` と種別ラベルが付く。AI メンテナは次を順に実施し、分類完了後に `Status: Triage` を外す。
   - **種別（Problem / Feedback / PR）**: `Problem: Bug` / `Problem: Performance` / `Problem: Security` / `Feedback: Feature Request` / `Feedback: Question` / `Feedback: Discussion` / `PR: Documentation` / `PR: CI/Build` 等から該当するものを確定する。
   - **領域（Scope）**: `Scope: GUI` / `Scope: Audio` / `Scope: Metadata` / `Scope: MCP` / `Scope: Packaging` から該当するものを付与する。
   - **優先度（Priority）**: 影響度に応じて `Priority: Critical` / `Priority: High` / `Priority: Medium` / `Priority: Low` を付与する。
   - **状態（Status）**:
     - サポート対象は最新の `main` および直近 3 リリース・SLA なし。再現手順・バージョン・サンプル条件が不足している場合は、不足している最小項目のみを丁寧に尋ねて `Status: Needs Info` を付与する。
     - 要件が明確で実装着手できるものは `Status: Ready` に遷移する（初学者向けで範囲が狭いものは `Community: Good First Issue` を併用可）。
     - 外部依存・別 Issue・オーナー判断待ちのものは `Status: Blocked` を付与する（オーナー判断が要る場合は `Status: Needs Human` も併用する）。
4. **重複・スコープ外判定**
   - 既存 Issue と重複する場合は参照元を示して `Close: Duplicate` を付与しクローズする。
   - 対象スコープ（Windows x64 公式配布・macOS ソースビルド対応等）外の要望（他 OS、macOS 配布インストーラー等）は丁寧に受け止めつつ、オーナー判断なしに実装を約束しない。判断が必要な場合は `Status: Needs Human` を付け、対象外と確定したものは `Close: Wontfix`（誤報・前提誤り等は `Close: Invalid`）とする。

---

## 6. PR レビュー基準

AI メンテナは PR をレビューする際、以下をすべて確認する。PR での AI 利用申告を確認したら `PR: AI Authored` の付与状態を整え、レビュー完了時に `PR: AI Reviewed` を付与する。[`.github/CODEOWNERS`](.github/CODEOWNERS) に列挙された重要パスに触れる PR や判断に迷う PR には `Status: Needs Human` を付与し、`@nayuengin` の確認・判断へエスカレーションする。

1. **CI・品質ゲートの全通過**:
   - `.github/workflows/ci.yml`（必須チェック `Verify (Windows MSVC)`: `cargo xtask verify` と同等の全 11 ゲート — `stack-policy` / `docs-sync` / `third-party-notices` / アプリ＆`xtask` の `fmt`・`clippy --all-targets --all-features -D warnings`・`test`・`cargo deny` を並列 Windows MSVC ジョブで検証し `Verify (Windows MSVC)` で集約）が緑であること。
2. **技術契約と信頼境界**: 2 節の 5 契約および [`docs/WAV_PRESERVATION.md`](docs/WAV_PRESERVATION.md)・[`docs/MCP_REFERENCE.md`](docs/MCP_REFERENCE.md)・[`SECURITY.md`](SECURITY.md) の信頼境界を破っていないこと。
3. **CODEOWNERS と重要パスの確認**:
   - [`.github/CODEOWNERS`](.github/CODEOWNERS) は重要パスの所有情報（および外部 PR 時の通知先）として管理しており、GitHub のマージ条件としての Code Owner レビュー必須は設けない。
   - `.github/workflows/`、`SECURITY.md`、`AGENTS.md`、`deny.toml`、`src/audio/`、`src/mcp/guard.rs`、`src/mcp/plans.rs`、`src/metadata/edit.rs`、`src/metadata/artwork.rs`、`src/selection.rs`、`assets/nsis/`、`licenses/`、`xtask/src/dist_build.rs`、`xtask/src/bundle.rs`、`xtask/src/release/`、`xtask/src/verify.rs`、`xtask/src/stack_policy.rs`、`xtask/src/fs_safety.rs` 等の重要パスに変更がある場合（`.github/labeler.yml` でも自動付与される）、`Status: Needs Human` を付与してオーナー（`@nayuengin`）へ確認・判断をエスカレーションする。
4. **テスト・文書同期・依存告知の整合性**:
   - 不具合修正には回帰テスト、UI 変更には `egui_kittest` テスト＋実ウィンドウ目視確認、音声処理変更には [`docs/WAV_PRESERVATION.md`](docs/WAV_PRESERVATION.md) §5 の回帰テストが含まれること。
   - 3 節の同期ルールに従い、利用者向け情報が変わる変更では `README.md` / `README.en.md` / `docs/*` / `CHANGELOG.md` / `THIRD_PARTY_NOTICES.md` /（存在時は）`site/` が同一 PR で更新され、`cargo xtask docs-sync` と `cargo xtask notices --check` が通っていること。
   - 依存関係の自動更新は Renovate（[`.github/renovate.json`](.github/renovate.json) および Dependency Dashboard Issue）で管理する。Renovate の Cargo 更新 PR で静的リンクされる Windows 実行時クレートが変わった場合、CI の `third-party-notices` ゲートを通すため AI メンテナが `cargo xtask notices` で `THIRD_PARTY_NOTICES.md` を再生成して対象 PR ブランチへ反映する。major・Cargo `0.x` 破壊的更新・`eframe`/`egui` スタック・LGPL `mp3lame-*`・`xtask` の `zip` は自動マージせず精査（必要に応じ `Status: Needs Human`）する。
5. **AI 開発方針の遵守（全面許容・PR 開示必須）**:
   - 本リポジトリは AI によるコーディングを全面的に許容・歓迎する。
   - ただし、PR テンプレートの **AI Assistance Disclosure** に「使用した AI（ツール・モデル名）」と「担当範囲」が明記されており、説明と実 diff が一致していること、かつ投稿者による理解とローカル検証が完了していることを確認する。AI による作成・主要生成を含む PR には `PR: AI Authored` ラベルを付与する。
6. **非公開情報・個人識別子の混入ゼロ**:
   - テスト・ドキュメント・スクリーンショットに実環境パス・実機械名・個人情報・権利上問題のある音源や画像が含まれていないこと（例示値は `C:\Users\<user>` や `Example Artist` 等の中立な架空値を使う）。

### マージ条件

`main` ブランチへの変更はすべて Pull Request 経由で行う（**`main` への直接 push は禁止**）。PR は次の条件をすべて満たしたときにマージできる。

1. **PR 経由＋必須ステータスチェックの全通過**: `Verify (Windows MSVC)`（`cargo xtask verify` 全 11 ゲート）を含む必須ステータスチェックがすべて成功していること。失敗・未完了・スキップ状態のチェックを残したままのマージは禁止。
2. **PR テンプレート・文書同期・AI 開示・コミット規律の遵守**: PR テンプレートのチェック項目・3 節の文書同期・**AI Assistance Disclosure** が実 diff と一致しており、指摘事項が解消され、コミットが Conventional Commits に準拠し AI 帰属表記（`Co-Authored-By` 等）を含まないこと。

> [!NOTE]
> **承認レビュー必須・Code Owner レビュー必須なし**: オーナー（`@nayuengin`）単独アカウント＋AI メンテナで運用しているため、公開リポジトリの `main` Ruleset は PR 必須と必須ステータスチェック全通過のみを強制し、GitHub のレビュー承認必須（required approvals）および Code Owner レビュー必須は設定しない。[`.github/CODEOWNERS`](.github/CODEOWNERS) は所有情報の明示と通知（および `.github/labeler.yml` による `Status: Needs Human` 自動付与の基準）として運用する。

---

## 7. リリース手順

公開リリースの配布物は承認済み公開リポジトリ `nayuengin/noma-yeah` に対して `vX.Y.Z` タグで公開し、NSIS インストーラー（`NomaYeah_<version>_x64-setup.exe`）と同一タグの LGPL 再リンクキット（`v<version>-lgpl-relink-kit.zip`）の 2 資産を必ず揃える。過去版の LGPL 再リンク権を損なわないため、公開済み Release の自動削除（剪定）は行わない。

1. **リリース準備 PR（AI 実施可・PR 経由＋必須ステータスチェック全通過でマージ）**:
   - `Cargo.toml`（および `Cargo.lock`）のバージョンを更新し、必要に応じて `cargo xtask notices` で `THIRD_PARTY_NOTICES.md` を再生成する。
   - `CHANGELOG.md`、`README.md`、`README.en.md`、該当 `docs/`、および（存在時は）`site/` を同一 PR で同期し、外部コントリビューターへの謝辞（`(#123, @user)` 形式）に漏れがないか確認する。
   - `cargo xtask verify`（全 11 ゲート）がすべて通ることを確認する。
2. **タグ作成とリリースビルド・公開（オーナー判断・実行）**:
   - オーナーの確認・明示指示のうえ、バージョン一致のタグ `vX.Y.Z` を push する。
   - クリーンな `vX.Y.Z` タグから Windows ローカルで `cargo xtask release --tag vX.Y.Z`（事前確認には `--validate-only` / `--no-upload`）または `.github/workflows/release.yml`（`v[0-9]+.[0-9]+.[0-9]+` タグ push による自動起動、または `workflow_dispatch`［タグ一意確定時は `tag` 入力省略可、既定 `publish: false` でドライラン確認後に `publish: true`］；いずれも公開前に読み取り専用 `prepare` ジョブの `--no-upload` ドライラン検証を必ず通過し、`publish` ジョブのみ `environment: release`・`contents: write` で公開）を実行する。内部の `cargo xtask bundle` は `[profile.dist]`＋動的 `--remap-path-prefix`・`/PDBALTPATH:%_PDB%`・`+crt-static` で両 EXE をビルドし、ビルド機の個人パス 0 件・静的 CRT・ベア PDB 名および `legal/`・生成インストーラーの個人パス 0 件を自動検証する（通常の開発ビルド `cargo run` / `cargo build --release` とは `target/dist/` で分離）。
   - 任意の展開ツリーや個別バイナリの事後検査には `cargo xtask audit-paths [--allow-third-party-users] [--check-pe] <path>...` を使用する。
   - GitHub 自動生成リリースノートは [`.github/release.yml`](.github/release.yml) のカテゴリ分類を使用する。

---

## 8. 禁止事項（絶対に越えてはならない境界）

AI メンテナおよび開発エージェントは、以下の操作を **いかなる理由があっても実行してはならない**。

1. **赤い CI のマージ禁止**: 必須チェックが失敗・未完了・スキップされた PR をマージしない。テストの無効化、`stack-policy` / `docs-sync` / `third-party-notices` ゲートの回避、警告の安易な `#[allow(...)]` による黙殺も禁止する。
2. **利用者向け情報変更時の文書未同期放置禁止**: 仕様・版数・MCP ツール・対応形式・MSRV・保存先・依存クレートが変わる変更で、該当する `README*.md` / `docs/*` / `CHANGELOG.md` / `THIRD_PARTY_NOTICES.md` / `site/` の同期を先送りしない。
3. **秘密情報・個人情報の取り扱い禁止**: 個人トークン・署名鍵・未マスクの個人パス・権利上公開できない音声や画像をコミット・ログ・PR・Issue に含めない。
4. **`main` への直接 push・force push・履歴破壊の禁止**: `main` への直接 push、`main` および共有ブランチへの `git push --force`（`--force-with-lease` を含む）、公開済みタグや履歴・過去 Release（LGPL 再リンクキットを含む）の削除や書き換えを行わない。
5. **オーナーの明示指示なしの公開・リリース確定禁止**: リリースタグの push、GitHub Release の公開（Publish）、リポジトリの公開範囲・Ruleset・セキュリティ設定の変更をオーナーの明示的な指示・確認なしに行わない。
6. **判断に迷う範囲拡大・契約緩和の独断禁止**: RIFF byte-exact 契約の緩和、C2PA 除去のサイレント化、変換時の上書き許可、MCP Fail-Closed／`PathGuard`／`plan_id` の緩和、新規 `unsafe` の追加、外部ネットワーク通信・テレメトリの追加を独断で行わず、必ずオーナーへエスカレーションする。
7. **コミットへの AI 帰属表記の禁止**: コミットメッセージに AI ツールの `Co-Authored-By` 等の帰属表記を入れない（AI 使用の開示は PR 本文と `PR: AI Authored` ラベルで行う）。
