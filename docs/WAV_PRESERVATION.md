# WAV 保全条件と音声処理の契約 (`src/audio/`)

`src/audio/` および WAV タグ書き戻し（`src/metadata/codec/wav.rs`）を変更するときに必ず守る仕様・不変条件・テスト要件です。

---

## 1. 契約サマリ

1. **RIFF 非 `data` チャンクのバイト単位保持**:
   - **タグ編集なし**（変換時 `metadata_patch == None` および `audio::normalize_file`）: `fmt `・`data`・C2PA（既定の除去対象）以外の全チャンク（`bext`, `iXML`, `cue `, `smpl`, `LIST`, `id3 `, ベンダ独自チャンク等）を、中身を解釈せず順序・生バイト・奇数長後の `0x00` パディングを含めて 1 バイトも変えずに書き戻します。
   - **タグ編集あり**（変換時 `metadata_patch == Some(_)` または直接メタデータ編集）: 更新対象は `id3 ` / `ID3 ` チャンクと（`WavTagPolicy::Id3AndListInfoSync` 時の）`LIST/INFO` チャンクのみに限定します。それ以外の全チャンク（`fmt `, `data`, `bext`, `iXML`, `cue `, `smpl`, `LIST/adtl`, 非管理 INFO サブチャンク, ベンダ独自チャンク）は順序・生バイト・パディングを含めて 1 バイトも変更しません。直接編集では `data` チャンクの SHA-256 一致を書き出し後自己検証と回帰テストの双方で保証します。
2. **サンプル列のビット深度保持コピー**:
   - 無音検出のため内部で f32 にデコードしますが、出力する WAV の `data` ペイロードは入力バイト列のスライス切り出しと無音ゼロ値の連結で組み立てます（フェードアウト適用区間を除く）。リサンプリング・ビット深度変換・再量子化は行いません。
   - 無音パディングのゼロ値は `normalize.rs::silent_bytes` を唯一の窓口とし、8-bit PCM は `0x80`（unsigned offset-binary）、その他は `0x00` を生成します。
3. **C2PA 構造除去（既定 ON・温存切替可）**:
   - `src/audio/c2pa.rs` が C2PA 2.2 Appendix A.3 の構造判定で除去します（WAV: RIFF `C2PA` チャンク、`id3 ` 内 `application/c2pa` / `application/x-c2pa-manifest-store` の `GEOB` と `APIC` 内画像。他形式・新規ジャケットは MP3 ID3v2、OGG `METADATA_BLOCK_PICTURE`、FLAC `PICTURE`／先頭 ID3v2、PNG `caBX`、JPEG APP11 JUMBF、WebP `C2PA`）。
   - 変換時は `keep_c2pa: true`、直接編集時は `strip_c2pa: false` で温存できます。直接編集では除去箇所を保存前 Diff 確認画面と MCP dry-run に必ず明示します。
   - 例外: `audio::normalize_file`（ライブラリ単体 API）は C2PA 除去を行わず全非 `data` チャンクを保持します。ID3v2.2、タグ全体の unsynchronisation、拡張ヘッダー、圧縮・暗号化フラグ付きフレームは解釈せずそのまま残します。

---

## 2. 実装ファイルの対応

| パス | 役割 | 主な公開 API |
| --- | --- | --- |
| `src/audio/mod.rs` | 再エクスポート | `normalize_file`, `NormalizeConfig`, `NormalizeReport` |
| `src/audio/riff.rs` | 自作 RIFF パーサ／ライタ、`fmt ` パース | `RiffFile::read`, `read_without_data`, `parse_audio_layout`, `write`, `Chunk`, `FmtInfo` |
| `src/audio/c2pa.rs` | C2PA 構造検査・除去 | `inspect_c2pa`, `strip_chunks`, `strip_image_bytes`, `Stripped` |
| `src/audio/silence.rs` | dBFS RMS 無音検出・サンプル復号 | `detect_boundaries`, `SilenceConfig`, `SilenceBoundaries`, `SampleCodec` |
| `src/audio/normalize.rs` | trim + pad + fade オーケストレーション | `normalize_file`, `transform_in_memory`, `NormalizeConfig`, `NormalizeReport` |
| `src/audio/fade.rs` | cosine² 自動フェードアウト | `cos_squared_gain`, `attenuate_sample_f32` |
| `src/audio/atomic.rs` | 原子的ファイル書き出し | `write_noclobber`（変換用）, `write_replace`（直接編集用・safe Rust `persist`） |
| `src/audio/flac.rs` / `mp3.rs` / `ogg.rs` | FLAC / MP3 / OGG エンコーダー | 各形式エンコード関数 |
| `src/metadata/codec/wav.rs` | `riff.rs` 直結の `id3 `＋`LIST/INFO` 読み書き | WAV メタデータコーデック |
| `src/pipeline/convert.rs` | 1 ファイルの変換＋メタデータ統合 | `convert`, `ConvertJob`, `ConvertAudioReport` |

---

## 3. RIFF/WAVE 構造と対応フォーマット

```text
"RIFF" | u32 LE riff_size | "WAVE" | (chunk*)
chunk := [4-byte id][u32 LE payload_size][payload bytes][0x00 pad if payload_size is odd]
```

- **偶数バイト境界**: 奇数長ペイロードの直後に 1 バイトの `0x00` パディングが入ります。`Chunk::has_pad_byte()` が `payload.len() % 2 == 1` から自動導出します。
- **4 GiB RIFF32 上限**: RF64 / BW64 / Wave64 は非サポートであり、読み込み時に `AppError::RiffTooLarge` で明示拒否します（破壊より失敗を選ぶ方針）。

### 対応 WAV サンプル形式

| `format_tag` | bits | 無音ゼロ値 | 備考 |
| --- | --- | --- | --- |
| `0x0001` PCM | 8 | `0x80` | unsigned offset-binary |
| `0x0001` PCM | 16 | `0x0000` | signed LE |
| `0x0001` PCM | 24 | `0x000000` | signed LE（検出時は i32 へ sign-extend） |
| `0x0001` PCM | 32 | `0x00000000` | signed LE |
| `0x0003` IEEE float | 32 | `0x00000000` | f32 LE |
| `0x0003` IEEE float | 64 | `0x0000000000000000` | f64 LE |
| `0xFFFE` EXTENSIBLE | — | 上記に準ずる | SubFormat GUID 先頭 2 バイトが実タグ |

> FLAC 変換出力（`src/audio/flac.rs`, `flacenc`）は 8 / 16 / 24-bit 整数 PCM（1〜8 ch、1〜96,000 Hz）のみを無劣化変換します。32-bit 整数 PCM や 32/64-bit IEEE float はサイレント量子化を避けるため `AppError::UnsupportedFormat` で明示拒否します。

---

## 4. 無音検出と正規化アルゴリズム

1. `threshold_linear = 10^(threshold_dbfs / 20)`（dBFS 指定でビット深度非依存）
2. `window_frames = sample_rate * window_ms / 1000`（既定 10 ms）
3. 冒頭・末尾それぞれから全チャンネル連結の windowed RMS（`silence.rs::window_rms`）を走査し、`threshold_linear` 以上になるまでのフレーム数を検出（`head` / `tail`）。
4. 全無音対策として `head + tail > total_frames` の場合は `tail = total_frames - head` にクランプ。
5. `frame_bytes`（`block_align`）の倍数境界で `body_bytes = data[head_trim .. data.len() - tail_trim]` を切り出し、`silent_bytes(head_ms) + body_bytes + silent_bytes(tail_ms)` で新しい `data` ペイロードを構成（任意で末尾に cosine² フェードアウトを適用）。

---

## 5. 新フォーマット追加手順と必須テスト要件

新しい `(format_tag, bits_per_sample)` を追加するときは、以下を揃えて実装します。

1. `riff.rs::parse_fmt`（必要に応じて追加フィールド抽出）
2. `silence.rs::SampleCodec` / `SampleDecoder`（variant 追加・`for_fmt`・`decode` で ±1.0 正規化）
3. `normalize.rs::silent_bytes`（ゼロバイトパターン追加）
4. 以下 5 系統の回帰テスト追加:
   - **RIFF round-trip byte equality**: `data` 未変更時に入出力が 1 バイト単位で完全一致すること（奇数長チャンクのパディング含む）
   - **非 `data` チャンク温存**: `bext` 等を含む入力で元ペイロードがそのまま保持されること
   - **無音検出精度**: 既知の冒頭無音・本文・末尾無音配列に対し ±`window_ms` 以内で境界検出すること
   - **全無音ファイル**: 全サンプル 0 の入力で `head_frames == total_frames && tail_frames == 0` となること
   - **不正入力の拒否**: 途中切断、`RF64` マジック、`block_align == 0` / `channels == 0` / `sample_rate == 0` がパニックせず適切な `AppError` を返すこと

---

## 6. 禁則事項

| 禁止事項 | 理由 |
| --- | --- |
| `hound::WavWriter` や `lofty` で WAV を書き戻す | 非 `data` RIFF チャンク・パディング・順序のバイト単位保持が壊れる |
| WAV のサンプル列を f32/f64 経由で丸めて書き戻す | ビット深度とディザ情報が失われる |
| `data` を `Vec::drain` 等でインプレース書き換えする | 前後同時操作で境界計算ミスを起こしやすい |
| パス検証なしで `File::open` / 書き込みを行う | 入口（`selection::resolve_for_mode`）と直前（`pipeline::validate_*` / `PathGuard`）の二重防御を維持する |
| 未レビューの `unsafe` を追加する | `Cargo.toml` は `unsafe_code = "deny"`（`mp3.rs` の LAME FFI 1 箇所のみ `// SAFETY:` 付きで局所許可） |
