# Security Policy

## サポート対象

最新の `main` ブランチ、および直近 3 つの GitHub Release（公開初版 `1.4.2` 以降）を対象とします。
それより古い Release は、LGPL 再リンクキット等の配布アーカイブ維持以外のサポートを行いません。

## 脆弱性の報告

**公開 Issue や Pull Request として報告しないでください。**
公開リポジトリ `nayuengin/noma-yeah` の **GitHub Private Vulnerability Reporting**
（リポジトリの **Security → Advisories → Report a vulnerability**、または以下の直リンク）から非公開でご報告ください。

- <https://github.com/nayuengin/noma-yeah/security/advisories/new>

GitHub の非公開報告画面を利用できない場合は、`github@nayuengin.dev` 宛てにメールでお知らせください。

以下の情報があると迅速に対応できます:

- 再現手順と影響範囲
- 対象バージョン / コミット SHA
- PoC（可能な場合）
- 想定される CVSS スコア（任意）

## 対応方針（ベストエフォート・SLA なし）

本リポジトリはオーナー（`@nayuengin`）単独＋AI メンテナ体制でベストエフォート運用しており、**正式な SLA は設けません**。非公開の脆弱性報告は人間オーナー（`@nayuengin`）が直接確認し、報告された機密情報を公開や第三者提供することはありません。

以下は非拘束の対応目安です:

1. **受領確認** *(目安: 7 日以内)* — 非公開アドバイザリスレッドで受領を連絡
2. **トリアージ・範囲確認** *(目安: 14 日以内)* — 再現確認、対象範囲・深刻度の判定
3. **非公開修正・検証** — GitHub Security Advisory の一時非公開フォーク等で修正し、`cargo xtask verify`（全 11 ゲート）およびリリース前検証を実施
4. **協調リリースと公開** — 修正版リリース（NSIS インストーラーおよび LGPL 再リンクキット）を公開したうえで Security Advisory を公開（希望があれば報告者クレジットを記載）

## 脅威モデル

本アプリは **ローカル実行** の Windows アプリケーションであり、デスクトップ GUI（`nomayeah.exe`）とローカル stdio MCP サーバー（`nomayeah-mcp.exe`）の 2 バイナリで構成されます。現行版ではネットワーク通信・HTTP リスナーを持ちません。

主な保護対象は:

- ユーザーの音声データ（WAV / MP3 / OGG / FLAC）およびメタデータ・ジャケット画像（個人情報や C2PA 来歴情報を含む可能性）
- ローカルファイルシステムの境界（変換時の非上書き、直接編集時の原子的置換と検証、MCP 時の許可ルート隔離）
- アプリケーションデータ（プリセット `%APPDATA%\nayuengin\NomaYeah\`、Undo ジャーナル `%LOCALAPPDATA%\nayuengin\NomaYeah\undo\`、環境変数 `NOMAYEAH_DATA_DIR` で上書き可能）

想定する脅威と防御策:

1. **細工された音声ファイルによるメモリ破壊・DoS**
   - WAV は `src/audio/riff.rs` でチャンク長・4 GiB RIFF32 上限を検証。非 WAV タグは `lofty`、FLAC エンコードは純 Rust `flacenc`（32-bit 入力は明示拒否）を使用。
   - `[lints.rust] unsafe_code = "deny"` を維持（LAME FFI の 1 箇所のみ局所 `#[allow(unsafe_code)]`）。
2. **変換時のパストラバーサル・意図しない既存ファイル上書き**
   - 変換モードの入力はダイアログまたは D&D で選択した WAV に限定（`SelectionMode::ConvertWav`、symlink / NTFS reparse point 拒否）。
   - 出力先は `plan_outputs` / `plan_outputs_in_dir` / `plan_outputs_with_stems_in_dir` / `plan_outputs_with_template` が既定で入力と同じフォルダー、または利用者が変換設定・確認画面で明示的に選んだ出力先フォルダー（`validate_output_dir` で相対パス・未存在・reparse point・書込不可を拒否）に決定し、Windows 禁止文字・予約名・240 UTF-16 文字上限を検証したうえで、書き出し直前に `validate_output_path` で再検査し `atomic::write_noclobber` で新規作成する（元ファイルや既存ファイルは上書きせず番号を付けて回避）。
3. **元データ直接編集における TOCTOU・競合・ファイル破損**
   - 入口（`SelectionMode::MetadataEdit`）および書き換え直前（`validate_editable_target`）の二重で親ディレクトリ全階層と対象ファイルの symlink / NTFS reparse point・通常ファイル・拡張子（`.wav`/`.mp3`/`.ogg`/`.flac`）を検査（macOS では標準システムルートの symlink `/var` → `/private/var`、`/tmp` → `/private/tmp`、`/etc` → `/private/etc` のみターゲット検証後に受理し、ユーザー作成の symlink は拒否）。
   - GUI では非破壊ステージング＋保存前 Diff 確認、書き換え直前に `FileRevision`（サイズ＋更新時刻＋先頭/末尾 64 KiB SHA-256）の楽観ロック照合（不一致時は `stale_file` で中止）。
   - `src/audio/atomic.rs::write_replace` が同一ディレクトリの一時ファイルへ書き出して `sync_all()` し、**原子的置換の直前に一時ファイルを再パースして音声本体不変性と変更後タグを自己検証**（`verification_failed` 時は置換を中止し元ファイルを無傷で保持）。置換は safe Rust の `NamedTempFile::persist()` を使用。
   - リネーム時は Windows 予約名・禁止文字・衝突検出・2 段階大文字小文字リネームを強制し、保存成功ごとにバッチ単位のディスク Undo ジャーナルを記録（任意 `.bak` フルバックアップも選択可）。
4. **MCP サーバー経由の任意パス操作・意図しない破壊操作**
   - **許可ディレクトリ制（Allowlist Roots）＋ Fail-Closed**: `--allow-dir` / `NOMAYEAH_ALLOWED_DIRS` / 任意 `--accept-client-roots`（`file://` ローカルパスのみ、UNC/リモートホスト拒否）で許可ルートを登録。許可ルートが 0 件の状態では読み取りを含め全ファイル操作を `allowed_roots_not_configured` で拒否。
   - **厳密なパスガード（`src/mcp/guard.rs::PathGuard`）**: 全パス引数（音声・ジャケット画像・パッチ内画像パス・抽出先ディレクトリ・Undo 対象パス）に対し、絶対パス必須、`..` 拒否、親全階層の symlink / NTFS ジャンクション拒否（macOS では標準システムルートの symlink `/var` → `/private/var`、`/tmp` → `/private/tmp`、`/etc` → `/private/etc` のみターゲット検証後に受理し、ユーザー作成の symlink は拒否）、`canonicalize` 後の許可ルート配下照合、拡張子ホワイトリスト（音声 4 形式 / 画像 4 形式）、1 バッチ最大 1,000 ファイル上限を強制。
   - **`--read-only` 二重防御**: 書き込み系 12 ツールを `tools/list` から除外したうえで、直接呼出しも `read_only_mode` で拒否。
   - **2 段階コミット（`PlanStore`）**: 変更系ツールは既定 `dry_run: true` で Diff とワンタイム `plan_id`（既定 TTL 15 分、最大 32 件 LRU、適用後消費済み）を返却。単一ファイルかつ `expected_revision` 明示の単純タグ更新のみ `dry_run: false` の 1 コール実行を許容し、複数ファイル・リネーム・全消去は常に `plan_id` を必須化。
5. **ジャケット画像デコード DoS（デコード爆弾・過大メモリ消費）**
   - `src/metadata/artwork.rs` で入力サイズ上限 **32 MiB**、最大辺 **16,384 px**、最大総画素数 **64 MP**、および `image::Limits` によるデコードメモリ制限を強制（超過時は `image_too_large` / `unsupported_image_format` で拒否）。
6. **検索置換・書式テンプレートの正規表現 ReDoS・過大展開**
   - `src/metadata/actions.rs` は線形時間 NFA の Rust `regex` クレートにコンパイルサイズ上限 **1 MiB**（`MAX_REGEX_SIZE`）を設定。
   - `src/metadata/template.rs` は再帰深度上限 **8**、出力長上限 **64 KiB**、`$num` パディング幅上限 **64** を強制し、任意 UTF-8 入力で非 panic を `proptest` で検証。
7. **C2PA 来歴情報の意図しない残留・サイレント除去**
   - `src/audio/c2pa.rs` が WAV / MP3 / OGG / FLAC および PNG / JPEG / WebP ジャケットの C2PA を構造判定で除去。直接編集でも既定で除去しつつ、保存前 Diff プレビューおよび MCP dry-run に除去箇所を必ず明示し、温存切替も可能。
8. **サプライチェーン攻撃**
   - Renovate（[`.github/renovate.json`](./.github/renovate.json)、ルート `/` と `/xtask` の `cargo` および `github-actions`、3 日間の `minimumReleaseAge`・脆弱性アラート即時 PR）＋ PR/main CI（`.github/workflows/ci.yml`）と定期実行の RustSec 検査（`.github/workflows/security-audit.yml`）による継続監視。外部 Action はすべて完全な 40 文字コミット SHA で固定し、checkout に資格情報を残さない。

## セキュリティ関連ツール

- `cargo xtask verify`（`.githooks/pre-push` および `.github/workflows/ci.yml` による品質ゲート。`stack-policy`、`docs-sync`、`third-party-notices`、`deny.toml` を使ったルート・`xtask/` 双方の `cargo deny check` を含む全 11 ゲート）
- `.github/workflows/security-audit.yml`（定期実行で最新 RustSec DB に対してルート・`xtask/` 双方の `cargo deny check advisories` を実行）
- `tests/mcp_stdio.rs` / `tests/metadata_edit_journal.rs`（Allowlist 脱出・NTFS ジャンクション・`--read-only`・`plan_id` 期限切れ/二重消費・`stale_file`・ロックファイル無傷性の自動回帰テスト）
- Renovate（[`.github/renovate.json`](./.github/renovate.json)、`cargo`: ルート `/` および `/xtask`、`github-actions`: `/`）
