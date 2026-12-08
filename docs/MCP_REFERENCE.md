# NomaYeah MCP サーバー リファレンス (`nomayeah-mcp`)

NomaYeah に同梱されるローカル MCP（Model Context Protocol）stdio サーバー `nomayeah-mcp.exe` の利用仕様です。
GUI（`nomayeah.exe`）と同じ Rust ライブラリ（`wav_silence_normalizer_lib`）を直接呼び出し、ファイル探索・タグ閲覧/編集・一括変換・ジャケット操作・WAV 無音正規化/4 形式変換・保存履歴/Undo・共有プリセット管理を、AI エージェントや MCP クライアントから安全に実行できます。

> GUI 固有の対話機能（スピーカーでのリアルタイム試聴・A/B 再生、Windows Explorer でファイルを選択表示する操作）は MCP の対象外です。

---

## 1. 起動方法と CLI オプション

トランスポートは **MCP stdio**（`rmcp` の `transport-io`）です。`stdout` は JSON-RPC フレーム専用、診断ログはすべて `stderr` へ出力されます。

```text
nomayeah-mcp [OPTIONS]
```

| オプション / 環境変数 | 内容 |
| --- | --- |
| `--allow-dir <PATH>` | ファイル操作を許可する実ディレクトリ（絶対パス・繰り返し指定可・`--allow-dir=<PATH>` 形式も可） |
| `--accept-client-roots` | MCP クライアントが `roots/list` で提示するローカルディレクトリ（`file://` のみ、UNC・リモートホスト拒否）も許可ルートとして受理 |
| `--read-only` | 読み取り専用モード。書き込み系 12 ツールを `tools/list` から除外し、直接呼出しも `read_only_mode` で拒否 |
| `--plan-ttl-secs <SECS>` | ワンタイム `plan_id` の有効期限（既定 `900` 秒、指定可能範囲 `1..=86400`） |
| `-V`, `--version` | バージョン表示して終了 |
| `-h`, `--help` | ヘルプ表示して終了 |
| `NOMAYEAH_ALLOWED_DIRS` | 許可ルートのパス一覧（Windows は `;` 区切り、Unix は `:` 区切り）。`--allow-dir` と併用可 |
| `NOMAYEAH_DATA_DIR` | 共有プリセット（`presets.json`）および直接編集 Undo ジャーナル（`undo/`）の保存先ルートを上書き |

### MCP クライアント設定例

NSIS インストーラーで導入した場合、`nomayeah-mcp.exe` は既定で `%LOCALAPPDATA%\NomaYeah\nomayeah-mcp.exe` に配置されます（Windows ソースビルド時は `target\release\nomayeah-mcp.exe`、macOS ソースビルド時は `target/release/nomayeah-mcp`）。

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

---

## 2. セキュリティ境界と 2 段階コミット

### Fail-Closed の許可ルート制 (`PathGuard`)

- **許可ルート未設定時は全拒否**: `--allow-dir`、`NOMAYEAH_ALLOWED_DIRS`、`--accept-client-roots` のいずれも設定されていない状態では、読み取りを含めすべてのファイル操作ツールが `allowed_roots_not_configured` で拒否されます。
- **厳格なパス検証**: 音声ファイル・ジャケット画像・抽出先ディレクトリ・Undo 対象を含む全パス引数に対し、絶対パス必須、`..` 拒否、許可ルートから対象までの全親階層の symlink / NTFS reparse point（ジャンクション等）拒否、`canonicalize` 後の許可ルート配下照合を強制します。macOS では、標準システムルートの symlink（`/var` → `/private/var`、`/tmp` → `/private/tmp`、`/etc` → `/private/etc`）のみターゲット検証後に受理し、ユーザーが作成した symlink は引き続き拒否します。
- **拡張子と規模の上限**:
  - 対象音声形式: `.wav`, `.mp3`, `.ogg`, `.flac`（変換入力は `.wav` のみ）
  - 対象ジャケット画像形式: `.png`, `.jpg`, `.jpeg`, `.webp`
  - 1 バッチ上限: `1,000` ファイル（`nomayeah_read_metadata` は `1..=100`、`nomayeah_list_files` は 1 ページ最大 `500`・走査上限 `10,000`）
  - 画像上限: `32 MiB`、最大辺 `16,384 px`、最大総画素数 `64 MP`
  - 正規表現コンパイルサイズ上限: `1 MiB`

### 既定 `dry_run: true` と `plan_id` 2 段階コミット (`PlanStore`)

既存ファイルを書き換える直接編集系ツールは、既定で `dry_run: true` として動作します。

1. ツールを `dry_run: true`（省略可）で呼び出すと、対象ファイルの検証・Diff 計算（C2PA 除去箇所の明示を含む）を行い、全対象パス・変更内容・各ファイルの `FileRevision` を束縛したワンタイム **`plan_id`** を発行します（既定 TTL 15 分、メモリ内最大 32 件 LRU）。
2. Diff と警告を確認したうえで、`nomayeah_apply_plan({ "plan_id": "..." })` を呼び出します。
3. 適用時は `FileRevision` 楽観ロック照合 → 一時ファイル書き出し＋書き出し後自己検証 → 原子的置換 → ディスク Undo ジャーナル記録（`batch_id` 発行）の順に実行され、`plan_id` は消費済みになります。

**1 コール実行の例外**:

- **変換実行（`nomayeah_convert_audio`）** と **ジャケット抽出（`nomayeah_extract_artwork`）** は元ファイルを変更しない no-clobber 新規書き出しのため、`plan_id` なしでも 1 コールで実行できます（`nomayeah_plan_convert` で事前計画して `nomayeah_apply_plan` で適用する経路も使えます）。
- **単一ファイルの単純なタグ更新** に限り、`expected_revision` を明示したうえで `dry_run: false` による 1 コール実行を許容します。複数ファイル、リネーム（`nomayeah_rename_from_tags`）、タグ/ジャケットの全消去（`all: true` 等）は常に `plan_id` が必須です。

---

## 3. 全 18 ツール仕様

すべてのツールは `outputSchema` と `ToolAnnotations` を宣言し、結果として型付き JSON（`structuredContent`）と人間向け要約テキスト（`content`、`response_format: "markdown" | "json"` 切替可）の両方を返します。

### 3.1 探索・読み取り系（`readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`）

| ツール名 | 主な入力パラメータ | 主な出力（`structuredContent`） |
| --- | --- | --- |
| `nomayeah_list_files` | `dir`, `recursive?` (`false`), `formats?` (`wav`/`mp3`/`ogg`/`flac`), `filter?` (`query`, `missing_artwork`, `has_c2pa`, `missing_fields`, `wav_sync_mismatch`), `sort_by?` (`name`/`path`/`size`/`modified`), `limit?` (`50`, 最大 `500`), `offset?` (`0`) | `total_count`, `count`, `offset`, `has_more`, `next_offset`, `items[]`（パス・形式・サイズ・更新時刻・主要タグ・ジャケット有無・C2PA 有無・WAV 同期ズレ有無）, `warnings` |
| `nomayeah_read_metadata` | `paths` (`1..=100`), `include_raw_chunks?` (`false`) | `items[]`（`FileMetadataSnapshot`：`revision`, `audio_info`, `metadata`, `diagnostics`, 任意の `raw_chunks`）, `errors[]`（画像生バイトは除外） |
| `nomayeah_inspect_artwork` | `path`, `include_thumbnail?` (`false`), `thumbnail_max_px?` (`256`, `1..=512`) | `path`, `pictures[]`（`index`, `picture_type`, `mime_type`, `description`, `width`, `height`, `byte_len`, `sha256`, `has_c2pa`）, `thumbnails_attached`（`include_thumbnail: true` 時は JPEG Base64 の `ImageContent` を添付） |

### 3.2 タグ直接編集・一括変換・リネーム系（`destructiveHint: true`、既定 `dry_run: true`）

| ツール名 | 主な入力パラメータ | 主な出力（`structuredContent`） |
| --- | --- | --- |
| `nomayeah_edit_metadata` | `targets?` (`[{ path, patch?, expected_revision? }]`) または `paths?` + `common_patch?`, `options?` (`wav_tag_policy`, `id3v2_version`, `id3v1_policy`, `strip_c2pa` 既定 `true`, `strip_flac_id3v2` 既定 `false`, `create_full_backup` 既定 `false`, `on_error`), `dry_run?` (`true`) | `dry_run`, `plan_id?`, `expires_at?`, `affected_count`, `unchanged_count`, `diffs[]`, `expected_revisions[]`, `warnings[]`, `execution?` |
| `nomayeah_transform_tags` | `paths` (`1..=1000`), `actions`（順序付き `TagAction[]`: `filename_to_tag`, `tag_to_tag`, `text_list_to_tags`, `auto_number`, `replace`, `case_convert`, `trim_whitespace`, `width_normalize`, `sync_wav_tags`, `strip_c2pa`, `strip_id3v1`）, `expected_revision?`, `options?`, `dry_run?` (`true`) | `dry_run`, `plan_id?`, `expires_at?`, `affected_count`, `unchanged_count`, `skipped_count`, `diffs[]`, `warnings[]`, `execution?` |
| `nomayeah_rename_from_tags` | `paths` (`1..=1000`), `pattern`（例: `"$num(%track%,2) - %title%"`）, `conflict_policy?` (`error`/`number`, 既定 `error`), `sanitize_char?` (`"_"`), `dry_run?` (`true` 必須) | `plan_id?`, `expires_at?`, `rename_count`, `unchanged_count`, `conflict_count`, `renames[]`（`from`, `to`, `collision`, `unchanged`, `is_case_only`, `sanitized_notes`, `error?`）, `errors[]` |

### 3.3 ジャケット画像操作系

| ツール名 | 主な入力パラメータ | 特性 | 主な出力（`structuredContent`） |
| --- | --- | --- | --- |
| `nomayeah_set_artwork` | `paths`, `source` (`{ path }` または `{ base64, mime_type }`), `mode?` (`replace_front`/`add`/`replace_all`), `picture_type?` (`cover_front`), `description?`, `optimize?`, `strip_c2pa?` (`true`), `expected_revision?`, `dry_run?` (`true`) | `destructiveHint: true` | `dry_run`, `plan_id?`, `expires_at?`, `resolved_image`, `affected_count`, `unchanged_count`, `diffs[]`, `warnings[]`, `execution?` |
| `nomayeah_remove_artwork` | `paths`, `picture_types?`, `indices?`, `all?` (`false`、`true` 時は `plan_id` 必須), `expected_revision?`, `dry_run?` (`true`) | `destructiveHint: true` | `dry_run`, `plan_id?`, `expires_at?`, `affected_count`, `unchanged_count`, `diffs[]`, `warnings[]`, `execution?` |
| `nomayeah_optimize_artwork` | `paths`, `max_dimension?` (`1000`), `square_mode?` (`none`/`crop_center`/`pad`), `target_format?` (`jpeg`/`png`/`keep`, 既定 `jpeg`), `jpeg_quality?` (`85`), `strip_c2pa?` (`true`), `expected_revision?`, `dry_run?` (`true`) | `destructiveHint: true`, `idempotentHint: true` | `dry_run`, `plan_id?`, `expires_at?`, `total_before_bytes`, `total_after_bytes`, `affected_count`, `unchanged_count`, `diffs[]`, `warnings[]`, `execution?` |
| `nomayeah_extract_artwork` | `paths`, `output_dir?`（省略時は元ファイル同フォルダー）, `filename_template?` (`"%_filename%"`), `picture_index?` (`0`), `deduplicate_by_sha256?` (`false`), `strip_c2pa?` (`true`), `dry_run?` (`false`) | `destructiveHint: false`（no-clobber 新規出力） | `dry_run`, `extracted[]`, `skipped[]`, `errors[]` |

### 3.4 変換・無音正規化系（元ファイル非変更・no-clobber）

| ツール名 | 主な入力パラメータ | 特性 | 主な出力（`structuredContent`） |
| --- | --- | --- | --- |
| `nomayeah_plan_convert` | `inputs` (WAV のみ `1..=1000`), `formats` (`wav`/`mp3`/`ogg`/`flac`), `append_suffix?` (`true`, `.nomayeah`), `filename_template?`, `sanitize_char?` (`"_"`), `normalize?`（既定: 有効・冒頭 500 ms・末尾 1000 ms・-60 dBFS）, `mp3?`（既定 CBR 128 kbps）, `ogg?`（既定 q3・`metadata_mode: "none"`）, `wav_tag_policy?`, `id3v2_version?`, `copy_metadata?` (`true`), `keep_c2pa?` (`false`), `metadata_patch?`, `per_file_patches?`, `transform_actions?` | `readOnlyHint: true`, `destructiveHint: false` | `plan_id`, `expires_at`, `jobs[]`（`input`, `output`, `format`, `metadata_diff`, `warnings`）, `warnings[]` |
| `nomayeah_convert_audio` | `plan_id?` または `nomayeah_plan_convert` と同等の直接パラメータ, `on_error?` (`continue`/`stop`, 既定 `continue`) | `destructiveHint: false`（no-clobber 新規出力） | `succeeded`, `failed`, `total`, `reports[]` (`ConvertAudioReport`), `errors[]` |

### 3.5 計画適用・履歴・Undo・プリセット系

| ツール名 | 主な入力パラメータ | 特性 | 主な出力（`structuredContent`） |
| --- | --- | --- | --- |
| `nomayeah_apply_plan` | `plan_id`, `on_error?` (`continue`/`stop`) | `destructiveHint: true` | `kind`, `batch_id?`, `succeeded`, `failed`, `unchanged`, `undoable`, `results[]`, `convert_reports[]`, `errors[]` |
| `nomayeah_list_history` | `limit?` (`20`, `1..=100`) | `readOnlyHint: true` | `batches[]`（`batch_id`, `created_at`, `created_at_unix_ms`, `summary`, `file_count`, `undoable`, `undone`） |
| `nomayeah_undo_batch` | `batch_id`, `dry_run?` (`true`), `on_error?` | `destructiveHint: true` | `batch_id`, `dry_run`, `plan_id?`, `expires_at?`, `plan?`, `restored_count?`, `failed_count?`, `fully_undone?`, `errors[]` |
| `nomayeah_list_presets` | `kind?` (`convert`/`tag_template`/`artwork`/`all`, 既定 `all`) | `readOnlyHint: true` | `presets[]` |
| `nomayeah_save_preset` | `name`, `kind` (`convert`/`tag_template`/`artwork`), `description?`, `payload`, `overwrite?` (`false`) | `destructiveHint: false`, `idempotentHint: true` | `name`, `kind`, `saved`, `preset` |
| `nomayeah_delete_preset` | `name`（組み込みプリセットは削除不可） | `destructiveHint: true` | `name`, `deleted` |

---

## 4. Resources と Prompts

### Resources（3 種、すべて `application/json`）

- **`nomayeah://capabilities`** — サーバーバージョン、現在の許可ルート一覧、`read_only` フラグ、対応形式、既定設定、各上限値、19 標準タグ＋拡張タグ＋ジャケットの形式別マッピング表、利用可能なテンプレートのプレースホルダと関数一覧、2 段階コミット規約。
- **`nomayeah://presets`** — GUI と共有している組み込み／ユーザー保存プリセット一覧（`presets.json`）。
- **`nomayeah://history`** — 永続 Undo ジャーナルに記録された直近 20 件の直接編集バッチ履歴。

### Prompts（3 種）

- **`tag_album_folder`** (`dir` 必須, `album?`, `artist?`, `tracklist?`) — アルバムフォルダーの走査から `dry_run: true` の Diff 提示、`nomayeah_apply_plan` 適用、`batch_id` 報告までの標準ワークフロー。
- **`prepare_release_bundle`** (`dir` 必須, `album?`, `artist?`, `cover_path?`, `formats?` 既定 `wav,mp3,flac`) — マスター WAV の無音正規化・ジャケット最適化（C2PA 除去）・タグ付与・複数形式書き出し計画。
- **`prepare_lightweight_ogg`** (`dir` 必須, `quality?` 既定 `3`, `mono?` 既定 `false`) — 無音正規化・C2PA 除去・タグなし軽量 OGG Vorbis 変換計画。

---

## 5. 書式テンプレート構文（タグ変換・リネーム・出力名共通）

- **プレースホルダ**: `%title%`, `%artist%`, `%album%`, `%albumartist%`, `%track%`, `%tracktotal%`, `%disc%`, `%disctotal%`, `%year%`, `%date%`, `%genre%`, `%composer%`, `%comment%`, `%bpm%`, `%key%`, `%isrc%`, `%_filename%`, `%_directory%`, `%_parent_directory%`, `%_ext%`, `%dummy%`
- **組み込み関数**（副作用なし・再帰深度上限 8・出力長上限 64 KiB・`$num` パディング幅上限 64）:
  - `$num(x, n)`、`$trim(x)`、`$lower(x)`、`$upper(x)`、`$caps(x)`
  - `$replace(x, from, to)`、`$left(x, n)`、`$right(x, n)`
  - `$if(cond, then, else)`、`$if2(a, b)`

---

## 6. 構造化エラーコード

ツール実行時のエラーは JSON-RPC のプロトコルエラーではなく、`CallToolResult { is_error: true }` 内の構造化 JSON（`{ code, stage, path?, detail, retryable, suggestion }`）として返されます。

| `code` | `stage` | `retryable` | 主な発生条件 |
| --- | --- | :---: | --- |
| `allowed_roots_not_configured` | `authz` | `false` | 許可ディレクトリが 0 件のままファイル操作を呼び出した |
| `path_outside_allowed_roots` | `authz` | `false` | 許可ルート外のパス、相対パス、symlink / NTFS ジャンクション脱出 |
| `read_only_mode` | `authz` | `false` | `--read-only` 起動時に書き込み系ツールを呼び出した |
| `plan_required` | `planning` | `false` | `plan_id` が必須の操作に対し `dry_run: false` を指定した |
| `plan_not_found` / `plan_expired` | `commit` | `false` | 不明・消費済み・TTL 切れの `plan_id` を渡した |
| `stale_file` | `commit` | `false` | 計画・読込後に外部アプリが対象ファイルを変更した |
| `file_locked` | `commit` | `true` | 他アプリが対象ファイルをロック中（共有違反） |
| `verification_failed` | `verify` | `false` | 書き出し後の一時ファイル整合検証に失敗（元ファイルは無傷） |
| `rename_conflict` | `planning` | `false` | ファイル名衝突・Windows 予約名・240 UTF-16 文字超過 |
| `invalid_template` / `invalid_argument` | `planning` | `false` | テンプレート構文エラー・未知関数・不正引数・正規表現エラー |
| `unsupported_image_format` / `image_too_large` | `artwork` | `false` | 非対応画像形式・32 MiB / 16,384 px / 64 MP 上限超過 |

---

## 7. 代表的なワークフロー例

アルバムフォルダーのマスター WAV から、無音正規化・ジャケット最適化（C2PA 除去）・タグ付与をまとめて行い WAV / MP3 / FLAC を出力する例です。

1. `nomayeah_list_files({ "dir": "D:\\Audio\\Masters\\EP01", "formats": ["wav"] })` で対象 WAV を列挙する。
2. `nomayeah_plan_convert` で計画を作成する:
   ```json
   {
     "inputs": ["D:\\Audio\\Masters\\EP01\\01 - Opening.wav"],
     "formats": ["wav", "mp3", "flac"],
     "normalize": { "enabled": true, "head_ms": 500, "tail_ms": 1000 },
     "keep_c2pa": false,
     "metadata_patch": {
       "album": { "op": "set", "value": "Winter EP" },
       "artist": { "op": "set", "value": "Example Artist" },
       "date": { "op": "set", "value": "2026" },
       "pictures": {
         "op": "replace_front",
         "image": { "path": "D:\\Audio\\Masters\\EP01\\cover.png" },
         "optimize": { "max_dimension": 1400, "target_format": "jpeg", "jpeg_quality": 90 }
       }
     },
     "transform_actions": [
       { "type": "filename_to_tag", "pattern": "%track% - %title%" },
       { "type": "auto_number", "set_total": true }
     ]
   }
   ```
3. 返却された出力パス・タグ Diff・C2PA 除去予定を確認し、`nomayeah_apply_plan({ "plan_id": "<返却された plan_id>" })` で書き出す（元の WAV は変更されません）。
