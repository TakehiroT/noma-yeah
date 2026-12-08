<p align="center">
  <img src="./assets/icons/source.svg" width="96" height="96" alt="NomaYeah のアイコン" />
</p>

<h1 align="center">NomaYeah</h1>

<p align="center">
  <a href="./CHANGELOG.md"><img src="https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Fnayuengin%2FNomaYeah%2Fmain%2FCargo.toml&amp;query=%24.package.version&amp;prefix=v&amp;label=Version&amp;color=F35B18&amp;style=flat-square&amp;labelColor=111C30" alt="現行バージョン（Cargo.toml から取得）" /></a>
  <a href="https://github.com/nayuengin/noma-yeah/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/nayuengin/noma-yeah/ci.yml?branch=main&amp;label=CI&amp;style=flat-square&amp;labelColor=111C30" alt="CI の状態" /></a>
  <a href="./Cargo.toml"><img src="https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Fnayuengin%2FNomaYeah%2Fmain%2FCargo.toml&amp;query=%24.package%5B%27rust-version%27%5D&amp;suffix=%2B&amp;label=Rust&amp;color=F35B18&amp;style=flat-square&amp;labelColor=111C30" alt="必要な Rust の最小バージョン（Cargo.toml から取得）" /></a>
  <a href="./docs/MCP_REFERENCE.md"><img src="https://img.shields.io/badge/dynamic/json?url=https%3A%2F%2Fraw.githubusercontent.com%2Fnayuengin%2FNomaYeah%2Fmain%2Fsite%2Ffacts.json&amp;query=%24.mcp.total_tools&amp;suffix=%20tools&amp;label=MCP&amp;color=F35B18&amp;style=flat-square&amp;labelColor=111C30" alt="MCP ツール数（site/facts.json から取得）" /></a>
  <img src="https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011%20(x64)-58E2F4?style=flat-square&amp;labelColor=111C30" alt="対応環境: Windows 10 / 11（x64）" />
  <a href="./LICENSE"><img src="https://img.shields.io/badge/License-MIT-58E2F4?style=flat-square&amp;labelColor=111C30" alt="ライセンス: MIT" /></a>
</p>

<p align="center">
  <a href="./README.md">日本語</a> | <a href="./README.en.md">English</a>
</p>

<p align="center">
  <a href="#最初の変換までの手順">最初の変換</a>
  &nbsp;&middot;&nbsp;
  <a href="#入手方法github-releases">入手方法</a>
  &nbsp;&middot;&nbsp;
  <a href="#主な機能">主な機能</a>
  &nbsp;&middot;&nbsp;
  <a href="#ローカル-mcp-サーバー連携nomayeah-mcpexe">MCP サーバー</a>
  &nbsp;&middot;&nbsp;
  <a href="#ソースからのビルド">ビルド</a>
  &nbsp;&middot;&nbsp;
  <a href="#ドキュメント一覧">ドキュメント</a>
  &nbsp;&middot;&nbsp;
  <a href="#ライセンスとサードパーティ告知">ライセンス</a>
</p>

<p align="center">
  <img src="./site/assets/og-image.png" width="100%" alt="NomaYeah — WAV の前後無音を無劣化でそろえる Windows アプリとローカル MCP サーバー" />
</p>

**NomaYeah** は、WAV の前後無音を無劣化で整えて 4 形式（WAV / MP3 / OGG Vorbis / FLAC）へ書き出し、元データのメタデータ＆ジャケット編集とローカル MCP サーバー連携（`nomayeah-mcp.exe`）まで 1 つで行える Windows デスクトップアプリです。

> [!IMPORTANT]
> **ファイルの扱いと C2PA 除去（既定動作）**
>
> - **C2PA 来歴情報は既定で除去します**: 変換出力・タグ直接編集のどちらでも、構造判定で C2PA ストアを取り除きます（WAV の RIFF `C2PA` チャンクと `id3 ` 内 `GEOB`/`APIC`、MP3 の ID3v2、OGG の `METADATA_BLOCK_PICTURE`、FLAC の `PICTURE`・先頭 ID3v2、および貼り付けジャケットの PNG `caBX`・JPEG APP11 JUMBF・WebP `C2PA`）。
>   - **温存したい場合**: 変換モードは **詳細設定 →「C2PA を残す」**（MCP では `keep_c2pa: true`）をオンにします。タグ直接編集では除去箇所が保存前の差分確認画面に必ず表示され、その画面のトグル（MCP では `strip_c2pa: false`）で温存へ切り替えられます。
>   - **例外**: ライブラリ単体 API の `audio::normalize_file` は C2PA を除去せず非 `data` チャンクをそのまま保持します。また ID3v2.2、タグ全体の unsynchronisation、拡張ヘッダー、圧縮・暗号化フレームは推測で書き換えずそのまま残します。
> - **変換モードは元 WAV を変更しません（no-clobber）**: 出力先は既定で元ファイルと同じフォルダーですが、変換設定パネルまたは確認画面から別の出力先フォルダーも選べます。既存ファイルは上書きせず、`song (2).wav` のように連番で避けます。既定の `.nomayeah` サフィックスはオフにできます。
> - **タグ直接編集は差分確認後に既存ファイルを書き換えます**: WAV / MP3 / OGG / FLAC の直接編集は必ず保存前の差分確認画面を通り、`FileRevision` 楽観ロック、同一フォルダー一時ファイルへの書き出しと事後自己検証、原子的置換、ディスク Undo ジャーナル（タグ・ジャケット・ファイル名を復元）および任意 `.bak` バックアップで保護されます。

## 対応環境

| 項目 | 要件 |
| --- | --- |
| **OS** | Windows 10（22H2 以降）/ Windows 11（x64）（公式サポート・配布バイナリ）、macOS（ソースビルド・ローカル実行対応） |
| **グラフィックス（GUI）** | OpenGL 2.0 以上に対応したドライバー（不足時は起動時にダイアログで案内します） |
| **フォント（GUI）** | Windows 標準フォント（`Segoe UI` と `Yu Gothic UI`、なければ `Meiryo UI`）。macOS ソースビルド時は `/System/Library/Fonts` のシステムフォントを使用（いずれもフォント本体は同梱せず実行時に読み込みます） |

公式サポートおよび配布バイナリ（NSIS インストーラー・LGPL 再リンクキット）の対象は **Windows 10（22H2 以降）/ Windows 11（x64）** です。**macOS でのソースビルドおよびローカル実行（`cargo build` / `cargo run` / `cargo test`）**にも対応しています。

## 最初の変換までの手順

1. **NomaYeah**（`nomayeah.exe`）を起動します。
2. 変換画面へ `.wav` ファイルをドラッグ＆ドロップします（または「ファイルを追加」で選択）。
3. 用途プリセットを選ぶか、冒頭・末尾の無音長（既定: 冒頭 `500 ms`・末尾 `1000 ms`）と出力形式（**WAV** / **MP3** / **OGG** / **FLAC**）にチェックを入れます。必要に応じて各曲の再生ボタン（`Ctrl+Space` / `P`）で変換前後の無音を試聴できます（`B` で切替）。
4. **「変換を開始」**（事前に出力名と差分を確認したい場合は **「出力内容を確認…」**）を押します。元の WAV は変更せず、新しいファイルが書き出されます。

<p align="center">
  <img src="./site/assets/img/added-ink.webp" width="100%" alt="NomaYeah の変換画面。左に無音の長さと出力形式の設定、右に追加した 12 曲の一覧が並ぶ。" />
  <br />
  <sub>変換画面。左のパネルで無音の長さと出力形式を選び、右の一覧から曲ごとに変換前後の無音を試聴できます。</sub>
</p>

## 入手方法（GitHub Releases）

- **現行バージョン**: `v1.4.2`（変更履歴: [`CHANGELOG.md`](./CHANGELOG.md)）
- Windows 用 NSIS インストーラー（`NomaYeah_<version>_x64-setup.exe`、`nomayeah.exe` と `nomayeah-mcp.exe` および `legal/` 文書を同梱）と、対応する LGPL 再リンクキット（`v<version>-lgpl-relink-kit.zip`）は、バイナリ配布開始後に [GitHub Releases](https://github.com/nayuengin/noma-yeah/releases) へ公開します。
- バイナリの配布開始前は、下の「ソースからのビルド」手順でビルドして利用できます。

## 主な機能

### WAV の無劣化・無音正規化

- フェードアウトを使わない場合、残す PCM / float サンプル列はリサンプリング・ビット深度変換・再エンコードを行わずバイト単位で保持します（8 / 16 / 24 / 32-bit 整数 PCM、32 / 64-bit IEEE float、WAVE_FORMAT_EXTENSIBLE 対応）。
- 変換時にタグを変更しない場合、`fmt `/`data` 以外のチャンク（`bext`, `iXML`, `cue `, `smpl`, `LIST`, `id3 ` ほかベンダ独自チャンク）をバイト単位で保持します（既定の C2PA 除去を除く）。タグ編集時の更新対象も `id3 ` と（同期時の）`LIST/INFO` のみに限定します。詳細は [`docs/WAV_PRESERVATION.md`](./docs/WAV_PRESERVATION.md) を参照してください。

### 4 形式の一括変換（WAV / MP3 / OGG Vorbis / FLAC）

- **FLAC**: 純 Rust の `flacenc` で 8 / 16 / 24-bit 整数 PCM（最大 96 kHz・8 ch）を可逆圧縮。32-bit 入力はサイレント量子化を避けるため明示エラーにします。
- **MP3**: LAME（`libmp3lame`）で CBR / VBR 出力、ID3v2.4 (UTF-8) 既定・ID3v2.3 (UTF-16) 選択可。48 kHz 超の入力は `rubato` でリサンプリングします。
- **OGG Vorbis**: libvorbis（aoTuV/Lancer）の品質 q0〜q10 とモノラル化に対応。ファイル容量を抑えるため変換時のタグ埋め込みは既定 `None` です（詳細設定からテキストのみ／ジャケット込みへ切替可）。

### リアルタイム試聴と A/B 比較（GUI）

- 一時ファイルを書かない仮想タイムラインで WAV の無音調整・自動フェードアウトを即時試聴でき、変換完了後の 4 形式 A/B 比較やタグ編集画面での再生にも対応します（WASAPI `cpal` + `symphonia`）。

### タグ＆ジャケット直接編集ワークスペース

- WAV / MP3 / OGG / FLAC の 19 標準フィールド・拡張タグ・複数ジャケットを下書き編集で一括編集（複数選択時の 3 状態操作に対応）。
- ジャケットの D&D・`Ctrl+V` 貼り付け・ワンクリック最適化（リサイズ／JPEG 変換／C2PA 除去＋削減率プレビュー）・抽出保存。
- 書式テンプレート変換（ファイル名⇔タグ、タグ→タグ、曲名リスト→タグ）＋ライブプレビュー、連番ツール（`Ctrl+K`）、検索・置換（正規表現対応）、一括整形、WAV `id3 `⇔`LIST/INFO` 同期。
- 保存前の差分確認、`FileRevision` 楽観ロック、一時ファイル書き出し後の自己検証、原子的置換、メモリ内 Undo/Redo ＋ **ディスク Undo ジャーナル**（タグ・ジャケット・ファイル名をバッチ単位で復元）、任意 `.bak` バックアップ。

<p align="center">
  <img src="./site/assets/img/saveconfirm-ink.webp" width="100%" alt="上書き保存の前の確認画面。4 ファイルの変更点と、C2PA を 1 ファイルから除去する予定が表示されている。" />
  <br />
  <sub>上書き保存の前に開く確認画面。変更点や注意点を見直してから実行できます。</sub>
</p>

### 実装構成（Rust 主体＋一部 C 音声コーデック）

- GUI（`egui` / `eframe 0.38`・OpenGL `glow`、WebView2 不要）、RIFF 処理、FLAC エンコーダー、Symphonia デコーダー、WASAPI 再生、メタデータ処理、MCP サーバー（`rmcp`）、開発・検証ツール（`cargo xtask`）は **Rust** で実装しています。
- MP3 エンコードには **LAME 3.100（`libmp3lame`）**（`mp3lame-sys` 経由）、OGG Vorbis エンコードには **libvorbis（aoTuV/Lancer）＋ libogg**（`vorbis_rs` 経由）の C ライブラリを静的リンクしています。Windows でのソースビルドには MSVC Build Tools と Windows SDK が必要です。

## ローカル MCP サーバー連携（`nomayeah-mcp.exe`）

NSIS インストーラーは `nomayeah.exe` と同じインストールフォルダー（既定 `%LOCALAPPDATA%\NomaYeah\`）へ `nomayeah-mcp.exe` を同梱します。

> [!WARNING]
> **Fail-Closed 設計**: 許可ディレクトリ（`--allow-dir`、`NOMAYEAH_ALLOWED_DIRS`、または `--accept-client-roots`）を 1 つも設定しない状態では、読み取りを含めすべてのファイル操作が拒否されます。

### クライアント設定例

```json
{
  "mcpServers": {
    "nomayeah": {
      "command": "C:\\Users\\<user>\\AppData\\Local\\NomaYeah\\nomayeah-mcp.exe",
      "args": [
        "--allow-dir", "D:\\Audio\\Masters",
        "--allow-dir", "D:\\Audio\\Releases"
      ]
    }
  }
}
```

### 提供する 18 ツール・3 Resources・3 Prompts

| 分類 | ツール・識別子 |
| --- | --- |
| **探索・読み取り（3 ツール）** | `nomayeah_list_files`（WAV/MP3/OGG/FLAC の一覧・絞り込み・ページング）、`nomayeah_read_metadata`（タグ・音声情報・C2PA／WAV 同期診断・`FileRevision` 取得）、`nomayeah_inspect_artwork`（ジャケット検査・任意 JPEG サムネイル添付）。 |
| **タグ直接編集・一括変換・リネーム（3 ツール）** | `nomayeah_edit_metadata`、`nomayeah_transform_tags`（ファイル名⇔タグ、曲名リスト、連番、正規表現置換、整形、WAV 同期、C2PA/ID3v1 除去）、`nomayeah_rename_from_tags`。 |
| **ジャケット操作（4 ツール）** | `nomayeah_set_artwork`、`nomayeah_remove_artwork`、`nomayeah_optimize_artwork`、`nomayeah_extract_artwork`。 |
| **WAV 無音正規化・4 形式変換（2 ツール）** | `nomayeah_plan_convert`、`nomayeah_convert_audio`（元ファイル非変更・no-clobber で WAV/MP3/OGG/FLAC 書き出し、変換時タグ／ジャケット適用対応）。 |
| **2 段階コミット・履歴・Undo・プリセット（6 ツール）** | `nomayeah_apply_plan`（ワンタイム `plan_id` 適用）、`nomayeah_list_history`、`nomayeah_undo_batch`、`nomayeah_list_presets`、`nomayeah_save_preset`、`nomayeah_delete_preset`。 |
| **Resources（3 種）** | `nomayeah://capabilities`, `nomayeah://presets`, `nomayeah://history`。 |
| **Prompts（3 種）** | `tag_album_folder`, `prepare_release_bundle`, `prepare_lightweight_ogg`。 |

GUI 固有の対話機能（スピーカーでの試聴・A/B 再生、Windows Explorer でファイルの場所を開く操作）は MCP の対象外です。起動オプション・入出力仕様・エラーコードの詳細は [`docs/MCP_REFERENCE.md`](./docs/MCP_REFERENCE.md) を参照してください。

## 設定・プリセット・Undo ジャーナルの保存先

| データ | 既定の保存先 | 備考 |
| --- | --- | --- |
| プリセット（GUI / MCP 共有） | `%APPDATA%\nayuengin\NomaYeah\presets.json` | 環境変数 `NOMAYEAH_DATA_DIR` で上書き可 |
| UI 表示・試聴設定 | `%APPDATA%\nayuengin\NomaYeah\ui_prefs.json` | 環境変数 `NOMAYEAH_DATA_DIR` で上書き可 |
| 直接編集 Undo ジャーナル | `%LOCALAPPDATA%\nayuengin\NomaYeah\undo\` | 環境変数 `NOMAYEAH_DATA_DIR` で上書き可（直近 20 バッチ / 500 MiB 上限 GC） |

macOS（ソースビルド実行）を含む Unix 系では、XDG フォールバックとして `presets.json` / `ui_prefs.json` は `$XDG_CONFIG_HOME/nayuengin/NomaYeah/`（未設定時は `~/.config/nayuengin/NomaYeah/`）、Undo ジャーナルは `$XDG_DATA_HOME/nayuengin/NomaYeah/undo/`（未設定時は `~/.local/share/nayuengin/NomaYeah/undo/`）に保存されます（いずれも `NOMAYEAH_DATA_DIR` で上書き可）。

## ソースからのビルド

### 前提環境

- **OS**: Windows 10（22H2 以降）/ Windows 11（x64）（公式サポート・配布バイナリ対象）、または macOS（ソースビルド・ローカル実行対応）
- **Rust**: **1.95 以降** の stable（`x86_64-pc-windows-msvc` / macOS）— `rustup default stable` で導入（開発ツール `xtask/` 単体は 1.88 以上）
- **Visual Studio Build Tools 2022（Windows）**: 「C++ によるデスクトップ開発」および Windows SDK（同梱 C コーデックのビルドと、`build.rs` による `rc.exe` アイコン・バージョン埋め込みに必須）
- **Xcode Command Line Tools（macOS）**: `xcode-select --install`（同梱 C コーデック LAME / libvorbis / libogg のコンパイルに必須）
- **`cargo-deny`**: `cargo install --locked cargo-deny`（`cargo xtask verify` 実行時）
- **`cargo-packager`**: `cargo install --locked cargo-packager`（`cargo xtask bundle` で NSIS インストーラーをビルドする場合のみ）

### ビルド・検証コマンド

```bash
git clone https://github.com/nayuengin/noma-yeah.git
cd noma-yeah
cargo xtask install-hooks                          # git フックを有効化（clone ごとに初回のみ）
cargo build --release --locked                     # ローカル release ビルド -> target/release/nomayeah(.exe) と nomayeah-mcp(.exe)
cargo run                                          # GUI を開発ビルドで起動
cargo run --bin nomayeah-mcp -- --allow-dir <dir>  # MCP サーバーをローカル起動
cargo xtask verify                                 # 全 11 品質ゲート（Windows 向け。macOS 向け手順は CONTRIBUTING.md を参照）
cargo xtask notices --check                        # THIRD_PARTY_NOTICES.md と Cargo.lock の一致検証（再生成は --check なし）
cargo xtask dist-build                             # パス無し配布バイナリ生成（--profile dist）＋個人パス・静的 CRT・PDB 自動監査
cargo xtask bundle                                 # パス無し配布バイナリ生成＋監査＋NSIS インストーラー生成（target/dist/bundle/nsis/）
cargo xtask audit-paths <path>...                  # 任意のファイル／展開ディレクトリの個人パス・PE 衛生検査
```

任意のミューテーションテスト（`cargo-mutants`）については [`docs/MUTATION_TESTING.md`](./docs/MUTATION_TESTING.md) を参照してください。

### リリースと LGPL 再リンクキット

`nayuengin/noma-yeah` の各バイナリ GitHub Release は `v<version>` タグ形式（例: `v1.4.2`）で作成され、同じタグから生成した Windows NSIS インストーラー（`NomaYeah_<version>_x64-setup.exe`）と LGPL 再リンクキット（`v<version>-lgpl-relink-kit.zip`）の 2 資産を添付します。過去版の受領者が後からでも対応キットを入手できるよう、公開済み Release の自動削除（剪定）は行いません。

メンテナは clean な公開済み `vX.Y.Z` タグから `cargo xtask release --tag vX.Y.Z`（アップロードなしの検証には `--validate-only` / `--no-upload`）または **Release** GitHub Actions ワークフロー（`v[0-9]+.[0-9]+.[0-9]+` タグ push または `workflow_dispatch`［タグ一意確定時は `tag` 入力省略可］で起動し、公開前に必ず読み取り専用 `--no-upload` ドライラン検証を通過、公開ジョブのみ `environment: release`・`contents: write`）で公開できます。配布ビルドは `[profile.dist]`（`cargo xtask dist-build` / `cargo xtask bundle`）を使い、動的な `--remap-path-prefix`・`/PDBALTPATH:%_PDB%`・`+crt-static` 維持およびビルド後の個人パス／PE 自動監査（fail-closed）を通してビルド機の個人パス混入を防ぎます。

## ドキュメント一覧

| ファイル | 用途 |
| --- | --- |
| [`README.md`](./README.md) / [`README.en.md`](./README.en.md) | プロジェクト概要・初回手順・MCP 要約・ソースビルド（日／英） |
| [`docs/MCP_REFERENCE.md`](./docs/MCP_REFERENCE.md) | `nomayeah-mcp` の起動オプション・セキュリティ境界・全 18 ツール仕様 |
| [`docs/WAV_PRESERVATION.md`](./docs/WAV_PRESERVATION.md) | WAV / RIFF 保全条件と音声処理の契約・テスト要件 |
| [`CONTRIBUTING.md`](./CONTRIBUTING.md) | 開発環境構築・ラベル運用・AI 開示方針・コミット規約・PR ルール |
| [`AGENTS.md`](./AGENTS.md) | AI メンテナ憲章・技術契約・利用者向け文書同期ルール・権限境界 |
| [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) | 非自明な設計判断の記録（egui、RIFF、直接編集、MCP、試聴等） |
| [`docs/TROUBLESHOOTING.md`](./docs/TROUBLESHOOTING.md) | ビルド・検証・実行時の既知のハマりどころと対処法 |
| [`docs/WINDOWS_RELINK.md`](./docs/WINDOWS_RELINK.md) | LGPL（`libmp3lame`）差し替え・Windows 再リンク手順 |
| [`docs/MUTATION_TESTING.md`](./docs/MUTATION_TESTING.md) | `cargo-mutants` の導入・実行手順と履歴 |
| [`THIRD_PARTY_NOTICES.md`](./THIRD_PARTY_NOTICES.md) | サードパーティ依存・C コーデック・NSIS インストーラーのライセンス告知 |
| [`SECURITY.md`](./SECURITY.md) | 脆弱性報告手順（GitHub Private Vulnerability Reporting）と脅威モデル |
| [`CODE_OF_CONDUCT.md`](./CODE_OF_CONDUCT.md) | Contributor Covenant v2.1 と非公開連絡先 |
| [`CHANGELOG.md`](./CHANGELOG.md) | リリース履歴と既知の制約 |

## コントリビューター

NomaYeah はコントリビューターのみなさまに支えられています。ありがとうございます。

<a href="https://github.com/TakehiroT"><img src="https://github.com/TakehiroT.png" width="64" height="64" alt="TakehiroT" /></a>

- [@TakehiroT](https://github.com/TakehiroT) — macOS ソースビルド・ローカル実行サポート（#15 / #17）
## ライセンスとサードパーティ告知

NomaYeah 本体のソースコードおよびオリジナルアイコン素材（`assets/icons/`）は [MIT ライセンス](./LICENSE) で提供されます。

MP3 エンコード機能は LAME 3.100 / libmp3lame（コンパイル対象のエンコーダー部のみ使用。大半のファイルは `LGPL-2.0-or-later`、`libmp3lame/gain_analysis.c`/`.h` は `LGPL-2.1-or-later`。任意の `mpglib` デコーダー feature は無効でバイナリにはリンクされませんが、再リンクキットには未改変の上流 `lame-3.100/` ツリー全体を含みます）を `mp3lame-sys 0.1.11`・`mp3lame-encoder 0.2.5`（`LGPL-3.0-only`）経由で静的リンクしています。各バイナリの GitHub Release には、同じタグの完全なアプリソース・LGPL クレートと LAME ソース・ライセンス本文・Windows 再リンク手順・SHA-256 manifest をまとめた `v<version>-lgpl-relink-kit.zip` を添付します。

このほか `vorbis_rs` / libvorbis（aoTuV） / libogg（`BSD-3-Clause`）、`flacenc` / `rmcp` / `cpal`（`Apache-2.0`）、Symphonia 0.6.1（`MPL-2.0`、未改変、GUI のみ）、`libloading`（`ISC`）、`foldhash`（`Zlib`）、`dpi`（`Apache-2.0 AND MIT`、`LICENSE-LIBM-MIT` 含む）、ICU4X（`Unicode-3.0`）、各種ソース・データ埋め込み告知（AccessKit の Chromium `BSD-3-Clause`、`image` の IJG `libjpeg` 9a 謝辞、W3C 仕様由来定義、Khronos EGL/WGL レジストリ、UCD 16/17 テーブル）、および NSIS 3.09 インストーラー本体と `nsis_tauri_utils.dll`（内蔵 TLS/暗号依存を含む）を使用しています。インストール先 `legal/` にも本体ライセンス・告知・GNU LGPL/GPL 本文（`GNU-LGPL-2.0.txt` / `GNU-LGPL-2.1.txt` / `GNU-LGPL-3.0.txt` / `GNU-GPL-3.0.txt`）・Windows 再リンク手順を同梱します。詳細は [`THIRD_PARTY_NOTICES.md`](./THIRD_PARTY_NOTICES.md) と [`docs/WINDOWS_RELINK.md`](./docs/WINDOWS_RELINK.md) を参照してください。
