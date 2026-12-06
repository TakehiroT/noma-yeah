# Windowsでlibmp3lameを差し替えて再リンクする

各 GitHub Release には、NSIS インストーラーと同時に
`vX.Y.Z-lgpl-relink-kit.zip` が添付されます。キットは、同じ release tag の完全なアプリケーション
ソース、`mp3lame-encoder-0.2.5`、`mp3lame-sys-0.1.11`、その crate に同梱された
LAME 3.100 ソース（コンパイル対象の `libmp3lame` は `LGPL-2.0-or-later` と `gain_analysis.c`/`.h` の `LGPL-2.1-or-later` が混在）、ライセンス本文（`GNU-LGPL-2.0.txt` / `GNU-LGPL-2.1.txt` / `GNU-LGPL-3.0.txt` / `GNU-GPL-3.0.txt`）、notice、SHA-256 manifest を含みます。

## 必要環境

- Windows 10/11
- Rust stable (`x86_64-pc-windows-msvc`、MSRV 1.95 以上。`xtask` は 1.88 以上)
- Visual Studio Build Tools 2022の「C++によるデスクトップ開発」（MSVCおよびWindows SDK）
- `cargo-packager`（NSIS インストーラーを再ビルドする場合のみ）

## 1. キットを検証する

### 方法A: Windows標準のPowerShellで展開済みファイルを検証する

ZIPを展開したディレクトリへPowerShellで移動し、`SHA256SUMS.txt` 記載の全ファイルを検証します。

```powershell
$lines = Get-Content .\SHA256SUMS.txt
foreach ($line in $lines) {
  $expected, $relative = $line -split '  ', 2
  $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $relative).Hash.ToLowerInvariant()
  if ($actual -ne $expected) { throw "SHA-256 mismatch: $relative" }
}
```

### 方法B: `cargo xtask` でZIPアーカイブを直接検証する

リポジトリ（または展開後の `relink-workspace/`）から、アーカイブ構造・エントリ属性・重複有無・全ファイルのSHA-256を一括検証できます。

```powershell
cargo xtask relink-kit --verify .\vX.Y.Z-lgpl-relink-kit.zip
```

## 2. LAMEを変更する

`third-party-source/mp3lame-sys-0.1.11/lame-3.100/` を編集または、互換性を確認した
差し替えソースで置換します。crateのRust FFIを変更する場合は
`third-party-source/mp3lame-sys-0.1.11/src/`、safe wrapperを変更する場合は
`third-party-source/mp3lame-encoder-0.2.5/src/` を編集します。

## 3. ローカルソースへ差し替えて再リンクする

`application-source/` は release tag の完全かつ未変更のソースです。`relink-workspace/` はそのコピーに
キット内の 2 crate を選ぶ Cargo の `patch` だけを追加し、対応する lockfile を生成した作業用ツリーです。

Cargo は作業ディレクトリを起点に `.cargo/config.toml`（`target-feature=+crt-static` を含む）を探索するため、**必ず `relink-workspace` へ移動してからビルドを実行してください**。

```powershell
Push-Location .\relink-workspace
try {
  cargo build --release --locked
} finally {
  Pop-Location
}
```

`mp3lame-sys` の Windows build script が LAME の C ソースを MSVC で静的ライブラリへコンパイルし、
Rust アプリケーションを再リンクします。環境変数 `CARGO_TARGET_DIR` を設定していない場合、生成物は
`relink-workspace/target/release/nomayeah.exe`（GUI）および
`relink-workspace/target/release/nomayeah-mcp.exe`（MCP サーバー）に出力されます。
NSIS インストーラーも再生成する場合は、`cargo-packager` を導入した状態で
`relink-workspace/` へ移動し、`cargo xtask bundle` を実行してください（`[profile.dist]`＋パスリマップ・個人パス／静的 CRT 自動監査を通したインストーラーが `relink-workspace/target/dist/bundle/nsis/` に出力されます）。

## 4. MP3回帰を確認する

```powershell
Push-Location .\relink-workspace
try {
  cargo test --release --locked
} finally {
  Pop-Location
}
```

特に、MP3 frame sync、CBR/VBR、48 kHzを超える入力のsample-rate変換、ID3 metadataの
golden testsが成功することを確認してください。
