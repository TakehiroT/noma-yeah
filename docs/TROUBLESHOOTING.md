# Troubleshooting

既知のハマりどころと対処法。新しいハマりどころを踏んだら追記する運用。

---

## ビルド / ローカル開発

### `cargo build` が `build.rs` の rc.exe で止まる

**症状**: `the Windows SDK resource compiler (rc.exe) embeds the icon` で build script が panic する。

**原因**: `build.rs` は `winresource` で `assets/icons/icon.ico` とバージョン情報を
GUI（`nomayeah.exe`）および MCP サーバー（`nomayeah-mcp.exe`）の両 exe に
埋め込む。そのために Windows SDK の `rc.exe` を使うが、SDK が入っていない。

**対処**: Visual Studio Build Tools 2022 のインストーラーで「Windows 11 SDK」（または
Windows 10 SDK）を追加する。`RC_PATH` 環境変数で `rc.exe` の場所を直接指定してもよい。

---

### `cargo build` で `error: linking with link.exe failed`

**原因**: MSVC Build Tools が未導入、または `link.exe` がパスに無い。

**対処**:

1. [Visual Studio Build Tools 2022](https://visualstudio.microsoft.com/visual-cpp-build-tools/)
   をインストール (C++ build tools workload)
2. `x64 Native Tools Command Prompt for VS 2022` から `cargo build` を実行
3. または Rust を `rustup default stable-x86_64-pc-windows-msvc` で
   明示的にセットアップ

---

### macOS のソースビルドで C コーデック（LAME / libvorbis / libogg）のコンパイルに失敗する

**原因**: Xcode Command Line Tools の C コンパイラ（`cc` / `clang`）が未導入、またはライセンス未同意のため、同梱の `mp3lame-sys` / `vorbis_rs` ビルドスクリプトが失敗する。

**対処**:

```bash
# Command Line Tools 未導入の場合
xcode-select --install

# 既存 Xcode のライセンス未同意の場合
sudo xcodebuild -license

cargo build --release --locked
```

---

### `cargo xtask verify`（や pre-commit）が `cargo fmt --check` で失敗する

**原因**: Rust コードをエディターで直書きし、rustfmt にかけていない。

**対処**:

```bash
cargo fmt                                    # アプリ側を自動整形（--check なし）
cargo fmt --manifest-path xtask/Cargo.toml   # xtask 側
git diff                                     # 何が変わったか確認
```

VS Code なら rust-analyzer 拡張の `editor.formatOnSave` を有効化すると
手作業で忘れない。

---

## ローカル品質ゲート / Release

push 前は `.githooks/pre-push` の `cargo xtask verify`、
release 時は `cargo xtask release` が品質ゲートになる。

Release は通常の端末（管理者権限不要）で実行する。Node / pnpm / Python / PowerShell は不要。
`git`、`gh`（`gh auth login` 済み）、`cargo`、`cargo-deny`、`cargo-packager` が PATH にない場合は、長い build へ入る前に停止する。

### `cargo xtask verify` が `core.hooksPath` で止まる / pushでフックが動かない

**原因**: clone の `core.hooksPath` が未設定、または husky 時代の `.husky/_` のまま。
`.husky/_` が呼ぶ `.husky/pre-push` などはもう存在せず、git はフックを警告なしに何も実行しない。
`cargo xtask verify` はこの状態を検出して停止する。

**対処**:

```bash
cargo xtask install-hooks
git config --get core.hooksPath   # .githooks であること
cargo xtask verify
```

フックを回避した push は品質ゲートを失う。緊急時に使った場合は PR 本文へ理由と
代替検証ログを残す。

---

### `cargo xtask verify` が `stack-policy` で失敗する

**原因**: git 追跡ファイルに非 Rust スタック（`.ts`/`.tsx`/`.py`/`.ps1`/`package.json`/`pnpm-lock.yaml`、`site/` 外の `.js`/`.css`/`.html`、あるいは `.githooks/` 外のシェルスクリプト等）が含まれている。

**対処**: 本リポジトリは Rust-only 方針（例外は `.githooks/` の POSIX sh ラッパーと `site/` 配下の静的 GitHub Pages 資産 `.html`/`.css`/`.js` のみ）。
該当ファイルを `git rm` で追跡から外し、自動化ツールが必要なら `xtask/` に Rust で実装する。

---

### release が version/tag mismatch で停止する

**原因**: `Cargo.toml`（または `Cargo.lock`）と `vX.Y.Z` tag の版が一致していない。

**対処**: 版を揃えた release 準備 commit を main へ取り込み、
その commit へ `vX.Y.Z` tag を付けて push する。tag と同じ clean checkout を通常の端末で開き、次を先に実行する。

```bash
cargo xtask release --tag vX.Y.Z --validate-only
```

---

### `cargo xtask dist-build` または `cargo xtask bundle` が個人パス／PE 衛生監査で停止する

**症状**: `distribution binary hygiene audit failed`、`bundled legal resource failed personal-path audit`、または `generated NSIS installer failed personal-path audit` で停止する。

**原因**: 配布ビルド（`[profile.dist]`）の生成物または同梱文書に、ビルド機の個人パス（`USERPROFILE` / `CARGO_HOME` / `RUSTUP_HOME` / ワークスペース／`CARGO_TARGET_DIR`）、ユーザー名（公開識別子 `nayuengin` を除く）、ホスト名、動的 MSVC CRT 依存、またはディレクトリ付き PDB パスが検出された。

**対処**:

```bash
cargo xtask audit-paths --check-pe <exe-path>                    # 自社 EXE の詳細監査
cargo xtask audit-paths --allow-third-party-users <extracted-dir> # 展開済みバンドル全体の監査
```

通常は `cargo xtask dist-build` / `cargo xtask bundle` 経由でビルドすれば自動的に `--remap-path-prefix`・`/PDBALTPATH:%_PDB%`・`+crt-static` が適用される。もし新規クレートや `build.rs` が独自環境変数経由のパスを埋め込んだ場合は、[`xtask/src/dist_build.rs`](../xtask/src/dist_build.rs) のリマップ対象と監査結果を確認する。

---

### installer smoke で release が停止する

`installer-smoke-logs/nsis-smoke.log` を確認する。
`cargo xtask installer-smoke` は NSIS の silent install、GUI と MCP サーバーの 2 バイナリ同梱、`legal/` 7 文書の同梱、両バイナリの embedded PE version、MCP バイナリの `--version` および stdio `initialize` ハンドシェイク、GUI の 6 秒起動生存、uninstall 後の directory / registry 消去を
すべて確認し、1 つでも失敗すれば asset upload 前に停止する。原因を直して同じ tag から
release を再実行する。既存インストールがある場合は上書きせず停止するため、利用中の
環境を先に手動でアンインストールする。検証途中の失敗でも best-effort で
uninstall し、cleanup にも失敗した場合は元の失敗と cleanup 失敗の両方を報告する。

---

### `cargo xtask verify` が `docs-sync` または `third-party-notices` で失敗する

**原因**: コード・`Cargo.toml`・`Cargo.lock` の変更に対し、対応する利用者向け文書（`README.md` / `README.en.md` / `CHANGELOG.md` / `docs/MCP_REFERENCE.md` / `docs/WAV_PRESERVATION.md` / `docs/WINDOWS_RELINK.md` / `CONTRIBUTING.md` / `AGENTS.md` / `THIRD_PARTY_NOTICES.md` / 存在時は `site/`）または GitHub ラベル設定が未同期。

**対処**:

```bash
cargo xtask docs-sync       # ずれのある項目を一覧表示
cargo xtask notices         # THIRD_PARTY_NOTICES.md を Cargo.lock から決定論的に再生成
cargo xtask doc-facts       # 正本コード・manifest から抽出した JSON ファクトを確認
cargo xtask verify          # 全 11 ゲートを再実行
```

---

### Renovate PR のローカル検証が失敗する

**原因の候補**:

1. **依存関係のバージョンアップで breaking change** — 更新内容を
   手動で確認し、必要ならコードを追随
2. **`third-party-notices` ゲートの不一致** — 静的リンクされる Windows 実行時クレートが更新された場合、
   `THIRD_PARTY_NOTICES.md` の再生成が必要
3. **`cargo fmt` の新ルール** — Rust 依存を更新した時に fmt 出力が
   変わることがある。`cargo fmt`（`xtask/` 側なら `cargo fmt --manifest-path xtask/Cargo.toml`）を実行して差分を取り込む
4. **egui の更新** — eframe / egui / egui_kittest は `=` で固定している。Renovate の `egui / eframe stack` グループ PR で 3 つ同時に上げ、UI テストと実ウィンドウの見た目を確かめる
5. **LGPL クレート・xtask MSRV 制約** — `mp3lame-encoder` / `mp3lame-sys`（LGPL 再リンクキット・`docs/WINDOWS_RELINK.md` 連動）および `xtask/Cargo.toml` の `zip`（MSRV 1.88 維持のため `<9.8` 固定）は自動マージ対象外

Renovate PR はローカルに checkout して `cargo xtask notices`（実行時依存変更時）と `cargo xtask verify` を走らせ、必要なら移行修正や `THIRD_PARTY_NOTICES.md` 更新を同じ PR へ追加してからマージする。

---

## Git / リポジトリ運用

### git hook が commit 時に動かない

**原因**: この clone で `cargo xtask install-hooks` を実行していない。

**対処**:

```bash
cargo xtask install-hooks
git config --get core.hooksPath   # .githooks が返れば OK
ls .githooks                      # pre-commit / commit-msg / pre-push が並んでいれば OK
```

---

### コミットが commit-msg hook で reject される

**原因**: Conventional Commits 違反（`cargo xtask commit-msg` が検査）。
違反は1行ずつ表示される。

**対処**: メッセージ冒頭を `feat:`, `fix:`, `docs:`, `chore:`, `ci:`,
`refactor:`, `perf:`, `test:`, `build:`, `style:`, `revert:` のいずれかに
する。scope は optional: `feat(audio): ...`。ヘッダーと本文は1行100文字以内
（URL を含む行は除く）、subject は `.` で終えず、本文の前に空行を置く。

BREAKING CHANGE は:

```
feat!: write OGG output at 44.1 kHz

BREAKING CHANGE: 48 kHz の OGG を前提にしていた利用者は設定の見直しが必要。
```

---

### `git push` で pre-push hook（`cargo xtask verify`）が失敗する

`.githooks/pre-push`はローカルの品質ゲートとして`cargo xtask verify`を実行しているため、
削除せず、表示された最初の失敗（`gate ... failed`の行がゲート名）をローカルで修正する。
hook自体が起動できない場合は`core.hooksPath`を確認する:

```bash
cargo xtask install-hooks
git config --get core.hooksPath  # .githooks
cargo xtask verify
```

---

## 実行時 / UI

### 起動すると「画面を表示できませんでした」のダイアログが出て終了する

**原因**: 画面は OpenGL 2.0 以上で描く（eframe の glow 描画）。GPU のない仮想マシン、
一部のリモートデスクトップ、古いグラフィックスドライバーでは OpenGL の初期化に失敗する。
ダイアログの「詳細」に eframe のエラーが出る。

**対処**: グラフィックスドライバーを更新する。仮想マシンでは 3D アクセラレーションを有効にする。

---

### UI テスト（`cargo test`）が missing glyph で panic する

**原因**: アプリはフォントを同梱せず、Windows では `%WINDIR%\Fonts` の Segoe UI と Yu Gothic UI（なければ Meiryo UI）、macOS では `/System/Library/Fonts` のシステムフォントを実行時に読む。egui_kittest は描けない文字があると panic するので、これらのフォントがない環境ではテストが落ちる。

**対処**: 日本語の標準フォントがある Windows または macOS で実行する。新しい記号を画面に足してこの panic が出た場合は、システムフォントにない文字を使っている。

---

## 追記テンプレ

新しいハマりどころを踏んだら以下の構造で追記する（フェンスは半角バッククォート 3 つ）。

- **見出し**: `### 症状を 1 行で`
- **症状**: 実際のエラーメッセージを fenced code block で貼る
- **原因**: 根本原因の 1〜3 行説明
- **対処**: 実行すべきコマンドを `bash` の fenced code block で

並びは時系列ではなく **カテゴリ順**（ビルド / CI / Git / 実行時 など）。
読む人が「自分が今いる状況」を探しやすいことを優先。
