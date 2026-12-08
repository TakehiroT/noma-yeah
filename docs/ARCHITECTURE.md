# Architecture Decisions

非自明な設計判断の **理由** を残すログ。「なぜこの構造なのか」を
後から読む人（AI / 人間問わず）が 5 分で追えることを目標にする。

新しい判断を下した時は、このファイルに追記し、関連コードの頭コメントから
リンクする運用。

---

## 1. なぜ Rust だけで、画面は egui / eframe なのか

v1 は Tauri 2 + React（WebView2）だった。v2 で画面も Rust の egui に置き換えた。

**代替候補**: Tauri + React のまま / iced 0.14 / Slint / Dioxus（desktop）/ gpui・Xilem・Floem

**選定理由**:

- **バイト単位の WAV 保持が契約**。Rust なら `Vec<u8>` のままビット深度を選ばずに扱える
  （コアは v1 から変わらない）
- **WebView2 に依存しない**。exe 1つで動き、Node・pnpm・Vite・Tauri CLI の
  ビルド依存と、IPC 境界の二重定義（Rust の serde 型と TypeScript の Zod スキーマ）が消えた
- **アクセシビリティ**。egui は AccessKit で UI Automation に全コントロールを日本語名で出し、
  Tab とキー操作も通る。同じ条件の試作で iced はウィンドウ枠しか UIA に出なかった
- **描画は glow（OpenGL）**。試作で wgpu より exe が 3.18 MB 小さく、常駐メモリも少なかった
- Slint は UI を独自言語で書く、Dioxus のデスクトップ版は中身が WebView、
  gpui などは Windows での API がまだ安定していない

**トレードオフ**:

- OpenGL 2.0 以上が必要。GPU のない VM や一部のリモート デスクトップでは起動できない。
  そのときは `ui::run` がネイティブのダイアログで理由を出して終了する
- egui は 0.x 系で API がよく変わる。eframe / egui / egui_kittest は `=` で固定し、
  上げるときは3つ同時に別 PR にする
- WebView の DOM と違い、radio group の矢印キーや disclosure の UIA Expand は自前で実装した（[`src/ui/settings.rs`](../src/ui/settings.rs)）

## 2. なぜ `hound` crate を使わず自作 RIFF パーサなのか

`hound` は人気のある Rust WAV crate だが、書き戻し時に **`fmt `/`data` 以外の
チャンクを一切保持しない** 設計。

本プロジェクトの契約は「BWF `bext` / iXML / LIST INFO / id3 などの
メタデータチャンクを欠損させない」こと。

そのため [`src/audio/riff.rs`](../src/audio/riff.rs) で
**全チャンクをバイト列のまま保持する RIFF パーサ** を自作している（依存は `byteorder` のみ）。
さらに全量読込を避ける軽量経路として、PCM `data` チャンクを seek で読み飛ばしつつ非 `data` チャンクと `data_offset` / `data_len` を得る `RiffFile::read_without_data`（メタデータ読取用）と、`fmt ` 先頭最大 40 バイトのみをスタックに読み `data` と全付随チャンクを O(1) メモリ・I/O で読み飛ばす `RiffFile::parse_audio_layout`（ストリーミング WAV 試聴用、§30）を備えている。

`hound` は将来 `.wav` 以外の簡易処理が必要になった時に検討可。ただし
**data 書き戻しには使わない**（[`docs/WAV_PRESERVATION.md`](./WAV_PRESERVATION.md) の禁則事項を参照）。

---

## 3. なぜ CI と Release 公開経路を分離し、`cargo xtask release` に集約しているのか

このアプリは NSIS インストーラーのビルドに加えて、実インストール・GUI/MCP 起動確認・アンインストール残骸検査まで Windows 上で行う必要がある。外部 PR に対する品質検証は `.github/workflows/ci.yml`（`pull_request` / `main` push、権限 `contents: read`・秘密値なし、`cargo xtask verify` と同一の 11 ゲートを並列 Windows MSVC ジョブで検証し必須チェック `Verify (Windows MSVC)` に集約）と定期実行の `.github/workflows/security-audit.yml`（`ubuntu-latest` 上で `deny.toml` のクロスプラットフォーム設定に従い `cargo deny check advisories` を実行）が担い、リリース公開権限は PR 実行環境から完全に分離している。リリース実行系は [`xtask/src/release/mod.rs`](../xtask/src/release/mod.rs)（`cargo xtask release`）へ集約し、Windows ローカルまたは保護された `vX.Y.Z` タグの push／手動 `workflow_dispatch`（`.github/workflows/release.yml`、タグ一意確定時は `tag` 入力省略可、公開前に必ず読み取り専用 `--no-upload` ドライラン検証を通過し、公開 job のみ `environment: release`・`contents: write`）から同じパイプラインを呼ぶ。
このコマンドは clean な `vX.Y.Z` tag checkout を要求し、管理者権限・Node・Python・PowerShell を使わずに次を fail-closed で直列実行する。

1. 事前検証（OS、`git`/`gh`/`cargo`/`cargo-deny`/`cargo-packager`、`Cargo.toml` / `Cargo.lock` / `vX.Y.Z` tag の一致、`gh auth`、`GH_REPO` すり替え防止付きの承認済み公開リポジトリ `nayuengin/noma-yeah`・`PUBLIC` 検証、clean checkout、remote tag と default branch 到達性、既公開 Release の不変性）と排他ロック取得
2. `cargo xtask verify`（`stack-policy`、`docs-sync`、`third-party-notices`、アプリと `xtask` の rustfmt / clippy / test / cargo-deny の全 11 ゲート）
3. `assets/icons/` の PNG / ICO 整合検査と、repository 配下に限定した既存出力（`target/dist/bundle`, `release-assets`, `installer-smoke-logs`）の安全な削除
4. `cargo xtask bundle`（`[profile.dist]`＋動的 `--remap-path-prefix`・`/PDBALTPATH:%_PDB%`・`+crt-static` によるパス無し配布ビルド、両 EXE の個人パス 0 件・静的 CRT・ベア PDB 監査、`legal/` 7 文書および生成 NSIS インストーラーの個人パス監査、`cargo-packager --profile dist` による NSIS 単独ビルド、GUI `nomayeah.exe` + MCP サーバー `nomayeah-mcp.exe` の 2 バイナリ同梱、`currentUser`・英語/日本語・`legal/` 7 文書同梱）と `cargo xtask relink-kit`（決定論的 LGPL 再リンクキット `vX.Y.Z-lgpl-relink-kit.zip` 生成 + 自己検証）
5. `cargo xtask installer-smoke`（NSIS の silent install / 2 バイナリおよび `legal/` 7 文書同梱確認 / 両バイナリの PE バージョン照合 / MCP `--version`・stdio `initialize` ハンドシェイク確認 / GUI 6 秒起動生存 / silent uninstall と残骸消去確認）
6. `cargo xtask collect-assets`（2 資産収集: NSIS インストーラー + LGPL relink kit ZIP）、draft GitHub Release 作成、`sync-assets prepare`、upload、`sync-assets verify`（name / size / SHA-256 照合）、draft 公開

バージョンの正本はルート `Cargo.toml` の 1 ファイル（release 準備 PR で `Cargo.lock`・`CHANGELOG.md`・`README.md`・`README.en.md`・および存在時は `site/` と同時更新し、`docs-sync` ゲートで機械検証する）。
コマンドは `Cargo.toml` / `Cargo.lock` / `vX.Y.Z` tag の一致を検査し、自動修正はしない。版変更と公開を分離することで、
意図しない tag / release の生成を防ぐ。公開先は origin と一致する承認済み公開リポジトリ `nayuengin/noma-yeah`（`PUBLIC`）に限定し、
remote tag と default branch が HEAD を含むことも検査する。既存の公開済み Release は変更・削除せず、
途中失敗時は draft を残して再実行できる。

---

## ~~4. なぜ Vitest coverage は `src/lib/utils.ts` だけに絞っているか~~ (撤回: 2026-11-08)

React と Vitest は v2 で削除した。UI は egui_kittest のテストで確かめる（§20）。

---

## 5. なぜ clippy は default グループだけ使うのか <a id="clippy-lint-level"></a>

初期の `Cargo.toml` では:

```toml
[lints.clippy]
pedantic = { level = "warn", priority = -1 }
nursery = { level = "warn", priority = -1 }
```

を設定していた。しかしローカル品質ゲート（`cargo xtask verify`）の clippy 呼び出しは:

```
cargo clippy --all-targets --all-features -- -D warnings
```

で `-D warnings` により **全 warning が error 化**。pedantic の
`cast_possible_truncation` / `cast_sign_loss` / `must_use_candidate`
が RIFF パーサの必然的なバイト操作でトリガされ、scaffold 段階では
`#[allow]` を 50 箇所以上に散らす羽目になる。

成熟して「どの pedantic lint に従うか」を選別できるまで default のみ。
タイミングは RIFF のコードが安定した v0.2〜v0.3 を目安。

---

## 6. ファイル読み書きの境界（変換パイプライン / 直接編集 / MCP サーバー）

v1 は Tauri capabilities の `fs:scope` で読み書きできる場所を `$HOME` などに絞っていた。
v2 はネイティブアプリなので OS の権限がそのまま効く。代わりに、3 つの実行経路ごとに入口と書き込み境界を明示的に固定している。

### 経路 A: 変換パイプライン（元ファイル非変更・no-clobber）

- **入力**はファイル選択ダイアログ（`.wav` フィルター）か Explorer からのドロップで来たパスだけ。
  どちらも [`selection::resolve_for_mode`](../src/selection.rs)（`SelectionMode::ConvertWav`）を通り、WAV 以外の拡張子・フォルダー・
  シンボリックリンク / リパースポイント・重複はエラー行になる
- **出力**は [`pipeline::plan_outputs`](../src/pipeline/plan.rs) / `plan_outputs_in_dir` / `plan_outputs_with_stems_in_dir` / `plan_outputs_with_template` が既定で入力と同じフォルダー、または利用者が左の変換設定パネル／確認画面で選んだ任意の出力先フォルダー（`validate_output_dir` で相対パス・未存在・reparse point・書込不可を拒否）に名前を決める（既定サフィックス `.nomayeah`）。
  既存ファイルと元ファイルは上書きせず、` (2)` のように番号で避ける
- 変換の直前に [`pipeline::convert`](../src/pipeline/convert.rs) が `validate_input` /
  `validate_output_path`（および貼り付けジャケットの `validate_artwork_path`）でもう一度確かめ、書き出しは一時ファイルからの `atomic::write_noclobber` で行う
- 「出力先フォルダーを開く」は、実際に出力した**ファイル**のパスだけを
  `opener::reveal` に渡す（§16）

### 経路 B: 元データ直接編集（GUI「タグ編集」タブ）

- 入力は明示的な「タグ編集」タブ（常時「直接編集モード」帯＋左端 3 px 琥珀縦線で変換タブと視覚分離）でダイアログまたは D&D から追加された `.wav` / `.mp3` / `.ogg` / `.flac` のみ（`SelectionMode::MetadataEdit`、フォルダー走査時も symlink / NTFS reparse point は辿らず拒否）。
- 非破壊ステージング → 保存前 Diff プレビュー → 書き換え直前の親ディレクトリ全階層 reparse point 検査（`validate_editable_target`）→ `FileRevision` 楽観ロック → 同一ディレクトリ一時ファイルでの `atomic::write_replace`＋事後自己検証 → バッチ Undo ジャーナルの 7 重安全策を通す（詳細: §26）。

### 経路 C: ローカル MCP サーバー（`nomayeah-mcp`）

- LLM エージェントが任意パスを渡しうるため、`src/mcp/guard.rs::PathGuard` による **Allowlist Root 制＋Fail-Closed** を全ツールへ強制する（詳細: §27）。

### 読取専用の試聴・再生経路（GUI 専用）

- GUI の試聴・再生（[`src/playback/worker.rs`](../src/playback/worker.rs)）は `selection::resolve_for_mode` を通過した入力パスおよび `ConvertAudioReport.output_path` のみを `open_validated_readonly`（symlink / NTFS reparse point 拒否）で読取専用オープンする。変換後試聴を含め一時ファイルの書き出しは一切行わず、書込境界を増やさない（詳細: §30）。

### アプリケーションデータの保存先

- GUI / MCP 共有プリセット: `%APPDATA%\nayuengin\NomaYeah\presets.json`（[`src/preset.rs`](../src/preset.rs)）
- UI 表示・試聴設定（テーマ・表示倍率・動きを減らす・試聴音量 `playback_volume`）: `%APPDATA%\nayuengin\NomaYeah\ui_prefs.json`（[`src/ui/theme.rs`](../src/ui/theme.rs)）
- 直接編集 Undo ジャーナル: `%LOCALAPPDATA%\nayuengin\NomaYeah\undo\`（[`src/metadata/journal.rs`](../src/metadata/journal.rs)）
- いずれも環境変数 `NOMAYEAH_DATA_DIR` で上書き可能（ポータブル運用・自動テスト隔離用）。

上記以外の任意パスへ書き出す経路を足したくなったら、まず代替で済ませられないかを検討し、必要なら PR で議論する。

## 7. なぜ過去 Release を自動削除しないのか（セキュリティサポート範囲との分離）

非公開開発期には Release 数を最大 3 件へ剪定する `--prune-old-releases` を備えていたが、公開 OSS 配布では過去のバイナリ受領者が後からでも対応する LGPL 再リンクキット（`vX.Y.Z-lgpl-relink-kit.zip`）を入手できる状態を維持する必要がある。そのため、[`xtask/src/release/mod.rs`](../xtask/src/release/mod.rs) では旧 Release 削除処理（`gh release delete`）を撤去し、`--prune-old-releases` 引数は fail-closed で拒否する契約へ改めた。

セキュリティ修正のアクティブなサポート範囲は引き続き [`SECURITY.md`](../SECURITY.md) に従い直近 3 つの GitHub Release（現行版 `n`・前版 `n-1`・前々版 `n-2`）に限定し、それ以前の Release は LGPL 再リンクキットを含む配布アーカイブの維持のみを行う。

---

## 8. なぜエラーは `AppError` と `ProcessingError` の2つなのか

コアは `thiserror` の [`AppError`](../src/error.rs) を返す。`std::io::Error` を抱えるので
`Clone` にならない。キューの行は失敗を保持して何度も描くため、
`ProcessingError`（`code` / `stage` / `path` / `detail` / `retryable` の平らなデータ）に変換して持つ。

- `retryable` が「失敗だけ再試行」に出すかどうかを決める（`Session::can_retry`）
- `stage == "selection"` の行は試行に数えない（完了サマリーの母数から外す）
- 画面に出す理由は `detail` ではなく `code` から引いた日本語の文（[`error::reason_ja`](../src/error.rs)）にする。`detail` の英語は MCP の利用者とログのために残す。`#[error(...)]` の文を日本語にすると MCP の応答が変わるため、文の翻訳は画面の側で行う（§4.10、U13）。アプリ自身が日本語で書いた `detail`（選択時の検査、計画の検査）だけはそのまま出し、未知のコードは一般的な日本語の文にする

v1 では `AppError` を serde で JSON にして IPC で渡していた。v2 の GUI 内部では IPC がなくなった一方、MCP サーバー（[`src/mcp/guard.rs`](../src/mcp/guard.rs)）が `McpToolError`（`code` / `stage` / `path` / `detail` / `retryable` / `suggestion`）を `CallToolResult { is_error: true }` の `structuredContent` として返す際にも `AppError` と同じエラーコード体系を共有している。試聴・再生の失敗（`PlaybackNoDevice` / `PlaybackDeviceBusy` / `PlaybackDeviceDisconnected` / `PlaybackFileMissing` / `PlaybackUnsupported` / `Playback`、`stage == "playback"`）も同じ `AppError` → `ProcessingError`＋`reason_ja` 経路で試聴ドックへ表示し、既存 MCP エラー応答へは影響させない。

## ~~9. なぜ pnpm 固定なのか~~ (撤回: 2026-11-08)

package.json と pnpm を v2 で削除した。開発ツールは `cargo xtask` に移した。

---

## 10. ドキュメントの言語方針

- トップレベルの入口は日本語の [`README.md`](../README.md) を主とし（GUI が日本語のみのため、ドキュメントサイトもルート＝日本語・`/en/`＝英語で統一）、英語版 [`README.en.md`](../README.en.md) と相互リンクする
- `docs/`・`CONTRIBUTING.md`・`SECURITY.md`・`CODE_OF_CONDUCT.md` は日本語メンテナを中心に運用するため日本語で保守する（`CHANGELOG.md`・`THIRD_PARTY_NOTICES.md`・`docs/MUTATION_TESTING.md` は英語）
- ソースコードのコメントとコミットメッセージは英語で統一する

---

## 11. Basic/Advanced の段階開示境界と変換主役 2 ペイン構成（Issue #78・UX 再設計 v2）

**代替候補**: 全設定を1画面に並べたまま維持 / 上部 1 行帯＋常設タグ表＋常設タグインスペクタ（旧 UI 再設計 v1） / モーダルでの詳細設定

**選定理由**:

- 初回表示で詳細設定やタグ編集欄が主要導線を圧迫する課題に対し、UX 再設計 v2（§29）では変換ワークスペースを **「変換主役・タグ従」の 2 ペイン構成** へ再構築した
- **Basic（常時表示）**: 広幅（論理幅 `>= 900 pt`、`900 pt` は幅 `320 pt`、`960 pt` 以上は幅 `344 pt`）の既定モード（`ConvertViewMode::ConvertFocus`）では、左ペインの **「変換設定パネル」**（[`settings::show_convert_settings_panel`](../src/ui/settings.rs)）へ「用途から選ぶ（3 チップ＋`管理…`、重複要約行なし）・無音を整える（44 pt 一体部品＋`無音正規化` 札）と 3 ゾーンラベル付き 52 pt 無音定規＋`冒頭`/`末尾` ms 欄＋値明示 3 チップ・用途説明付き 2×2 出力形式カード（高さ 52 pt、WAV / MP3 / OGG / FLAC、`出力する形式` 見出し＋`複数選べます` 札）・第 4 節「出力先と詳細」（既定時は `入力と同じフォルダー`＋`[変更…]` 同行配置、別フォルダー時は短縮パス＋`[入力と同じに戻す][変更…]` 1 行統合＋`.nomayeah` リアルタイム出力名例＋1 行注記）」を対称 24 pt 節区切り（`section_divider`）で並べ、別フォルダー・`> 2000 ms`・形式ガード警告の同時点灯時を含め `1120×760 @ 100%` で縦スクロールなしに収める（§31、`A27`）。狭幅（`< 900 pt`）では上部のコンパクト 2 段バー＋前面オーバーレイの変換設定ドロワー（`SC-15`）へ畳む
- **Advanced（段階開示）**: 第 4 節「出力先と詳細」見出し行の **`詳細設定…`**（歯車アイコン付き、[`settings::show_advanced_panel`](../src/ui/settings.rs)、既定閉じ、右／前面ドロワー展開）へ「`.nomayeah` 接尾辞・MP3 CBR/VBR・OGG 音質/モノラル/タグ出力・自動フェードアウト・WAV メタデータコピー・C2PA を残す・WAV/ID3 書き込み方式」を集約し、各専門項目の直下に 14 px の平易な日本語説明と `paint_info`（丸に `i`）のその場ホバー解説を添える。既定値のままで大半のユースケースが成立する項目を奥へ倒す境界基準は変えていない
- 自動フェードアウトの有効/無効トグル自体も Advanced 側に置いた
  （detail スライダーだけでなく機能全体を段階開示。理由: フェードアウトは
  cosine² 減衰という専門的な処理で、有効化した上でパラメータ調整が
  前提になる一体の機能のため）
- **タグ調整の任意展開（従のサブモード）**: 既定画面（`ConvertViewMode::ConvertFocus`）の右ペインは空状態（目的 1 文＋連動前後無音比較図解＋ドロップ領域）または変換列のみの曲一覧とし、タグ列・タグ入力欄を一切出さない（`A22`）。曲一覧バー右端の **`タグも整える`** を押したときだけ **`ConvertViewMode::TagAdjust`** へ切り替わり、左設定パネルが上部 40 pt の設定要約帯（`settings::show_tag_adjust_summary_bar`）へ畳まれ、タグ列・タグ道具バー・右 320 pt タグ調整パネル（`全 N 曲に共通`／`選択中の M 曲だけ` の明示セグメント切替付き）が開く
- **確認・実行中の読み取り専用サマリー化（`A19`）**: 任意確認画面（`SC-11`）では灰色ロックされた操作パネルを残さず全幅の読み取り専用設定サマリー（ライブ出力先変更つき）へ切り替え、変換実行中（`SC-12`）は左パネル／狭幅設定ドロワーを読み取り専用の「変換中の設定」カードへ置き換える
- **ラベル付き無音定規（`labeled_silence_ruler`、高さ 52 pt 固定）**: 上段に 3 ゾーン名（`冒頭の無音`／`曲の音`／`末尾の無音`、`2000 ms` 超時のみ `{ms} ms（上限超）` を上段ラベル行へインライン表示して高さジャンプを防ぐ）、中段に破線無音区間＋ブランドグラデーション音帯＋両端 32×32 px つまみ（ドラッグおよび左右矢印 50 ms／Shift 250 ms）を並べ、`<= 2000 ms` 時は直下の入力欄と重複する下部 ms 値を排して、空状態の前後無音比較図解ともリアルタイム同期する。無音正規化オフ時は単一バー「無音はそのまま（長さは変えません）」へ切り替える
- **条件付き試聴ドックとの共存（§30）**: 試聴コントローラを左パネルへ常設せず、未再生時は高さ `0 pt` で隠して試聴中だけ一覧／確認表の下端・実行バー直上へ展開する（[`src/ui/playback_bar.rs`](../src/ui/playback_bar.rs)）。広幅 `ConvertFocus` では右ペイン下端（右前面ドロワー展開時は `INSPECTOR_WIDTH` 分縮小）、`TagAdjust` 広幅では左一覧ペイン下端、狭幅・確認画面では全幅、超短高 `V4`（`<= 420 pt`）では単行 `40 pt` へ縮退させることで、`V6` 左パネルの縦スクロール 0 契約と `V1` の曲一覧表示行数を損なわずに、左の無音定規操作を 0 ms で試聴へ反映できる

**トレードオフ**:

- MP3 選択直後にビットレートを見せたいユーザーは「詳細設定…」を開く一手間が
  増える。ただし既定値（CBR 128 kbps）が示されない場合でもサイレントに
  適用されるため、動作としては安全側
- OGG 単独かつタグ出力なし（既定）の状態で「タグも整える」を開いたときは表上に案内帯と「タグを書き込む設定へ切替」ボタンを置き、タグ調整パネル側の編集を無効化して効かない入力を防ぐ

**関連コード**: [`src/ui/settings.rs`](../src/ui/settings.rs)、[`src/ui/convert_inspector.rs`](../src/ui/convert_inspector.rs)、[`src/ui/mod.rs`](../src/ui/mod.rs)

---

## 12. 進捗と完了サマリーは、トラックシートとは別の下端実行バー（`Role::Status`）にする

v1 で、キュー全体を `aria-live` にすると1行の更新ごとに全文が読み上げ候補になる問題があり、
進捗（N / M 件）と完了サマリーを専用の `role="status"` に分けた（Issue #78 AC3 / AC6）。

UX v2 では下端固定の実行バー（高さ 56 px）の左側に AccessKit の `Role::Status` 領域を置き、
待機時の平易な要約（14 px、`N 曲を変換（冒頭 500 ms、末尾 1000 ms ／ WAV）` 等。旧 22 px の冗長件数表示は廃止）、
実行中の進捗（`done / total` と処理中ファイル名）、
完了時の結果（「N ファイルを変換しました」「成功 N、失敗 M」「N 件すべて失敗しました」「変換を開始できませんでした…」）を色だけでなくアイコン（`✓` / `▲` / `✕`）と文言で区別する。
左パネルの押せる出力形式カード（チェックボックス＋枠線＋用途 1 行）と区別するため、変換表の出力形式状態・タグ編集表の形式札・試聴ドックの形式札はすべて枠線なしの Segoe UI Semibold 12 px（字間 +0.5 px）／緑 `✓`／赤 `✕`＋理由行として「押せない状態は枠なし」に統一し（AC6、`A28` / `A30`、§31）、AccessKit 名にも形式と状態を併記する。

右端の主ボタンは単一関数 `primary_action_for_convert` / `primary_action_for_metadata`（A9）で全フェーズに対し一意に 1 つだけ決める。
変換は元ファイル非変更かつ左パネルに設定と出力名例が常時見えるため、準備時の主ボタンを **`変換を開始`**（1 クリック即実行）とし、事前確認したい人向けに **`出力内容を確認…`** を隣に並べる（任意確認画面 `SC-11` の主ボタンは `この内容で変換を開始`）。
完了後の変換実行バーは、再試行可能な失敗があれば **`失敗した曲だけ再変換`**、出力ファイルがあれば **`出力先フォルダーを開く`**、出力なし失敗なら **`新しい曲を変換`** を主ボタンとし、副ボタンに **`出力ファイルのタグを編集`**・**`新しい曲を変換`** を並べる。
一方、タグ編集は元ファイルを書き換えるため、準備時は必須の保存前差分確認へ進む **`変更を確認して上書き保存 (Ctrl+S)`**、確認画面（`SM-12`）では **`上書き保存を実行`** を主ボタンにする。
さらに一括ツール展開時（`SC-08` / `SM-09`）はパネル内の **`プレビューを適用`** を画面唯一の `Tone::Primary` とし、下端実行バーの主ボタンを理由付きで待機へ退避させて未適用実行を防ぐ（A20）。試聴・再生 UI（行再生ボタン・試聴ドック・A/B セグメント）も `bg.selected`＋`signal` 枠線のみを使い `Tone::Primary` 塗りを持たないことで主ボタン単一性を維持し（A23）、試聴ドック側の `Role::Status` には連続再生時刻を流さず状態遷移の離散通知（`PlaybackSession::status_announcement()`）だけを出してスクリーンリーダーの読み上げ妨害を防ぐ（A24）。

変換完了時（`SC-13`）は曲一覧上部に完了サマリー帯（完了曲数・無音正規化件数・目標無音長）を置き、表には追加クリックなしで全曲の **`長さ（前→後）`・`冒頭無音（前→後）`・`末尾無音（前→後）`**（狭幅はファイル名直下のサブ行）を表示する（A21）。完了行クリックで開く「変換結果の詳細」右ドロワーから、無音増減内訳・フルパス・単曲「変換待ちに戻す」も扱える。

上端ヘッダーには現在のワークスペースの役割（変換時は `変換：元のファイルは変更しません`）と実行状況インジケーター（`変換中 done / total` と 2 px ブランドグラデーション進捗線、狭幅時はヘッダー下端線へフォールバック）を配置し、「変換」「タグ編集」のどちらを開いていてもバックグラウンド実行の進行と完了（「変換完了 N 件」）を常時把握できる。タグ編集タブは琥珀アクセント＋`直接編集` 札＋ヘッダー直下の常時 32 pt「直接編集モード」帯＋左端 3 px 琥珀縦線で変換タブと視覚分離している（AC8）。

実行バーに状態とすべてのボタンが並ばないとき（720 × 560 の 150%）は、主ボタン以外の操作を主ボタンの左の「ほかの操作」メニューにまとめる（必要な幅は前のフレームで計測）。
タグ編集の下端バーも同じ関数（`queue::execution_bar`）で描き、準備と確認で変更件数の数え方を一致させる（変換は計画時の設定で `resolve_track` を通し、タグ編集は保存前 Diff `FileDiff` と同じく項目数・ジャケット変更ファイル数・名前変更数を数える）。

1 曲変換するたびに、ヘッダーと実行バーの進捗線を 280 ms かけて新しい長さへ寄せる（`cubic_out`）。新しい実行で値が小さくなるときは戻す動きを見せず、すぐに切り替える。「表示」メニューの「動きを減らす」では、この動き、ドロワー／パネルと確認ビューの 160 ms のフェード、処理中表示の下辺を走る線をすべて止める。

**関連コード**: [`src/ui/queue.rs`](../src/ui/queue.rs)、[`src/ui/metadata_tools.rs`](../src/ui/metadata_tools.rs)、[`src/ui/mod.rs`](../src/ui/mod.rs)

## 13. キーボードのフォーカスは、`signal` トークンの 2 px の枠で一元的に示す

v1 は Tailwind の `@utility focus-ring` で `:focus-visible` に枠を出していた。

egui では、フォーカスを持つウィジェットは `active` の見た目で描かれる。
[`theme::visuals`](../src/ui/theme.rs) で墨（Ink）・紙（Paper）それぞれの `active.bg_stroke` を
`Palette::signal` トークンの 2 px にし、自前で描くウィジェット（ドロップ領域、ボタン、チェックボックス、
ラジオ、形式カード、詳細設定の開閉、タブ等）は `theme::focus_ring` で同じ 2 px の枠を外側 2 px 離して描く。

キーボード操作と線画の基盤は次のとおり。

- 表は 1 つの Tab 位置にまとめ、セルのあいだは矢印、Home / End、Ctrl+Home / End、Page Up / Down で動く（[`src/ui/grid.rs`](../src/ui/grid.rs)）。Space で行の選択、Shift+上下で範囲選択、Enter か F2 でセルを編集し、確定や取り消しのあとはフォーカスがセルに戻る。行の選択ボックスと全選択のボックス（変換）はクリックだけを受け、Tab 位置にしない。セルの枠はセルの内側に描き、隣のセルにかからない。egui は、セルがフォーカスを取った最初のフレームでは矢印をフォーカスの移動、Esc をフォーカスの解除として扱うので、表はその移動を打ち消してセルにフォーカスを戻す
- 無音定規のつまみと試聴シークバーの再生ヘッドは色面・波形の上に枠が乗るので、`theme::focus_ring_haloed` で枠の両側に 1 px の `bg.surface` を敷く（紙では `brand.to` が `signal` と同じ色のため）
- F6 / Shift+F6 で、**ヘッダー、変換設定、ツール、表、詳細・編集パネル、試聴バー、実行バー** の 7 領域を順に移る（[`src/ui/keyboard.rs`](../src/ui/keyboard.rs) `Region::ORDER`）。試聴バー（`Region::Playback`）が非表示のフレームは自動的にスキップされる。各領域の先頭に 1 フレームだけフォーカスを取る目印を置き、次のフレームで Tab と同じ仕組みで最初の部品へ渡す。前のフレームに描かれた領域だけを巡る
- 試聴・再生ショートカットは表の `Space`（行選択）および矢印キーと一切衝突しない配置とし、`Ctrl+Space` / `P`（試聴・一時停止）、`B`（変換前⇔変換後）、`[` / `]`（冒頭／末尾ジャンプ）、`J` / `L`（±2 秒、Shift 併用 ±10 秒、タグ保存確認画面 `SM-12` を含む）、シークバーフォーカス時の `←` / `→` / `Home` / `End`、`M`（ミュート）、音量フォーカス時の `↑` / `↓`、既存優先度末尾の `Esc`（試聴停止・ドック閉鎖）を `keyboard::KEYS`（全 25 件）へ収めている
- F1 でキーボードショートカットの一覧を開く。一覧はほかの層を止める egui のモーダル層に置くので、開いているあいだ Tab は一覧の中だけを回り、Ctrl+Enter などの操作は届かない。プリセットの登録・管理のダイアログも同じモーダル層に置いた。ドロワー／インスペクタのパネルと確認ビューにも `Role::Dialog` と名前を付ける。ただし、これらはその場で表と入れ替わる面で、主ボタンは実行バーにあるので、Tab を面の中に止めない
- 線は 1 物理画素で描く。`theme::hair` は `1 / pixels_per_point` で、150% でも区切り線と部品の枠がにじまない（B5）。倍率が変わると `theme::sync_hairlines` が egui 自身の部品の枠も描き直す。フォーカスの枠、選択の枠、アイコンの線は物理画素に合わせず、点の単位の太さのまま描く

**トレードオフ**: `:focus-visible` と違い、マウスでクリックした直後にも枠が出る。

## ~~14. なぜ E2E に Playwright ではなく WebdriverIO + `@wdio/tauri-service` を採用したのか~~ (撤回: 2026-11-08)

WebdriverIO の E2E は v2 で削除した。後継は §20 の egui_kittest テストと、PR ごとの実機確認。

---

## ~~15. なぜ WebdriverIO E2E の `wdio:*` capability を `src-tauri/capabilities/` に直接コミットしないのか~~ (撤回: 2026-11-08)

Tauri capabilities ごと v2 で削除した。

---

## 16. 「出力先フォルダーを開く」は出力ファイルのパスを渡して、Explorer でそのファイルを選ぶ

`opener` crate の `reveal`（Windows では `SHOpenFolderAndSelectItems`）は、引数の**親**フォルダーを
開いて引数そのものを選択する。そのため出力**ファイル**のパスをそのまま渡す。
フォルダーを渡すと「出力フォルダーの1階層上が開き、出力フォルダーが選択される」だけになる
（v1 のセキュリティレビュー HIGH-1 で見つかった食い違い）。

- 渡すのは `ConvertAudioReport.output_path`（実際に出力したファイル）だけで、
  ユーザーが入力した任意のパスを渡す経路はない
- `opener::reveal` は COM を MTA で初期化する専用スレッドで動くうえ、Explorer の応答を待つ。
  UI スレッドを止めないよう、さらに別スレッドから呼び、失敗だけを
  「出力先フォルダーを開けませんでした。…」（タグ編集側は「ファイルの場所を開けませんでした。…」）として画面に戻す

**関連コード**: [`src/ui/mod.rs`](../src/ui/mod.rs) の `App::reveal`

## ~~17. なぜ E2E の `driverProvider` を `external`（msedgedriver）から `embedded` に切り替えたか~~ (撤回: 2026-11-08)

WebdriverIO と WebView2 を v2 で削除した。

---

## 18. なぜ C2PA だけは byte-exact 契約の例外として取り除くのか（Issue #136）

**代替候補**: 全チャンクを保持したまま（v1.3.0 まで）/ 目印の文字列（`c2pa`・`jumb`）を検索して消す /
`id3` crate で ID3 タグ全体を読み直して書き直す

**選定理由**:

- 生成 AI の素材（AI 生成の WAV やジャケット画像）には C2PA が入っており、
  非 data チャンクを byte-exact で保持すると、そのまま出力と MP3 の ID3 に移る。
  既定で外し、詳細設定の「C2PA を残す」で従来どおりの出力も選べるようにした
- 入り場所は C2PA 2.2 仕様 Appendix A.3 の定義どおりに構造で判定する。RIFF は識別子
  `C2PA` のチャンク（A.3.6）、PNG は `caBX` チャンク（A.3.2）、JPEG は APP11 の JUMBF
  セグメントのうち superbox の `jumd` が Manifest Store の type UUID
  `63327061-0011-0010-8000-00AA00389B71` を持つもの（A.3.1、11.1.4.2）と、同じ box
  instance number（`En`）の続きのセグメント、ID3 は MIME type が `application/c2pa`
  （旧称 `application/x-c2pa-manifest-store`）の GEOB（A.3.4、11.4）。JPEG は最初の SOS で
  走査をやめ、圧縮データは読まずにコピーする。文字列検索では、画素データ中の偶然の一致
  （4 バイトの `jumb` など）まで壊しうる
- `id3 ` チャンクは、該当する APIC の画像バイトと GEOB フレームだけを差し替え、ほかの
  フレーム・padding はバイト単位で写す。`id3` crate で書き直すとテキストの文字コードや
  padding まで変わり、「C2PA だけを外す」にならない
- 除去は `pipeline::convert` の読み込み直後および `metadata::artwork` / 各形式コーデックで一貫して行う。WAV / MP3 / OGG（タグ出力時）/ FLAC に加え、新規貼り付けジャケットの PNG `caBX`・JPEG APP11 JUMBF・WebP `C2PA`（C2PA 2.2 Appendix A.3.5）も構造判定で除去する
- 元データ直接編集モードでも変換モードと統一して既定 `strip_c2pa: true` とするが、黙って消えないよう **保存前確認画面（[`src/ui/confirm.rs`](../src/ui/confirm.rs)）および MCP dry-run 応答に `c2pa_removals` として除去箇所を必ず明示** し、確認画面内のトグル／引数 `strip_c2pa: false` で温存も選べるようにした。UI 上では自動 C2PA 除去を利用者自身のタグ編集（`edited` 紫丸点）と混同させないよう中立の `[自動]` バッジ＋平易な日本語（`AI 来歴情報（C2PA）を除去`）で分離表示し、`id3:GEOB` / `riff:C2PA` 等の内部識別子は行詳細を展開したときだけ平易な所在説明付きで開示する（`C3-v2` / `C7-v2`）

**トレードオフ**:

- ID3v2.2、タグ全体の unsynchronisation、拡張ヘッダー、圧縮・暗号化などのフラグ付きの
  フレームは解釈せず、そのまま残す。実ファイルで見つかったら対応する
- C2PA を含む `id3 ` チャンクはサイズが変わるため、入力と出力の `id3 ` チャンクは一致しない
- `audio::normalize_file`（UI からは使わない WAV だけの経路）は対象外で、従来どおり全チャンクを保持する

**関連コード**: [`src/audio/c2pa.rs`](../src/audio/c2pa.rs)、
[`src/pipeline/convert.rs`](../src/pipeline/convert.rs)

---

## 19. 画面の状態は `Session` にあり、UI はそれを読んでコマンドを返すだけ

**代替候補**: egui のウィジェットがキューを直接書き換える / React 版のようにフックごとに状態を分ける

**選定理由**:

- キューの状態機械は PR1 で [`session::Session`](../src/session/mod.rs) に移してある。
  `Session::apply(Command | WorkerEvent) -> Vec<Effect>` は純粋な関数で、スレッドを起こすのは
  [`session::worker`](../src/session/worker.rs) だけ
- [`ui::App`](../src/ui/mod.rs) が持つのは変換系の `Session` / `Worker`・編集中の `Settings`、直接編集系の `MetadataSession` / `MetadataWorker`、試聴系の `PlaybackSession` / `PlaybackWorker`、
  それに画面だけの状態（ワークスペース `AppMode::{Convert, Metadata}`、変換サブモード `ConvertViewMode::{ConvertFocus, TagAdjust}`、詳細設定・狭幅設定ドロワー・完了詳細ドロワーの開閉、閉じる操作の保留、フォルダーを開けなかったエラー、
  ダイアログ表示中、および `ui_prefs.json` へ永続化するテーマ・倍率・動きを減らす・試聴音量の設定）だけ。ウィジェットはキューを書き換えず、`Action` を返す。
  フレームの最後に `App::handle` がそれを各 reducer へ渡し、返った `Effect` を対応する worker へ送る
- 無効化と表示の条件は、`Session::phase` から作る `ui::Run`（Idle / Planning / Ready /
  Running / Stopping。React 版の `runState` と同じ）の1か所で決める。「設定とキュー操作は Idle だけ」
  「× は Planning / Running / Stopping の間は待つ」などをウィジェットごとに書き直さない
- 計画できる行・再試行できる行の判定は `Session::can_plan` / `can_retry` にあり、
  ボタンの表示と `BeginPlan` / `RetryFailedDirect` / `ProcessAll` / `RetryFailed` が同じ条件を使う。UX v2 の 1 クリック即実行（「変換を開始」）は `Command::BeginPlan { settings, auto_start: true }`、任意プレビュー（「出力内容を確認…」）は `auto_start: false` として同一の計画・検証経路を通り、実行時スナップショット固定と安全検査を崩さない。また確認画面からのライブ出力先変更（`Command::ReplanOutputDir`）と完了／失敗行の待機差し戻し（`Command::RequeueTrack` / `Command::RequeueAllCompleted`）も同じ reducer に収めている
- 変換ワークスペースのトラックシート用状態（[`src/session/tracksheet.rs`](../src/session/tracksheet.rs)）も同じ純粋 reducer に統合した。ファイル追加時に `Effect::ReadMetadata` を返して worker が `RiffFile::read_without_data`（PCM `data` ペイロードを seek で飛ばす軽量読込）で入力タグ・長さ・C2PA を非同期取得し、`WorkerEvent::MetadataRead` で `InputMetadata` へ反映する。複数形式選択時や完了後も `Session::track_rows` が同一 `source_id` を 1 曲 1 行（`TrackRow`）に束ね、`TrackSelection`（クリック / Ctrl / Shift / 全選択）と 4 層合成 `resolve_track_metadata`（入力 < ルール < 共通 < 個別）を純粋関数で計算する。また `Session::last_run_settings` と行ごとの目標無音長・実適用正規化設定（`FileEntry::applied_silence_target` / `FileEntry::applied_normalize`）を保持し、`TrackRow::silence_result()` が複数回の実行を跨いでも各曲の検出無音→目標無音と適用状態を返し、完了後の実出力 A/B 座標（`CompletedTiming`）と末尾ジャンプも各行自身の適用設定を保持する（後続バッチの設定で上書きされない）ことで、MCP スキーマを変えずに完了画面の 0 クリック無音変化表示（`A21`）と正確な完了後 A/B 試聴を実現する。入力タグと同値の編集は no-op として畳み（A17）、未編集 WAV の計画時は `metadata_patch == None`（A14）を保つ
- 計画段階（`Phase::Planning`）で `PlanRequest` / `PlanBatch` に入力スナップショットと有効パッチ・書き込み設定を載せて worker へ渡し、worker が既読 `InputMetadata::Loaded` を再利用しつつ `plan_conversion_metadata_from_snapshots` で各行の `PlannedConversionMetadata`（変更前後の差分・C2PA 除去箇所・WAV `LIST/INFO` 未対応項目や OGG タグなし等の形式制限警告）を計算して `PlannedBatch::metadata` 経由で `PlannedEntry::planned_metadata` へ返す（`Session::apply` にディスク I/O を一切入れない設計を維持）。UI 層では [`src/ui/confirm.rs`](../src/ui/confirm.rs) の共通インライン確認ビューを変換（`Phase::Ready`、任意プレビュー）とタグ編集（`MetadataPhase::PreviewingSave`、必須の保存前確認）の双方で共有し、全行共通の変更を表上部に 1 回集約・行ごとの固有差分と展開式縦 before → after 差分を表示する。変換側でタグ未編集（ルール・共通・個別パッチなし）のときはタグ列・空タイトル注意を出さず（`A22`）、両ワークスペースとも利用者編集と自動 C2PA 除去を構造・描画・AccessKit 名で明確に分離する（`C3-v2` / `C7-v2`）
- 変換側のツールとルール（段階 3）も同じ reducer に置く。`Session` は「あとから追加した曲にも適用する」ルール（`TagAction` の列、MCP とプリセットの `transform_actions` と同じ型）と出力ファイル名の書式（`filename_template`）を持ち、ルールは曲の追加・削除・入力タグの読込・ルール変更のたびにキュー全体へ表示順で評価してルール層（曲ごとの `TagPatch`）として保持する。連番と曲名リストは並びと件数で結果が変わるので、形式ごとや再試行の部分集合で評価しない。worker には `transform_actions` を渡さず、計画時に `compose_conversion_patch(ルール, 共通, 個別)` で合成したパッチだけを渡す。ルールの入力は出力が受け継ぐタグ（`copy_metadata` か WAV 出力のときは入力タグ、ほかは空）にそろえ、UI が毎フレーム `SetInputTagsInherited` で同期する。出力名は reducer が 4 層の結果から語幹を作って `PlanBatch::output_stems` で渡し、worker は `plan_outputs_with_stems` で再度無害化してから衝突回避する。名前を作れない曲があるあいだは計画を始めず、行と実行バーで理由を示す。タグの編集・ツールの適用・ルール・出力名の変更は Idle のときだけ `Undo` / `Redo`（200 段、同じ項目の連続入力は 1 段に合体）で戻せる
- ツール（ファイル名からタグ、曲名リスト、連番、タグからタグ、タグからファイル名＝変換では出力ファイル名、置換・整形）は [`src/ui/tools.rs`](../src/ui/tools.rs) に両ワークスペース共通で置く。開いたツールはインスペクタの場所にフォームを出し、結果は表のセルに点線の下線付きで出す（UI スレッドの純粋計算。ディスク I/O なし）。当てはまらない曲の理由は、ライブラリが `ActionSkipNotice::kind`（`MismatchKind`）で種類を返し、UI が日本語の文にする。英文の `reason` は MCP 向けにそのまま残し、UI は文字列を照合しない
- メタデータ直接編集モードも同じパターンで独立した純粋 reducer [`session::metadata::MetadataSession`](../src/session/metadata.rs) と専用スレッド `MetadataWorker`（[`src/session/worker.rs`](../src/session/worker.rs)）として構築し、変換 ⇔ 直接編集間のファイル送信のみ `App` 層（`SelectionMode::MetadataEdit` フィルター経由）で橋渡しする。重いタグスキャン・画像デコード／最適化・原子的保存・ディスク Undo は UI スレッドを一切ブロックしない
- 試聴・再生機能も同様に純粋 reducer [`session::playback::PlaybackSession`](../src/session/playback.rs)（`apply(PlaybackInput) -> Vec<PlaybackEffect>`、I/O・スレッド・時刻 API ゼロ）と専用 OS スレッド [`playback::worker::PlaybackWorker`](../src/playback/worker.rs) へ分離した。再生中のライブ時刻はオーディオコールバックが更新する原子カウンタを UI が `PositionTracker::read()` → `AudioTransport::current_token_and_frame()` でロックフリーに読み取り、定期再描画（`request_repaint_after(33 ms)`、`reduce_motion` 時は `100 ms`）は `PlaybackStatus::Playing` 中だけに限定する（`A24` / `H12`）。変換確認画面（`SC-11`）の `P`/`Ctrl+Space` はアクティブな `Plan.entries` に含まれる表示行だけを対象とし、`plan.settings` 固定で試聴する。試聴音量はスライダー操作完了時またはアプリ終了時に `ui_prefs.json` へ遅延永続化する
- 段階 4 で、`Session` と `MetadataSession` に入力の回数を数える `revision()` を置いた。ツールのプレビュー、出力名を作れない曲の一覧、確認ビューのモデルはどれもキュー全体を読むので、UI はこの値と設定が変わるまで前のフレームの結果を使う（1000 曲で毎フレーム計算しない。B9）。UI が毎フレーム送る `SetInputTagsInherited` は値が変わったときだけ数える。表の行は見えている分だけ描き（変換は行の高さを測って覚え、タグ編集は `show_rows`）、セルのカーソル（[`src/ui/grid.rs`](../src/ui/grid.rs)）と行の高さは画面だけの状態として `ConvertTableState` / `TableState` に置く
- `Settings` の値は型で範囲を保つ（`SilenceMs` は 0〜60000 ms、`FadeOut` は長さと検出窓が
  1〜10000 ms・閾値 -120〜0 dBFS、MP3 の CBR は8値の enum、VBR は 0〜9、OGG は 0〜10）。
  v1 で IPC の `TryFrom` が担っていた範囲検査で、UI からどんな値が来ても範囲外のジョブは作れない

**トレードオフ**:

- worker のイベントは `App::logic` で毎フレーム `try_recv` する。worker は通知のたびに
  `ctx.request_repaint()` を呼ぶので、処理中でも無駄に再描画し続けることはない
- **egui / COM 実装上の注意**:
  - COM や OS クリップボードに触れる処理（`rfd` ダイアログ、`opener::reveal`、`arboard` 貼り付け、WASAPI `cpal`）は UI スレッド以外で実行する（`winit` は UI スレッドを STA で初期化するため）
  - 1 フレーム内で `App::logic` と `App::ui` は egui の pass ごとに複数回呼ばれうる。入力イベントは最初の pass にだけ届くため、副作用は入力イベントに対してのみ起こす
  - `ViewportCommand::Close` は `close_requested` を再度起こすため、処理中の閉じる操作は `close_pending` で保留し、全ワーカーが Idle に戻ってから閉じる（§22）

---

## 20. UI テストは egui_kittest で、ラベルから部品を探して実際のアプリを動かす

**代替候補**: 描画結果のスナップショット比較 / ウィジェットの内部状態だけを見るテスト

**選定理由**:

- `Harness::build_eframe(|cc| App::new(cc))` で本物の `App` を動かす。部品は日本語の
  アクセシブル名で探し、ユーザーが見る文言・有効 / 無効・チェック状態を確かめる
- kittest は名前のない入力部品があると panic し、描けない文字があると panic する。
  どちらも有効のままにしてあり、UIA の名前とフォントの欠けをテストが見張る
- [`src/ui/theme.rs`](../src/ui/theme.rs) の単体テストで、墨・紙両テーマの 5 意味色パレットの WCAG 2.x コントラスト比（A1）、
  Machado ら（2009）行列による全 8 組 × 色覚 3 型＋一般 × 2 テーマ（64 条件）の ΔE76 ≥ 20.0 分離（A2）、`theme.rs` 外への色・文字サイズ・
  角丸の直値漏れおよび半透明着色・12 px 未満文字・非規定角丸の禁止（A3〜A5・C2・C4・C11・C12）、
  数字用フォントの 0〜9 等幅性（A12）、`<...>` プレースホルダ禁止（A16・C9）を毎回自動検査する
- [`src/ui/queue.rs`](../src/ui/queue.rs)・[`src/ui/confirm.rs`](../src/ui/confirm.rs)・[`src/ui/playback_bar.rs`](../src/ui/playback_bar.rs)・[`src/ui/tests.rs`](../src/ui/tests.rs)・[`src/ui/matrix_tests.rs`](../src/ui/matrix_tests.rs)・[`src/session/tests.rs`](../src/session/tests.rs)・[`src/session/playback.rs`](../src/session/playback.rs)・[`src/playback/*.rs`](../src/playback/mod.rs)・[`tests/integration/ui_journey.rs`](../tests/integration/ui_journey.rs)・[`tests/metadata_ui_journey.rs`](../tests/metadata_ui_journey.rs) の自動テストで、`A1`〜`A30` および基準 `C-v2` を毎回検証する：
  - 基本契約: 全対話部品の 32×32 px 下限（A7）、ドロップ以降マウス不使用のキーボード完走（A8）、全フェーズ主ボタンの一意決定（A9）、状態名の AccessKit ラベル（A10）、実行中ドロップの理由通知（A13）、未編集 WAV の Stage 4 バイパス（A14）、完了行の編集入口ゼロ（A15）、入力同値編集の no-op 化（A17）、`720×560` 初期 5 行表示収容（B2）、`1120×760` 4 px 格子整合（B3）、120 文字タイトル・200 文字パスでの無破綻（B8）
  - UX v2 追加ゲート: 用語規約 v2 単一性（A18：変換＝`変換する`/`出力ファイル`/`出力先フォルダー`、タグ編集＝`上書き保存する`、プリセット＝`登録する` の混用 0 件）、デッドボタン 0・確認／実行中の読み取り専用サマリー整合（A19）、ツール展開時の `プレビューを適用` 単独主ボタン集中と下端退避（A20）、完了画面 `SC-13` × 未整理現実データ `D8` の 0 クリック前後無音表示（A21）、変換既定画面 `SC-03` およびタグ未編集確認 `SC-11` でのタグ UI・空タイトル警告非介入（A22）、および `SM-12`/`SC-11` の自動 C2PA とユーザー編集の視覚分離（`C3-v2`）・未展開生識別子露出ゼロ（`C7-v2`）
  - 試聴・再生ゲート（`FakeAudioOutput` 注入による決定論的 UI/エンジン検証＋`--ignored` 実機 WASAPI スモーク 3 件）: 試聴 UI による主ボタン非侵食（A23）、非再生時の再描画ゼロと `Role::Status` 連続進捗非発火（A24 / H12）、変換開始・上書き保存・Undo・一時停止時の同期停止と OS ハンドル即時解放および 4 形式 Windows 実ファイルロック回帰（A25）、仮想無音試聴（`VirtualWavSource`）と実変換（`normalize::transform_in_memory`）の全 6 PCM/float 形式 0.0 ULP ビット一致（A26）、ならびに `A23`〜`A26` 各負カナリア自己テスト
  - 余白・文字組・アイコン・UD ゲート（Matrix v2.2 / §31）: 意味間隔トークン `4/8/16/24` 単調増加・`V6`/`V5` 最悪条件（別フォルダー＋`> 2000 ms`＋形式ガード警告）での左パネル 0 スクロール＆対称 24 pt 節区切り・両インスペクタ 4:1 近接比・既定幅タグ編集ツールバーの `ファイル名からタグ…` 直接露出＆狭幅 3 群区切り（A27）、本番 UI 全文での 12 px 太字・`Bahnschrift` 0 件・日本語文 14 px（行高 20/24 pt）実行時検証・両表形式札の実グリフインク縦中央ずれ `<= 1.0 px`（A28）、アイコン専用ボタンの 3 種ホワイトリスト（再生・閉じる・ほかの操作 `⋯`）限定・全アイコンボタンの実ホバーツールチップ描画・確認行展開「`詳細`」および試聴ドック「`消音`」「`音量`」の常時可視ラベル・両表チェックボックスの `32×32 pt` 実隅クリック判定（A29）、再生系関数以外の `convex_polygon`・`rotated_triangle`・`theme.rs` 外直接 `egui::ComboBox::from_*`・実行時塗りつぶし三角 0 件による再生と開閉の形状分離・両表形式札の 24 px 枠線 0 件統一（A30）、ならびに `A27`〜`A30` 各負カナリア自己テスト
- 検証運用は 4 層構成（Matrix v2.2）で固定している：
  - **Tier 1（`cargo xtask verify` Gate 4）**: [`src/ui/matrix_tests.rs`](../src/ui/matrix_tests.rs) が固定状態マトリクス v2.2 の全 38 画面状態（`SG-01`〜`04`, `SC-01`〜`19`, `SM-01`〜`15`）× 10 ビューポート（`V1`〜`V10`、`SC-15` は狭幅 5 点）× 2 テーマ（墨・紙）× 8 プロファイル（未整理現実データ `D8` 含む）を 13 コレクタ＋`V6` B3 4 px 格子全走査＋`H1`〜`H12` 盲点監査＋負カナリア自己テスト（`A18`〜`A30` 含む）＋網羅メタテスト（`ConvertViewMode`・`AppMode`・`PlaybackStatus`・`PlaybackMode`・`ActivePlaybackContext`・`Region` 7 領域含む）で検査する
  - **Tier 2（純 Rust 実ウィンドウ検証）**: [`src/ui/tier2_harness.rs`](../src/ui/tier2_harness.rs) / [`examples/ui_verify_tier2.rs`](../examples/ui_verify_tier2.rs) / `perf_bench` で実 OpenGL ウィンドウ 280 枚撮影（Tier 2-A 120 + Tier 2-B 160、`T2-01`〜`T2-29`）・純 Rust 画素検証 31 件（B5 物理 1 px 6 件・判断点 A `552×580` 2 件・R4 4 px 格子 8 件・R3 枠なし 4 形式スロット順序＋`FLAC` 実グリフ存在＋右端はみ出し 0 検証 6 件［消去／ノイズ負例テスト付き］・`B11` アイコン 9 資産検証＋`ico_128_matches_png`）・B9 1000 曲 60 fps 7 条件（`SC-17 × D6` 試聴中スクロール追加、全出力に計測範囲 `scope=` を併記）・変換結果ダイジェスト 15/15 一致を検査する
  - **Tier 3（OS 境界実機スモーク）**: OS 表示倍率 125/150%、Explorer D&D＋IME＋実変換／上書き保存・Undo、実スクリーンリーダー、1000 曲手動スクロール、実 WASAPI 4 形式再生、再生中デバイス切断復帰、NVDA/ナレーター試聴バー操作の固定 7 項目
  - **Tier 4（基準 E・閉世界ルール適用外）**: 設計書未読のブラインド初見観測（Gate E1、7 タスク — タスク 7「初見試聴・A/B・末尾確認」含む）、アイコン 7 観点評価（Gate E2、検証計画 v2.1 §3.1 小サイズ基準適用）、ユーザー本人の実機通し承認（Gate E3、実音聴感・A/B・冒頭／末尾ジャンプ含む）
- ツールでは、当てはまらないファイル名と数字でない番号を与えて、両ワークスペースの表に出る理由が日本語で英文の内部メッセージを含まないこと（A11、[`src/ui/tools.rs`](../src/ui/tools.rs) の単体テストで全 `MismatchKind` の文も検査）、書式の候補が合う件数の多い順に並ぶこと、ルールがあとから追加した曲に効き札の × で外れること、ルールを外せば WAV が再び `metadata_patch == None` になること（A14）、変換側 Undo が 1 項目の連続入力を 1 段に合体すること、出力名の書式が計画の `output_stems` を経て実出力のファイル名とタグに届くこと（`tests/integration/ui_journey.rs`）を検証する
- 表・無音定規・キーボードのテストでは、両方の表が `Table` / `Row` / `ColumnHeader` / `Cell` の役割と行・列の番号を持つこと、表が 1 つの Tab 位置で矢印・Space・Shift+上下・Enter がセルに効くこと、カーソルが画面外へ動くと表が追ってフォーカスを保つこと、行を外したあとも表に Tab 位置が残ること、確認ビューの画面外の行へ Tab で届くこと、無音定規のつまみがスライダーとして「500 ミリ秒」と読まれ、矢印・Shift・読み上げの増減・値の設定・ドラッグで動き、2000 ms を超える値をクリックやフォーカスで書き換えないこと、F1 の一覧が Tab とほかのキーを止めること、F6 / Shift+F6 が 7 つの領域（試聴バー非表示時は 6 領域）を順に巡ること、拡大・「動きを減らす」・試聴音量が保存されて次の起動で戻ること、フェードと進捗線の動きが時間どおりに緩み「動きを減らす」で止まることを検証する
- 計画中や実行中の状態は、worker が送るのと同じ `WorkerEvent` を `Session::apply` に直接渡して作る。
  クリックで起きる worker の処理を待たないので、テストがタイミングに左右されない
- [`tests/integration/ui_journey.rs`](../tests/integration/ui_journey.rs) は本物の worker と `tests/fixtures/metadata.wav` で、
  ドロップ → `変換を開始`（および任意の `出力内容を確認…`） → 完了までを通す（v1 の WebdriverIO の journey / real-wav-output /
  ogg-output に相当）。WAV は非 data チャンクを含めてバイト単位で比べる。
  OGG は vorbis_rs がストリームのシリアル番号を乱数で決めるので、生のハッシュでは比べない

**トレードオフ**:

- OS とのやり取り（ファイル選択ダイアログ、Explorer からのドロップ、× ボタン、Explorer の起動）は
  kittest では通らない。ドロップは egui の `dropped_files` を、× は `ViewportEvent::Close` を
  入力に入れて代わりにしている。実際の OS 経路は PR ごとの実機確認で見る

---

## 21. フォントは同梱せず、OS のシステムフォントを実行時に読む

**代替候補**: egui 既定のフォント（Ubuntu-Light と絵文字フォント）を残す / 日本語フォントを同梱する /
eframe の `system_fonts`（fontique による OS のフォールバック）に任せる

**選定理由**:

- [`theme::font_definitions`](../src/ui/theme.rs) は `%WINDIR%\Fonts` から以下を読み、
  egui のフォント定義を空から作る。egui 既定のフォントはビルドに含めない:
  - 本文: `segoeui.ttf`（Segoe UI Regular）＋ `YuGothM.ttc` face 1（Yu Gothic UI Regular。なければ `meiryo.ttc` face 2）
  - 強調・見出し: `seguisb.ttf`（Segoe UI Semibold）＋ `YuGothB.ttc` face 2（Yu Gothic UI Semibold。なければ face 1 / `meiryob.ttc` face 2 / 本文和文）。12 px 太字は漢字の線潰れを防ぐため全面廃止し、強調は 14 px Semibold 以上とする（§31、`A28`）
  - 形式の札（スタンプ）: `Bahnschrift` を廃止し、強調と同じ `seguisb.ttf`（Segoe UI Semibold）12 px＋字間 `+0.5 px`（`BADGE_LETTER_SPACING`）＋光学ベースライン補正 `BADGE_BASELINE_Y_OFFSET = 2.0 pt`（`theme::paint_badge_text`）へ統一。本文と同じ縦メトリクス（ascent 2210 / descent -514）かつ実グリフインク中央差 `<= 1.0 px` を保つ（§31、`A28`）
  - 等幅数字（表・大数字）: `segoeui.ttf`（Regular）および `segoeuib.ttf`（Bold）。0〜9 が厳密に等幅かつ和文ベースラインと一致する Segoe UI / Segoe UI Bold を数字用フォントとする（単体テスト A12 で保証）。使用書体を 5→4 系統へ集約し、ヒンティングは 4 条件比較実測に基づき現行既定（有効・Smooth）を維持する
- macOS ソースビルド（`#[cfg(target_os = "macos")]`）でも同様にフォント本体を同梱せず、`/System/Library/Fonts` から `HelveticaNeue.ttc`（face 0/10/1、フォールバック `Helvetica.ttc` face 0/1/1）および `ヒラギノ角ゴシック W3.ttc`（フォールバック `W4.ttc`）／`W6.ttc`（face 0）を実行時に読み込む。Windows（Segoe UI / Yu Gothic UI）のレイアウト境界と文字幅・行高を揃えるため、経験的に調整した `FontTweak.scale`（Helvetica Neue Regular `0.94`・Medium/Bold `0.91`・Hiragino Sans `0.86`）と macOS 向け `BADGE_BASELINE_Y_OFFSET = 1.5 pt` を適用する
- フォントのライセンス（UFL / OFL）を配布物に足さずに済み、exe も小さい
- 日本語フォントで描くとパスの `\` が `¥` に見える問題が起きない（Latin は Segoe UI が描く）
- Yu Gothic UI（Regular / Semibold / Bold）は Segoe UI と縦のメトリクス（ascent 2210 / descent -514、2048 upm）が同じなので、
  和欧混在の行でベースラインがずれない。チェックマーク・折りたたみの山形・コンボの山形（`theme::combo_box` / `paint_combo_chevron`）・アクションアイコン 8 種はすべて `Painter` が図形で描くためフォント字形欠落に依存しない（§31、`A30`）
- fontique のフォールバックは、句読点など文字種の決まらない文字を先に描いた行で
  違うフォントを選びうる。読む順に左右されない固定の連鎖にした

**トレードオフ**:

- Segoe UI か Yu Gothic UI（Meiryo UI）がない Windows では文字が描けない。
  Windows 10 22H2 以降の日本語環境には標準で入っている
- `YuGothM.ttc` と `YuGothB.ttc` はそれぞれおよそ 14 MB あり、起動時にメモリへ読む

---

## 22. 処理中の × は止めずに保留し、現在のファイルが終わってから閉じる（Issue #116）

**選定理由**:

- `App::logic` で `close_requested` を見ると、まず未保存の試聴音量（`playback_volume_dirty`）を `ui_prefs.json` へ保存し、試聴が稼働中または非停止なら即座に `PlaybackCommand::StopForWrite` を送って大容量読込の中断と WASAPI ストリーム・OS ファイルハンドルの解放を `< 50 ms` で完了させる（試聴自体は終了を保留しない）
- 変換（Planning / Running / Stopping）またはタグ編集（`MetadataSession::is_busy()`）が処理中の間は
  `ViewportCommand::CancelClose` で閉じるのを取り消し、`Command::Stop`／`MetadataCommand::StopSave` を一度だけ送る。
  停止ボタンは「現在の処理後に停止します」になる
- 両ワーカーが Idle に戻ったら `ViewportCommand::Close` を送る。この Close はもう一度
  `close_requested` を起こすが、そのときは Idle なので保留せずに閉じる。保留中かどうかは
  `close_pending` の1フラグだけで持つ
- Ready（出力内容を確認中だが開始していない）と Idle では、× で即座に閉じる（v1 と同じ）

**関連コード**: [`src/ui/mod.rs`](../src/ui/mod.rs) の `App::guard_close`

---

## 23. exe のアイコンとバージョン情報は `build.rs` が `winresource` で埋め込む

**代替候補**: `embed-resource` で `.rc` を自分で書く / 実行時にだけアイコンを設定する

**選定理由**:

- `winresource` は Windows SDK の `rc.exe` を呼ぶ小さな build 依存で、アイコンと VERSIONINFO を
  `CARGO_PKG_*` から組み立てる（v1 の `tauri-build` が内部でしていたのと同じ仕組み）。
  既定の `toml` 機能は使わない
- Explorer・タスクバー・ショートカット・インストーラーは exe のアイコン（`assets/icons/icon.ico`、7 サイズ収録：256/128 px PNG ＋ 64/48/32/24/16 px 32-bit BGRA BMP+AND マスク）、タイトルバーと実行中ウィンドウは `NativeOptions` の `with_icon`（`assets/icons/128x128.png`、`icon.ico` の 128 px エントリとバイト一致）を使う。eframe はアイコンを渡さないと egui のロゴを出す（Issue #117）
- アイコン造形は UX v2 で非タイル型の CNC キャリパー／クランプシルエット「Trim Gate」へ刷新し、小サイズでの潰れ・暗背景分解を防ぐため 3 本の専用 SVG 正本（32〜1024 px 用 [`assets/icons/source.svg`](../assets/icons/source.svg)、24 px 専用 [`source-24.svg`](../assets/icons/source-24.svg)、16 px 専用 [`source-small.svg`](../assets/icons/source-small.svg)）から各サイズを直接描画している（詳細は [`assets/icons/README.md`](../assets/icons/README.md) を参照）
- アプリ内ヘッダーのアイコンは `128x128.png` の縮小ではなく、`src/ui/mod.rs` の `HeaderIcons` が `icon.ico` から直接デコードしたネイティブ解像度（32 / 48 / 64 px）と `128x128.png` を `pixels_per_point` に応じて切り替え（`HeaderIcons::for_scale`）、100%（32 px）・150%（48 px）・200%（64 px）で 1:1 ピクセル鮮鋭表示を維持する
- Task Manager が表示名に使う `FileDescription` は GUI バイナリ（`nomayeah.exe`）を「NomaYeah」、MCP サーバーバイナリ（`nomayeah-mcp.exe`）を「NomaYeah MCP Server」とし、[`build.rs`](../build.rs) から両バイナリへ `compile_for` でアイコンと `VS_VERSIONINFO`（`ProductName = "NomaYeah"`、`InternalName` 明示）を埋め込む

---

## 24. なぜ新コード・開発ツール・リリース工程をすべて Rust に統一し、`stack-policy` で検査するのか

**代替候補**: 文書だけで方針を周知する / 開発・リリース補助だけ Python・PowerShell を残す

**選定理由**:

- v1 では Rust・TypeScript・PowerShell・Python の 4 言語と Node / pnpm / Python / PowerShell のツールチェーンを保守していた。v2 でアプリ本体・開発ツール・パッケージング・リリース工程をすべて Rust（ルート crate と独立 crate `xtask/`）へ統一した（Issue #139）
- 文書に書くだけでは時間経過とともに補助スクリプトや Web 技術が再混入しうるため、`cargo xtask verify` の先頭ゲート `stack-policy` で git 追跡ファイル（`git ls-files --cached -z`）を自動検査し、`.ts`/`.tsx`/`.js`/`.css`/`.html`/`.py`/`.ps1`/`package.json`/`pnpm-lock.yaml` などの混入を即座に拒否する
- 例外は [`.githooks/`](../.githooks/) 配下の 2 行 POSIX sh ラッパー（Git がフック実行にシェルスクリプトを要求する OS 契約上の制約）と、`site/` 配下の GitHub Pages 公開用静的資産（`.html`/`.css`/`.js` のみ。Node / TypeScript / Python / ビルド設定は引き続き全面禁止）の 2 箇所に限定する。一方、[`assets/nsis/installer.nsi`](../assets/nsis/installer.nsi) や Windows Sandbox 構成（`.wsb`）は自動化スクリプトではなく外部ツール向けの宣言的定義ファイルであるため禁止対象に含めない
- `xtask/` は独立した `[workspace]` かつ `unsafe_code = "forbid"` とし、アプリ本体の `Cargo.lock` や LGPL 再リンクキットへ混入させず、同じ `deny.toml` で `xtask-deny` 検査を行う

**トレードオフ**:

- リリース自動化や一時ツールも Rust で書く必要があるが、型チェック・単体テスト・`cargo-deny` をアプリと同じ基準で強制でき、外部ランタイム差異による故障が消える

**関連コード**: [`xtask/src/stack_policy.rs`](../xtask/src/stack_policy.rs)、[`xtask/src/verify.rs`](../xtask/src/verify.rs)

---

## 25. なぜ WAV のタグ書き戻しは自作 `riff.rs`＋`id3 `/`LIST/INFO` デュアル管理で、非 WAV だけ `lofty` なのか

**代替候補**: WAV を含め全形式を `lofty` のファイル I/O に統一する / WAV は `LIST/INFO` のみ、または `id3 ` チャンクのみに限定する

**選定理由**:

- WAV の `fmt `・`data`・`bext`・`iXML`・`cue `・`smpl`・`LIST/adtl`・ベンダ独自チャンクの順序・生バイト・奇数長 0x00 パディングを 100% 保証するため、WAV のファイル I/O は自作 [`src/audio/riff.rs`](../src/audio/riff.rs) を唯一の層として維持する。`lofty` は MP3 / OGG / FLAC のタグコンテナ読み書きと ID3v2 バイト列パース補助のみに限定する
- WAV は `id3 `（または大文字 `ID3 `）チャンクを全 19 フィールド・拡張タグ・ジャケットの正本とし、既定の `WavTagPolicy::Id3AndListInfoSync` では主要テキスト項目を `LIST/INFO` にも同時同期する（非管理 INFO サブチャンクはバイト単位で温存）。これにより Windows Explorer プロパティと Mp3tag / foobar2000 / DAW の双方で正しく読める
- 新規作成・変換時の ID3v2 バージョンは既存テスト互換の **ID3v2.4 (UTF-8)** を既定とし、Windows Explorer・レガシー環境向けに **ID3v2.3 (UTF-16)** を設定・プリセットで選択可能にした（既存ファイル直接編集時は元バージョン維持、`Id3v2VersionPolicy::Preserve`）
- OGG 変換出力はファイル容量を抑えるため `OggMetadataMode::None` を既定とし、明示指定時のみ `TextOnly` / `Full`（`METADATA_BLOCK_PICTURE`）を書き込む
- Phase 1 は WAV / MP3 / OGG / FLAC の 4 形式に集中し、M4A / Opus の直接編集は Phase 2 に分離した

**トレードオフ**:

- WAV 専用の `id3 `＋`LIST/INFO` 同期ロジックと不整合診断（`wav_sync_mismatches`）を自前保守する必要があるが、RIFF byte-exact 契約と Windows 互換性を両立できる

**関連コード**: [`src/metadata/codec/wav.rs`](../src/metadata/codec/wav.rs)、[`src/metadata/codec/mod.rs`](../src/metadata/codec/mod.rs)、[`src/pipeline/convert.rs`](../src/pipeline/convert.rs)

---

## 26. なぜ元データ直接編集に 7 重安全策・safe Rust `persist()`・ディスク Undo ジャーナルを設けるのか

**代替候補**: 元ファイルをインプレース書き込みする / `windows-sys` で `ReplaceFileW` を `unsafe` 呼び出しする / フルファイルコピーのみを Undo として保存する

**選定理由**:

- 元データの直接編集は変換パイプライン（元ファイル非変更）とは性質が異なるため、以下の 7 重安全策をコア層（[`src/metadata/edit.rs`](../src/metadata/edit.rs)）へ集約し、GUI と MCP の双方で必ず同じ経路を通す:
  1. 入口＋書き換え直前の親ディレクトリ全階層 symlink / NTFS reparse point 検査（`validate_editable_target`）
  2. 非破壊ステージング＋保存前 Diff プレビュー（C2PA 除去箇所の明示を含む）
  3. `FileRevision`（サイズ＋更新時刻＋先頭/末尾 64 KiB SHA-256）による楽観ロック（外部更新時は `stale_file` で中止）
  4. 同一ディレクトリの一時ファイルへの書き出し（非 WAV は元ファイルを書き込みモードで開かずストリームコピー後に `lofty` 編集）＋ `sync_all()`
  5. **原子的置換直前の書き出し後自己検証**（WAV は `fmt `/`data` SHA-256・未編集チャンク byte-exact 一致、非 WAV は音声ストリーム不変性＋期待タグ再読込を確認し、失敗時は置換中止で元ファイル無傷）
  6. safe Rust の `tempfile::NamedTempFile::persist()` による原子的置換（`unsafe_code = "deny"` を維持しつつ、将来 `ReplaceFileW` が必要になっても [`src/audio/atomic.rs`](../src/audio/atomic.rs) の単一関数差し替えで済む設計）
  7. ディスク Undo ジャーナル（`%LOCALAPPDATA%\nayuengin\NomaYeah\undo\`、`NOMAYEAH_DATA_DIR` 上書き対応）＋任意 `.bak` フルバックアップ
- Undo ジャーナルは WAV の場合、音声本体（`data`）を複製せず置換前の `id3 ` / `LIST/INFO` / `C2PA` 生チャンクのみを保存し、ジャケット画像は `blobs/<sha256>` で重複排除するため、大容量 WAV バッチでも数 MB に抑えながらバイト完全復元できる（直近 20 バッチ / 500 MiB 上限で自動 GC）

**トレードオフ**:

- `persist()` は NTFS の作成日時や独自 ACL を引き継がない場合がある（`ReplaceFileW` とのトレードオフ）。`unsafe` ゼロ方針を優先して採用した

**関連コード**: [`src/audio/atomic.rs`](../src/audio/atomic.rs)、[`src/metadata/edit.rs`](../src/metadata/edit.rs)、[`src/metadata/journal.rs`](../src/metadata/journal.rs)

---

## 27. なぜ MCP サーバーを console サブシステムの別バイナリに分離し、Allowlist Root＋`plan_id` 2 段階コミットを採用するのか

**代替候補**: GUI バイナリへ `--mcp` サブコマンドを追加する / すべての直接編集で 1 コール即時書き込みを許す / パッケージ改名後に MCP ツール名を決める

**選定理由**:

- GUI バイナリ（`src/main.rs`）は `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` を宣言しており、Windows では端末や MCP クライアントからの stdio 接続時に標準入出力が切り離されやすい。またヘッドレス MCP 起動時に `eframe` / OpenGL DLL を読み込む必要もない。そこで console サブシステムの [`src/bin/mcp.rs`](../src/bin/mcp.rs)（`nomayeah-mcp.exe`）へ分離し、GUI と同じ `wav_silence_normalizer_lib` を直接呼び出してドメインロジックの重複をゼロにした
- NSIS インストーラー（`Cargo.toml` `[package.metadata.packager].binaries`＋[`assets/nsis/installer.nsi`](../assets/nsis/installer.nsi)）へ両バイナリを同梱し、インストール・再インストール・アンインストール時の実行中プロセス検査と `cargo xtask installer-smoke` の `--version` / stdio `initialize` 検証まで自動化した
- MCP は LLM エージェントが任意のパスを渡しうるため、`PathGuard` による **Allowlist Root 制＋未設定時 Fail-Closed**（`--allow-dir` / `NOMAYEAH_ALLOWED_DIRS` / 任意 `--accept-client-roots`）、symlink / NTFS ジャンクション脱出拒否（macOS では標準システムルートの symlink `/var` → `/private/var`、`/tmp` → `/private/tmp`、`/etc` → `/private/etc` のみターゲット検証後に受理し、ユーザー作成の symlink は拒否）、および `--read-only` 二重防御（`tools/list` 除外＋直接呼出し拒否）を必須化した
- 変更系ツールは既定 `dry_run: true` とし、`PlanStore` が発行するワンタイム `plan_id`（既定 TTL 15 分、最大 32 件 LRU、全対象ファイルの `FileRevision` を束縛）経由の 2 段階コミットを基本とする。利便性との両立として、単一ファイルかつ `expected_revision` 明示の単純タグ更新のみ `dry_run: false` の 1 コール実行を許容し、複数ファイル・リネーム・全消去は常に `plan_id` 必須とした（利用仕様: [`docs/MCP_REFERENCE.md`](./MCP_REFERENCE.md)）
- ツール名プレフィックスは `nomayeah_*` で固定した。なお、製品名・バイナリ名を `NomaYeah` / `nomayeah` / `nomayeah-mcp` へ統一したあとも、Cargo の内部パッケージ名（`wav-silence-normalizer`）とライブラリ名（`wav_silence_normalizer_lib`）は Cargo `-p`・Rust import・lockfile の互換性のため意図的に維持している

**トレードオフ**:

- バイナリが 2 本になるため NSIS インストーラーの容量が増える（ただし共通コードは静的リンク・LTO 最適化され、MCP バイナリには egui/OpenGL や試聴系の `cpal` / WASAPI / `symphonia` を含まないため軽量・完全隔離に収まる、§30）

**関連コード**: [`src/bin/mcp.rs`](../src/bin/mcp.rs)、[`src/mcp/mod.rs`](../src/mcp/mod.rs)、[`src/mcp/guard.rs`](../src/mcp/guard.rs)、[`src/mcp/plans.rs`](../src/mcp/plans.rs)、[`xtask/src/bundle.rs`](../xtask/src/bundle.rs)、[`xtask/src/installer_smoke.rs`](../xtask/src/installer_smoke.rs)

---

## 28. なぜ WAV → FLAC 変換に純 Rust `flacenc` を採用し、32-bit 入力を明示拒否するのか

**代替候補**: `libFLAC` の C FFI バインディングを導入する / Phase 1 では FLAC を直接タグ編集のみに留める / 32-bit float WAV を 24-bit へ自動量子化して FLAC 出力する

**選定理由**:

- 無音正規化後の典型ワークフローである「アーカイブ/配信マスター向けロスレス（FLAC）＋汎用配布（MP3）＋軽量圧縮（OGG）」の同時出力を Phase 1 から完結させるため、`flacenc`（純 Rust・Apache-2.0・`default-features = false`）を採用した。C 依存・`unsafe`・LGPL 義務（`relink_kit.rs` の対象集合）を一切増やさない
- FLAC 仕様の上限は 24-bit 整数 PCM であり、32-bit 整数 PCM や 32/64-bit IEEE float をサイレントに丸めると「無劣化変換」の期待を裏切る。そのため 8 / 16 / 24-bit 整数 PCM（1..=8 ch、1..=96,000 Hz）のみ無劣化エンコードし、範囲外の入力は非リトライ可能な `AppError::UnsupportedFormat` で明示拒否する
- タグ・ジャケット出力は直接編集と同じ `crate::metadata::codec::flac::write_to_flac_bytes` を経由し、タグなし時も含め 4096 B の `PADDING` ブロックを付与して後続のメタデータ直接編集を高速化した

**トレードオフ**:

- 32-bit マスター WAV から FLAC を作りたい場合は事前に DAW 等で 24-bit へディザ書き出しする必要があるが、意図しない品質劣化を構造的に防げる

**関連コード**: [`src/audio/flac.rs`](../src/audio/flac.rs)、[`src/pipeline/convert.rs`](../src/pipeline/convert.rs)、[`docs/WAV_PRESERVATION.md`](./WAV_PRESERVATION.md)

---

## 29. なぜ UX 再設計 v2 で「変換主役 2 ペイン＋任意展開タグ調整・5 意味色＋中立自動表示・用語規約 v2」を採用したのか

**代替候補**: 旧トラックシート 1 行帯＋常設タグ表・常設インスペクタ構成の局所手直し / 3 色相制限と「説明 3 文上限」規則の維持 / 変換でも常に 2 段階確認を強制

**選定理由**:

- 旧 UI（v1 トラックシート）の検証では、変換画面の約半分をタグ編集部品が占め、説明を削る規則や語彙の混在（「書き出す」「保存」「出力先」「保存フォルダー」）、琥珀色 1 色への 5 意味集約、変換と直接編集の見た目の一致が、初見ユーザーの認知負荷と誤操作リスクを生むことが明らかになった
- **変換主役 2 ペイン＋従のタグ調整サブモード**: 変換ワークスペースの既定（`ConvertViewMode::ConvertFocus`）を左「変換設定パネル」＋右「空状態（目的 1 文＋連動前後図解）／曲一覧（変換列のみ）」へ組み替え、タグ列・タグ道具・タグ調整パネルは `タグも整える` 押下時だけ開く `ConvertViewMode::TagAdjust` へ分離した。これにより、無音正規化と形式変換だけを行いたい大半の導線でタグ判断を一切求めず、タグを整えたいときも変換キューと 4 層タグ合成・ルール層・Undo をそのまま活用できる
- **2 つのワークスペースの常時視覚分離**: 変換（元ファイル非変更・シアン基調・ヘッダー「`変換：元のファイルは変更しません`」）とタグ編集（元ファイル直接書き換え・琥珀基調＋`直接編集` 札＋常時 32 pt「直接編集モード」帯＋左端 3 px 琥珀縦線＋必須の保存前差分確認）を構造・色・語彙の 3 軸で分離し、意図しない上書きを防いだ
- **用語規約 v2（`A18` で機械強制）**: 変換は「変換する／出力ファイル／出力先フォルダー」、タグ編集の元ファイル書き換えは「上書き保存する」、プリセットの永続化は「登録する」へ 1 行為 1 語で分離し、ボタン名と押下後の動作を一致させた
- **5 意味色＋中立 `[自動]`（`A1` / `A2` / `C3-v2`）**: 意味色を操作・進行（`signal`）、完了（`success`）、自分の変更（`edited` 紫＋`●`）、注意・直接編集告知（`warning` 琥珀＋`▲`）、失敗・停止（`danger` 赤＋`✕`）の 5 役割へ分け、自動処理（C2PA 除去など）は中立の `[自動]` バッジとして分離した。墨・紙両テーマで WCAG 2.x 基準と全 8 組 × 4 色覚の ΔE76 ≥ 20.0 を自動テストで保証する
- **閉世界検証の拡張（Matrix v2.0 / 検証計画 v2.1）**: レイアウト・格子・画素・性能（Tier 1 / Tier 2）の閉世界検証に加え、未整理現実データ `D8` の新設と、設計書未読評価者の初見観測（Gate E1）・アイコン 7 観点評価（Gate E2、v2.1 小サイズ基準）・ユーザー本人の実機通し（Gate E3）を Tier 4 の必須ブロッキングゲートへ組み込んだ（のちに §30 の試聴機能編入で Matrix v2.1 / 検証計画 v2.2、§31 の UI 密度・タイポグラフィ・UD 強化で Matrix v2.2 / 検証計画 v2.3 へ拡張）

**トレードオフ**:

- 変換ワークスペース内で常にタグ編集を行いたいユーザーは最初に「タグも整える」を 1 回押す手間が増える。ただし一度展開すれば従来のタグ調整機能（一括ツール 6 種・ルール層・4 層合成・Undo）が全幅でそのまま使え、`ConvertFocus` との行き来でも編集内容は失われない
- 画面上の説明文（空状態の前後比較図解・4 形式用途説明・`.nomayeah` 実例・詳細設定の補足）を増やしたぶん、狭幅（`< 900 pt`）では上部 2 段コンパクトバー＋前景設定ドロワー（`SC-15`）のレスポンシブ分岐を保守する必要がある

**関連コード**: [`src/ui/mod.rs`](../src/ui/mod.rs)、[`src/ui/settings.rs`](../src/ui/settings.rs)、[`src/ui/queue.rs`](../src/ui/queue.rs)、[`src/ui/confirm.rs`](../src/ui/confirm.rs)、[`src/ui/theme.rs`](../src/ui/theme.rs)、[`src/ui/matrix_tests.rs`](../src/ui/matrix_tests.rs)

---

## 30. なぜ試聴・再生を「非一時ファイル仮想タイムライン＋専用スレッド WASAPI Seam＋条件付き試聴ドック」で構成し、MCP 化しないのか

**代替候補**: 変換後試聴のたびに `%TEMP%` へ一時 WAV を書き出す / 正規化後 WAV を丸ごとメモリ保持する / `rodio` 経由で再生する / 左パネルへ常設コントローラを置く / `Space` を再生へ割り当てる / スピーカー再生を MCP ツールとして公開する

**選定理由**:

- **ディスク書込ゼロのストリーミング仮想タイムライン（`VirtualWavSource`）と O(1) RIFF 走査**: 一時 WAV の書き出しは書込境界（§6）に新たな攻撃面と孤立一時ファイル掃除を増やし、全量メモリ保持は 96 kHz/24-bit 長尺 WAV で OOM 危険を生む。[`src/audio/riff.rs`](../src/audio/riff.rs) に `RiffMetadataScan::data_offset` と `RiffFile::parse_audio_layout`（`fmt ` 先頭最大 40 バイトのみスタック読込し `data` および `JUNK`/`PAD `/`LIST`/`id3 `/`bext`/`iXML` 等の全付随チャンクを seek でスキップする O(1) メモリ・I/O 経路）を追加し、64 KiB チャンク・包絡線ビン単位で中断可能な前後打ち切り無音走査・自動フェード判定・160 ビン軽量波形包絡（[`src/playback/analysis.rs`](../src/playback/analysis.rs) `analyze_wav_streaming_cancellable`）と仮想フレーム写像（[`src/playback/source.rs`](../src/playback/source.rs)）を組んだ。これにより O(1) 定数メモリかつ 0 ms で左無音定規の `冒頭`/`末尾` ms 変更を反映し、読み込み中のしきい値・フェード変更も追従再解析し、「変換前」試聴中の設定変更時は先読みカーソルを巻き戻さず単調連続再生を保つ。また 2 系統の原子世代カウンタ（`stop_or_replace_gen` / `reanalyze_gen`）で大容量全無音 WAV の読込中でも `StopForWrite`／終了を `< 50 ms` で中断しつつ `Loading` 中の再解析を誤キャンセルしない。完了行ごとに実適用設定 `FileEntry::applied_normalize` を保持して後続バッチ設定による A/B 座標（`CompletedTiming`）上書きを防ぎ、既存 [`src/audio/silence.rs`](../src/audio/silence.rs)（`SampleCodec`/`window_rms`）と [`src/audio/fade.rs`](../src/audio/fade.rs)（`cos_squared_gain`/`attenuate_sample_f32`）を共有して Gate `A26` で全 6 PCM/float 形式の 0.0 ULP ビット一致を常時保証する
- **専用スレッド COM 分離・完全ロックフリーコールバック・単一ストリーム A/B クロスフェード**: `winit` は UI スレッドを STA で初期化する一方、WASAPI に UI スレッドから触れると `RPC_E_CHANGED_MODE` やブロックを招く。OS 音声出力を `AudioOutput` trait（本番 [`CpalWasapiOutput`](../src/playback/wasapi.rs)：`cpal 0.18.2` Apache-2.0・C 依存ゼロ／テスト [`FakeAudioOutput`](../src/playback/fake.rs)）で分離し、デバイス列挙・ストリーム生成・破棄をすべて [`PlaybackWorker`](../src/playback/worker.rs) 専用スレッド内に閉じ込めた。デコードからオーディオレンダーまでは Safe Rust のダブルバッファ SPSC リング（[`src/playback/resample.rs`](../src/playback/resample.rs) `AudioTransport` / `AudioRenderConsumer`）と 5 ms レイズドコサインランプ／等電力クロスフェード＋`rubato` 塊リサンプリングで繋ぎ、リアルタイムコールバック内から `Mutex`・ヒープ確保・クリックノイズ・`unsafe` をすべて排除した（UI のライブ時刻は `PositionTracker::read()` が `AudioTransport::current_token_and_frame()` を原子ロードして取得）。さらに完了後のファイル跨ぎ A/B 切替（例：WAV ⇔ MP3/OGG/FLAC）でもアクティブ出力ストリームを閉じ直さず非アクティブスロットへ先行充填して 5 ms 等電力クロスフェードで切り替え、エラーコールバックも最新トークンへ追従する
- **多形式デコード（`symphonia`）・破損検出・`flacenc` 互換オーバーレイ**: 変換完了後の 4 形式 A/B（`SC-18`）とタグ編集再生（`SM-15`）の MP3 / OGG Vorbis / FLAC デコードには純 Rust・C 依存ゼロ・サンプル精度シーク対応の `symphonia 0.6.1`（`default-features = false`、`mp3`/`ogg`/`vorbis`/`flac`/`id3v1`/`id3v2` のみ）を採用した。`deny.toml` では symphonia 系 8 クレートのみ名指しで `MPL-2.0` を許可し、未改変利用と出典を [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md) に明記した（LGPL 再リンク対象は増えない）。[`DecodedFileSource`](../src/playback/source.rs) は `DurationKind::{DeclaredExact, ScannedExact, OpenEnded}` で途中切断された FLAC/OGG を自然終了（`Ended`）ではなく `AppError::Playback` として検出し、ヘッダーなし VBR MP3 の推定尺による末尾誤トリミングを `detect_mp3_has_exact_duration_header`＋`UnknownLenSeekableFile` で防ぎ、256 パケット単位の読込中断と 50 万パケット超音源の動的尺拡張（`OpenEnded`）に対応する。また `flacenc 0.5.1` が出力する「固定ブロック（`0xFF 0xF8`）かつ最終ブロックのみ短い FLAC」と `symphonia-bundle-flac 0.6.1` のヘッダ検証差は、変換出力（ダイジェスト 15/15）に一切触れず読取専用 2 バイトメモリオーバーレイ（`PatchedByteOverlayFile`）で透過吸収した
- **Windows ファイルロック防止（Gate `A25`）**: Windows では再生スレッドがファイルハンドルを握ったままだと `atomic::write_replace` が `ERROR_SHARING_VIOLATION`（`FileLocked`）で失敗する。[`VirtualWavSource`](../src/playback/source.rs) と [`DecodedFileSource`](../src/playback/source.rs) は `open()` 直後および EOF で OS ハンドルを即解放するうえ、一時停止も同期コマンド `WorkerCmd::PauseSync` として OS `File` ハンドルを即座に閉じ `ack` を返してからリング内既読サンプルで 5 ms フェードアウトを実行する。変換開始（`Phase::Running`）・上書き保存（`MetadataPhase::Saving`）・ディスク Undo（`MetadataPhase::Undoing`）・終了時（`guard_close`）の直前には [`PlaybackCommand::StopForWrite`](../src/session/playback.rs)（`WorkerCmd::StopSync`）でワーカーの同期解放完了を待ってから書込ワーカーを起動し、一時停止・停止直後の待機ゼロ・再試行ゼロでの `persist()`／排他書き込みオープンを保証する
- **UX v2 との完全整合と非衝突ショートカット**: 未再生時は高さ `0 pt` で隠れ、試聴中だけ一覧下端・実行バー直上へ現れる条件付き試聴ドック（[`src/ui/playback_bar.rs`](../src/ui/playback_bar.rs)：通常 2 段 `80 pt`・エラー `48 pt`・`V4` `<= 420 pt` 単行 `40 pt` 縮退・無音ゾーン可視化＋カット予定線＋160 ビン包絡＋`cos²` フェード減衰表示）を採用し、`V6` 左パネル 0 スクロール・`V1` 6 行以上表示・前面ドロワー展開時の右側縮小（`H7`）・タグ編集の左 3 px 琥珀縦線回避（`SM-15`）を両立した。再生操作は `Ctrl+Space`/`P`（`SC-11` 確認画面ではアクティブな `Plan.entries` 表示対象のみ・`plan.settings` 固定）・A/B は `B`・冒頭／末尾は `[`/`]`・シークは `J`/`L`（`Shift` ±10 秒、`SM-12` 保存確認画面含む）・ミュートは `M`（幅広では `[消音]`/`[解除]`、狭幅では `[音量]` と常時可視ラベルを併記、§31 / `A29`）・停止は末尾 `Esc`・`F6` 7 領域（`Region::Playback` `"試聴バー"`）として表選択の `Space` を一切奪わず、試聴音量は `ui_prefs.json` に永続化し、再生中強調には `bg.selected`＋`signal` 枠線のみを用いて画面単一の `Tone::Primary` 主ボタン（Gate `A23`）と非再生時再描画ゼロ・`Role::Status` 離散通知（Gate `A24` / `H12`）を守った
- **MCP 非対応と `nomayeah-mcp.exe` の完全分離**: スピーカー再生は GUI 専用体験であり、ヘッドレス stdio サーバー（§27）から突然音を鳴らすのは不適切かつエージェントに不要である。既存 MCP 18 ツールは変更せず、`src/bin/mcp.rs` / `src/mcp/*` は `playback` を一切参照しないため、`nomayeah-mcp.exe` のリリースバイナリには `cpal` / WASAPI / `symphonia` / `playback::worker` のコードも DLL 依存も含まれない

**トレードオフ**:

- 変換前の `変換後` 試聴は PCM 上での無音調整＋自動フェード結果であり、MP3 / OGG 圧縮音質シミュレーションは MVP 対象外とした（UI 上で正直に注記し、圧縮音質は 1 クリック変換後の `SC-18` 実出力 A/B で確認できる）
- `deny.toml` に symphonia 8 クレート向けの `MPL-2.0` 例外を維持する必要があるが、ファイル単位の弱コピーレフトかつ未改変利用のため LGPL 再リンク手順は増えず、3 系統デコーダーの個別保守やシーク非対応問題を回避できる
- 仮想無音試聴と実変換の挙動が将来乖離しないよう、Matrix v2.2（§31）の 38 状態・`A23`〜`A26`＋各負カナリア・Tier 2 280 枚・B9 7 条件で継続拘束する。なお B9 の `SC-17 × D6` は合成プレイヘッド前進による UI スクロール＋ドック描画時間の計測であるため `b9_measurement_scope` で対象範囲（実デコーダー／WASAPI 負荷・xruns 除外）を併記し、実機オーディオ負荷・切断復帰・聴感は Tier 3 および Gate E3 で分担検証する

**関連コード**: [`src/playback/mod.rs`](../src/playback/mod.rs)、[`src/playback/analysis.rs`](../src/playback/analysis.rs)、[`src/playback/source.rs`](../src/playback/source.rs)、[`src/playback/resample.rs`](../src/playback/resample.rs)、[`src/playback/wasapi.rs`](../src/playback/wasapi.rs)、[`src/playback/worker.rs`](../src/playback/worker.rs)、[`src/session/playback.rs`](../src/session/playback.rs)、[`src/ui/playback_bar.rs`](../src/ui/playback_bar.rs)、[`src/ui/matrix_tests.rs`](../src/ui/matrix_tests.rs)、[`src/ui/tier2_harness.rs`](../src/ui/tier2_harness.rs)

---

## 31. なぜ UI デザイン強化で「意味間隔体系 v3・日本語 14 px／Segoe UI Semibold 統一・Painter アイコンと 3 種限定 UD・Matrix v2.2」を採用したのか

**代替候補**: 画面全体の余白を一律に広げて左パネルのスクロールを許容する / 12 px のまま行高だけ 20 pt へ上げる / `Bahnschrift` を残して `FontTweak` で縦位置補正する / Windows アイコン書体（Segoe Fluent Icons）や SVG 素材を同梱する / タグ編集表の枠付き形式札を例外として残す

**選定理由**:

- **意味間隔体系 v3（`4 / 8 / 16 / 24 pt`）と近接比の回復（`A27`）**: 実画面のインク射影計測で、詰まりの主因は表（占有率 7.0%）ではなく左の変換設定パネル（占有率 25.5%）における「部品内 15 px ＞ 節間 12 px」の隙間逆転と非対称な区切り線、およびインスペクタの見出し→欄 18 px vs 欄→次見出し 20 px の近接曖昧さにあると判明した。[`src/ui/theme.rs`](../src/ui/theme.rs) へ意味トークン `GAP_INLINE (4) < GAP_RELATED (8) < GAP_GROUP (16) < GAP_SECTION (24)`（4 px 格子・隣り合う段階比 `>= 1.5x`）を追加し、左パネルでは重複要約行・定規下の重複 ms 値を削減し、`詳細設定…` を第 4 節「出力先と詳細」の見出し行へ移設、別フォルダー時も短縮パス＋`[入力と同じに戻す][変更…]` を 1 行統合、`section_divider` で親 `item_spacing.y` を相殺した対称 24 pt 節区切り（`12 + 1 px + 12`）とした。これにより既定 `1120×760 @ 100%`（`V6`）および `V5` で、別フォルダー＋`> 2000 ms` 上限超＋形式ガード警告が同時点灯する最悪条件でも縦スクロール 0 を維持する。また両インスペクタは `field_label` / `field_header_row` の `interact_size.y` を `LINE_HEIGHT_SMALL (16 pt)` に固定して見出し→欄 `4 pt`・欄→次見出し `16 pt`（4:1 近接比）を厳格化し、タグ編集ツールバーは 3 群（群内 8 pt／群間 16 pt＋20 pt 縦細線、既定幅 `>= 760 pt` で `ファイル名からタグ…` を 1 行直接露出、狭幅は次群が同行に残るときのみ縦細線を描画）、確認画面要約帯は 2 段組（12 px 項目名＋4 pt＋14 px 値、間隔 24 pt）、ツール候補カードは高さ 56 pt（短尺 48 pt 縮退）・間隔 8 pt へ整理した
- **文字組 v3（日本語文の 14 px 化・行高適用・12 px 太字＆`Bahnschrift` 廃止、`A28`）**: 1 画面 4 サイズ・2 太さ（`C12`）を維持しつつ 12 px の用途を短い 1 行札・列見出し・単位・形式札に絞り、日本語の説明文・書き換え案内・安全注記・警告は `text_body`（14 px・行高 20 pt）・`text_body_wrap`（行高 24 pt）・`text_body_fitted` で 14 px 化した。12 px 太字漢字の線潰れを根絶するため `font_small_emphasis` 等を本番 UI コードから完全撤去し、節見出し・主ボタン・形式名を 14 px Semibold へ統一した。形式札は本文と縦メトリクスが異なる `Bahnschrift` を廃止し、`Segoe UI Semibold` 12 px＋字間 `+0.5 px`（`BADGE_LETTER_SPACING`）＋光学ベースライン補正 `BADGE_BASELINE_Y_OFFSET = 2.0 pt`（`paint_badge_text`）へ統一して変換・タグ編集両表で実グリフインク中央差 `<= 1.0 px` を実現した。ヒンティングは 4 条件実測比較で線が薄くなるだけの悪影響を確認し、現行既定（有効・Smooth）を維持した。中黒（`·`）は `／`、見出し内全角かっこは札分離、`（なし）` は補助色 `変更なし`、タグ編集 `#` 列の `—` は `未入力` へ統一した
- **Painter アイコン 8 種・UD 厳格化・再生と開閉の形状分離・枠なし形式札統一（`A29` / `A30`）**: 同梱フォント／SVG なしの前提と `C11` を守り、16×16 格子・線幅 `STROKE_ICON = 1.5` の `Painter` 描画で 8 種（`paint_plus` / `paint_clear` / `paint_gear` / `paint_chevron` / `paint_history` / `paint_filter` / 鍵 / `paint_info`）を整備した。`icon_button_with_tooltip` を共通化して全アイコン専用ボタンに AccessKit 名ベースのツールチップを自動付与（`tooltip == label` 時の AccessKit `description` 重複登録を抑止）しつつ、単独アイコンボタンは承認済み 3 種（再生・閉じる・ほかの操作 `⋯`）のみにホワイトリスト制限し、確認行展開には常時表示ラベル「`詳細`」、試聴ドック音量系には「`消音`」/「`解除`」・「`音量`」を併記した。さらに全 17 箇所の `egui::ComboBox` を線画山形 `paint_combo_chevron` 付きの `theme::combo_box` へ統一して塗りつぶし三角（`convex_polygon`）を再生系専用へ厳格分離し、タグ編集表・試聴ドックの形式札から枠線を外して変換表と「押せない状態は枠なし」で統一した
- **Matrix v2.2 への正式版上げ（検証計画 v2.3）**: 既存の 38 状態・280 枚撮影・B5・B9 7 条件・変換ダイジェスト 15/15・`A1`〜`A26` を一切緩和せず、`A27`〜`A30`＋各負カナリアを恒常自動ゲートへ編入した。固定寸法では 14 px 折り返し行高に伴い判断点 A（`SG-03` プリセット管理モーダル外枠）のみ `552×564 → 552×580 px`（4 px 格子・内側スクロール 0・既定 5 件表示維持）へ更新し、画素検査 R3 は枠なし 4 形式スロット順序・`FLAC` 実グリフ存在・右端はみ出し 0 の厳格判定へ強化した

**トレードオフ**:

- 変換設定パネルの左ペイン縦予算に余裕を確保するため、用途プリセット下の要約行と無音定規下部の重複数値行を廃した（直下の入力欄と下端実行バーで同一情報を参照できるため情報欠落はない）
- 確認行の展開ボタンや試聴ドックの音量ボタンへ常時可視テキスト（「`詳細`」「`消音`」「`音量`」）を添えたぶん横幅を要するが、狭幅レイアウト配分とドック幅計算を調整して `V4`（`720×560 @ 150%`）でもファイル名や操作群の欠けを出さない設計とした

**関連コード**: [`src/ui/theme.rs`](../src/ui/theme.rs)、[`src/ui/settings.rs`](../src/ui/settings.rs)、[`src/ui/queue.rs`](../src/ui/queue.rs)、[`src/ui/confirm.rs`](../src/ui/confirm.rs)、[`src/ui/metadata_table.rs`](../src/ui/metadata_table.rs)、[`src/ui/metadata_inspector.rs`](../src/ui/metadata_inspector.rs)、[`src/ui/convert_inspector.rs`](../src/ui/convert_inspector.rs)、[`src/ui/tools.rs`](../src/ui/tools.rs)、[`src/ui/playback_bar.rs`](../src/ui/playback_bar.rs)、[`src/ui/matrix_tests.rs`](../src/ui/matrix_tests.rs)、[`src/ui/tier2_harness.rs`](../src/ui/tier2_harness.rs)

---

## 32. なぜ配布ビルドを `[profile.dist]` と `xtask/src/dist_build.rs` に分離し、動的 `--remap-path-prefix` と事後バイナリ監査を強制するのか

**代替候補**: Cargo nightly の `trim-paths` を使う / `.cargo/config.toml` へ固定の `--remap-path-prefix` を書く / `[profile.release]` 自体を常時リマップする / ビルド専用 VM や CI ランナーだけでパスを隠す

**選定理由**:

- **MSRV 1.95・stable 互換の維持**: Cargo の `profile.*.trim-paths` は Rust 1.95〜1.100 時点でも unstable feature であり、stable ツールチェーンでは使えない。一方 `rustc --remap-path-prefix` と MSVC リンカの `/PDBALTPATH:%_PDB%` は安定版で動作し、Cargo レジストリ（`CARGO_HOME`）・`rust-src` 入りツールチェーンの sysroot（`RUSTUP_HOME` / `rustc --print sysroot`）・`OUT_DIR` を含むワークスペースおよび `CARGO_TARGET_DIR`・ユーザーホーム配下の絶対パスをすべて仮想プレフィックス（`/cargo`, `/rustc`, `/workspace`, `/target`, `/home` 等）へ決定論的に置換できる
- **通常の開発ビルドとの明確な分離**: ルート `Cargo.toml` に `[profile.dist]`（`inherits = "release"`, `debug = false`, `strip = true`）を定義して出力先を `target/dist/`（`CARGO_TARGET_DIR` 設定時は `<CARGO_TARGET_DIR>/dist/`）へ分けた。これにより `cargo run` / `cargo test`（`dev`）やローカル検証・LGPL 再リンク確認の `cargo build --release --locked`（`release`）のキャッシュ・診断パスを壊さず、配布経路（`cargo xtask dist-build` / `cargo xtask bundle` / `cargo xtask release`）だけを厳格化できる。なお `xtask/` 自身は配布バイナリではない開発ツールのため `[profile.dist]` はルート `Cargo.toml` のみに置く
- **`.cargo/config.toml` に個人パスを書かず、`+crt-static` を落とさない構成**: `.cargo/config.toml` は公開追跡ファイルのためビルド機固有のパスを書けない。[`xtask/src/dist_build.rs`](../xtask/src/dist_build.rs) が実行時にホストの環境変数と `rustc --print sysroot` から一般→詳細順（`rustc` の後勝ち規則に整合）のリマップ表を組み立て、`CARGO_ENCODED_RUSTFLAGS`（`0x1F` 区切り）へ書き出す。`CARGO_ENCODED_RUSTFLAGS` を指定すると Cargo は `.cargo/config.toml` の `[target.x86_64-pc-windows-msvc].rustflags` を上書きするため、`dist_build.rs` は `-C target-feature=+crt-static` と `-C link-arg=/PDBALTPATH:%_PDB%` を明示的に再付与したうえで、ビルド直後に `pelite` で PE インポート表（動的 MSVC CRT ゼロ）と CodeView RSDS（ディレクトリなし PDB 名のみ）を機械検証する
- **fail-closed 事後監査の自動化**: `cargo xtask dist-build` および `cargo xtask bundle`（`cargo xtask release` が呼ぶ唯一のパッケージ経路）は、ビルド直後の両 EXE（`nomayeah.exe` / `nomayeah-mcp.exe`）・同梱 `legal/` 7 文書・生成後の NSIS セットアップ EXE について ASCII / UTF-16LE 両表現でビルド機パス・ユーザー名（公開識別子 `nayuengin` の一部を除く）・ホスト名・（自社 EXE はさらに汎用 `:\Users\`）を走査し、1 件でも見つかればパッケージング／公開前に失敗停止する。また `cargo packager` へ `--profile dist --binaries-dir <dist_dir>` を明示渡しするため、`CARGO_TARGET_DIR` 環境変数が設定された環境でも古い `target/release/` を誤梱包しない

**トレードオフ**:

- 素の `cargo build --profile dist` だけでは動的な `--remap-path-prefix` が渡らないため、配布バイナリ生成の正規手順は必ず `cargo xtask dist-build` / `cargo xtask bundle` / `cargo xtask release` 経由に統一する（`docs/WINDOWS_RELINK.md` の受領者ローカル再リンクは従来どおり `cargo build --release --locked` を維持し、インストーラー再生成時のみ `cargo xtask bundle` を使う）
- NSIS インストーラーに同梱されるサードパーティ製プリビルドプラグイン `nsis_tauri_utils.dll` v0.2.1 には上流 GitHub Actions ランナー由来の `C:\Users\runneradmin\.cargo\...` 文字列が残るが、ビルド機の個人パスは 0 件であり、`cargo xtask audit-paths --allow-third-party-users` で自社 EXE と区別しつつホスト個人情報の混入ゼロを検証できる

**関連コード**: [`Cargo.toml`](../Cargo.toml)、[`.cargo/config.toml`](../.cargo/config.toml)、[`xtask/src/dist_build.rs`](../xtask/src/dist_build.rs)、[`xtask/src/bundle.rs`](../xtask/src/bundle.rs)、[`xtask/src/release/mod.rs`](../xtask/src/release/mod.rs)、[`xtask/src/release/collect.rs`](../xtask/src/release/collect.rs)

---

## 追記方法

新しい判断が発生したら、次の形式で追記:

```markdown
## N. 判断タイトル

**代替候補**: X / Y / Z

**選定理由**:

- ...

**トレードオフ**:

- ...

**関連コード**: [`path/to/file.rs`](../path/to/file.rs)
```

削除する時は履歴を残す意味で `## ~~N. ...~~ (撤回: YYYY-MM-DD)` と
取り消し線を付けるだけにする。
