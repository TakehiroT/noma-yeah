# Icons

NomaYeah（のまいぇい）の中核機能「音の前後の無音をそろえる」を、四隅を面取りし上下に深い透過切り欠き（キャニオン）を持つ CNC キャリパー型の非タイルシルエットと、左右のクランプ嘴に挟まれて前後の無音区間がフラットに整えられた連続対称波形（「Trim Gate」）で表したアプリアイコンです。

正本ベクターは次の 3 本の SVG です（全サイズでノンアウトライン造形・上方向統一サテン光源・3 段階輝度階層を統一）。

- **32〜1024 px 用（Master）**: `source.svg`（`viewBox="0 0 1024 1024"`、`x=64..960, y=64..960` グリッド整列。`source.png` は同 SVG から直接描画した 1024×1024 RGBA PNG、`128x128.png` は同 SVG から直接描画した 128×128 RGBA PNG）
- **24 px 専用（Small-24）**: `source-24.svg`（`viewBox="0 0 24 24"`、150% DPI のタスクバー・タイトルバー向けに外縁 `x=1..23, y=1..23`・3 px 45° CNC 面取り・整数キャニオン斜辺 `(6,1)→(5,5)`［端数 `α=1` 画素 0］・14 px オーシャンティール本体 `y=5..19`・上下サテンリム `y=5 / 18` を整列し、無傷の保護行 `y=6 / 17` の内側へ滑らかな非対称双峰波形［`y=7.28..16.72`］と連続シアン無音レールを封入した版。硬質矩形による `|▪` 破綻・白背景突き抜け・滲みを防止）
- **16 px 専用（Small-16）**: `source-small.svg`（`viewBox="0 0 16 16"`、16×16 整数グリッドへ外縁 `x=1..15, y=1..15`・45° CNC 面取り・内壁 `x=3 / 13`・コア `y=4..12` を整列し、暗背景で顎とコアを分断する暗い縦溝を廃してサテン上下リム［`y=4` `5.29:1`・`y=11` `4.15:1` 対 `#111C30`］＋統一オーシャンティール本体で一体性を確保。中央は波形の細部を省いた専用形として、落ち着いたシアン水平レール上に `2×4 px` の明瞭な縦音圧パルス頂点を据え、暗背景 `#1C1C1C`・墨 UI `#111C30` での 3 分解と `+`／`-` 誤認を抑止）

アプリおよびインストーラーが直接使うのは次の 2 つです。

- `icon.ico`: `build.rs` が `nomayeah.exe` / `nomayeah-mcp.exe` へ埋め込み、`Cargo.toml`（`cargo-packager` / NSIS）がインストーラー・アンインストーラー・ショートカットアイコンに使用し、アプリ内ヘッダーも表示倍率に応じたネイティブサイズ（32 / 48 / 64 / 128 px）を直接参照します（256 / 128 px は PNG、64 / 48 / 32 / 24 / 16 px は 32-bit BGRA BMP DIB + 1-bpp AND マスクの 7 サイズ収録。32〜256 px は `source.svg`、24 px は `source-24.svg`、16 px は `source-small.svg` から各サイズを直接描画）
- `128x128.png`: egui ウィンドウアイコン（`NativeOptions::with_icon`）および高倍率ヘッダー用画像（`source.svg` から 128×128 px で直接描画し、`icon.ico` の 128×128 エントリとバイト一致）

元画像を変えたときは、`source.svg` / `source-24.svg` / `source-small.svg` から `source.png` / `128x128.png` と 7 サイズ収録の `icon.ico` を再生成してコミットします（リリース前の `assert_windows_icons` 検査および Matrix v2.0 Tier 2 の `B11` アイコン検査で整合と視認性を確認します）。

デザインコンセプト:

> Non-tile "Trim Gate" CNC-chamfered symmetric caliper silhouette with opposing satin anodized coral-vermilion clamp jaws (`#FF8438` to `#FA681F` to `#F35B18` at 32–1024 px; `#FF8436` to `#F9651C` to `#EE5311` at 16–24 px) interlocking around a unified dark-background-resilient ocean-teal studio core (`#1B7698` to `#146789` to `#125F80` at 32–1024 px; `#166D8E` to `#136283` to `#125D7D`/`#146687` with calibrated satin top/bottom chamfer rims `#269CB7`–`#28A0BB` / `#2088A4`–`#228DA9` at 16–24 px for ≥ 5.2:1 top and ≥ 4.1:1 bottom edge separation on `#1C1C1C` and `#111C30`, and > 3.0:1 on `#FFFFFF`). At 32–1024 px the core frames a continuous sculpted mirrored twin-crest ice-mint acoustic waveform (`#F2FFFD` to `#DCFFF9` to `#CCFBFF`) emerging from flat clamped silence rails (`#44D6EA` to `#58E2F4`). At 24 px, 3 px 45° CNC chamfers and integer canyon vertices `(6,1)→(5,5)` (zero stray `α=1` pixels) frame a 14 px solid ocean-teal housing with unblemished guard rows (`y=6`, `y=17`) isolating a sculpted asymmetric twin-crest Bézier waveform on continuous clamped cyan silence rails. At 16 px (dedicated small-size form per Verification Plan v2.1), seamless jaw-to-core junctions with satin top/bottom bevel rims eliminate `#1C1C1C` / `#111C30` fragmentation, framing a razor-sharp pixel-snapped `2×4 px` luminous vertical acoustic pulse crest (`#D4FDFB`/`#FAFFFE`) centered on a calmer saturated cyan silence axis (`#38C4DE`/`#4ED8EE`) for bleed-free legibility across dark/light Windows taskbars, Ink/Paper UI themes, CVD (P/D/T), and grayscale.
