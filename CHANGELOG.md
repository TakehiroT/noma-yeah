# Changelog

All notable changes to NomaYeah are documented in this file.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- **macOS source build & local execution support** (Issue #15):
  - Added runtime macOS system font loading (`/System/Library/Fonts`: Helvetica Neue / Helvetica and Hiragino Sans, no bundled fonts) so `cargo build` / `cargo run` / `cargo test` work natively on macOS.
  - Accepted macOS standard system root symlinks (`/var` -> `/private/var`, `/tmp` -> `/private/tmp`, `/etc` -> `/private/etc`) after strict target verification in directory validation (`PathGuard`, `plan_outputs`, `write_noclobber`), while continuing to reject all user-created symlinks.
  - Added `aarch64-apple-darwin` to `deny.toml` `[graph].targets` and documented macOS prerequisites, binary paths (`target/release/nomayeah` / `nomayeah-mcp`), XDG fallback data paths, and security boundaries across README, docs, and site pages. Official prebuilt binary releases (NSIS installer and LGPL relink kit) remain Windows 10 (22H2+) / Windows 11 (x64).
  - Thank you to [@TakehiroT](https://github.com/TakehiroT), who contributed this macOS support (#15, #17).

## [1.4.2] - 2026-12-07

### Changed

- Updated the egui / eframe UI stack to 0.38.0 (from 0.37.0) and adapted the code to the new API, with no intended visual changes.
- Updated base64 to 0.23 and refreshed the remaining Cargo dependencies to their latest compatible versions.

### Fixed

- Fixed a nondeterministic failure in the UI matrix test suite (history-load convergence check) that intermittently blocked CI.

## [1.4.1] - 2026-12-06

First open-source release of **NomaYeah** (`nayuengin/noma-yeah`), continuing from internal development under the new product name.

### Added

- **WAV silence normalization & 4-format batch conversion**:
  - Lossless WAV silence trimming/padding (8 / 16 / 24 / 32-bit integer PCM, 32 / 64-bit IEEE float, WAVE_FORMAT_EXTENSIBLE) with byte-exact preservation of non-`data` RIFF chunks (`bext`, `iXML`, `cue `, `smpl`, `LIST`, `id3 `, vendor chunks) and optional cosine² auto fade-out.
  - Multi-format batch export to **WAV**, **MP3** (LAME CBR/VBR, ID3v2.4 UTF-8 default or ID3v2.3 UTF-16), **OGG Vorbis** (libvorbis/aoTuV q0–q10, optional mono downmix, tag-free by default for minimal size), and **FLAC** (pure-Rust `flacenc`, lossless 8 / 16 / 24-bit integer PCM up to 96 kHz / 8 ch).
  - Non-destructive no-clobber output (same folder as input by default, or user-chosen output folder; `.nomayeah` filename suffix enabled by default and toggleable).
  - Structural **C2PA provenance stripping by default** across WAV / MP3 / OGG / FLAC and embedded/pasted cover artwork (PNG `caBX`, JPEG APP11 JUMBF, WebP `C2PA`, ID3 `GEOB`), with opt-out preserve controls in both GUI and MCP.
- **Direct metadata & cover artwork editing workspace**:
  - Edit 19 standard fields, extended tags, and multiple cover artwork slots across WAV / MP3 / OGG / FLAC, with 3-state multi-selection, cover art drag-and-drop / `Ctrl+V` paste / one-click optimization / extraction, format template transforms, auto-numbering, bounded regex search & replace, and WAV `id3 ` ⇔ `LIST/INFO` sync.
  - 7-layer edit safety: symlink/NTFS reparse-point rejection, non-destructive staging, mandatory pre-save Diff confirmation (explicitly displaying C2PA removals), `FileRevision` optimistic locking, same-folder temporary write with post-write self-verification, safe Rust atomic persist, and persistent disk Undo journal (restoring tags, artwork, and filenames) plus optional `.bak` backup.
- **Real-time GUI preview playback & A/B comparison**:
  - Zero-temp-file virtual timeline preview of WAV silence normalization and auto fade-out, completed-output 4-format A/B listening, and Tag Edit playback via dedicated-thread WASAPI (`cpal`) and `symphonia` (MP3 / OGG / FLAC).
- **Local MCP stdio server (`nomayeah-mcp.exe`)**:
  - 18 `nomayeah_*` tools, 3 JSON resources (`nomayeah://capabilities`, `nomayeah://presets`, `nomayeah://history`), and 3 workflow prompts (`tag_album_folder`, `prepare_release_bundle`, `prepare_lightweight_ogg`).
  - Fail-closed allowlist root isolation (`--allow-dir` / `NOMAYEAH_ALLOWED_DIRS` / `--accept-client-roots`), `--read-only` double defense, and default `dry_run: true` two-phase `plan_id` commit.
- **Open-source documentation & licensing kit**:
  - Bilingual Japanese (`README.md`) and English (`README.en.md`) documentation, standalone MCP reference (`docs/MCP_REFERENCE.md`), WAV preservation contract (`docs/WAV_PRESERVATION.md`), updated MSRV (`1.95` for app, `1.88` for `xtask`), GitHub Private Vulnerability Reporting policy (`SECURITY.md`), Code of Conduct contact (`CODE_OF_CONDUCT.md`), and audited `THIRD_PARTY_NOTICES.md`.

### Known Limitations

- **Windows x64 only**: Supports Windows 10 (22H2+) and Windows 11 with an OpenGL 2.0+ graphics driver and standard Windows UI fonts (`Segoe UI`, `Yu Gothic UI` / `Meiryo UI`). Non-Windows platforms are outside support scope.
- **RIFF32 limit**: RF64 / BW64 / Wave64 WAV files (> 4 GiB) are not supported and are explicitly rejected rather than truncated.
- **FLAC bit depth**: 32-bit integer PCM and 32/64-bit IEEE float WAV inputs are explicitly rejected for FLAC export to avoid silent quantization; dither to 24-bit first if lossless FLAC is needed.
- **C2PA frame scope**: ID3v2.2 tags, tag-wide unsynchronisation, extended headers, and compressed/encrypted ID3 frames are left untouched by the C2PA stripper.
- **Prebuilt installer availability**: Public Windows NSIS installers (`NomaYeah_1.4.1_x64-setup.exe`) and matching LGPL relink kits will be published on GitHub Releases after the release build and verification steps complete; until then, build from source.
