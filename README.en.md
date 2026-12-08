<p align="center">
  <img src="./assets/icons/source.svg" width="96" height="96" alt="NomaYeah icon" />
</p>

<h1 align="center">NomaYeah</h1>

<p align="center">
  <a href="./CHANGELOG.md"><img src="https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Fnayuengin%2FNomaYeah%2Fmain%2FCargo.toml&amp;query=%24.package.version&amp;prefix=v&amp;label=Version&amp;color=F35B18&amp;style=flat-square&amp;labelColor=111C30" alt="Current version, read from Cargo.toml" /></a>
  <a href="https://github.com/nayuengin/noma-yeah/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/nayuengin/noma-yeah/ci.yml?branch=main&amp;label=CI&amp;style=flat-square&amp;labelColor=111C30" alt="CI status" /></a>
  <a href="./Cargo.toml"><img src="https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Fnayuengin%2FNomaYeah%2Fmain%2FCargo.toml&amp;query=%24.package%5B%27rust-version%27%5D&amp;suffix=%2B&amp;label=Rust&amp;color=F35B18&amp;style=flat-square&amp;labelColor=111C30" alt="Minimum supported Rust version, read from Cargo.toml" /></a>
  <a href="./docs/MCP_REFERENCE.md"><img src="https://img.shields.io/badge/dynamic/json?url=https%3A%2F%2Fraw.githubusercontent.com%2Fnayuengin%2FNomaYeah%2Fmain%2Fsite%2Ffacts.json&amp;query=%24.mcp.total_tools&amp;suffix=%20tools&amp;label=MCP&amp;color=F35B18&amp;style=flat-square&amp;labelColor=111C30" alt="MCP tool count, read from site/facts.json" /></a>
  <img src="https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011%20(x64)-58E2F4?style=flat-square&amp;labelColor=111C30" alt="Platform: Windows 10 / 11 (x64)" />
  <a href="./LICENSE"><img src="https://img.shields.io/badge/License-MIT-58E2F4?style=flat-square&amp;labelColor=111C30" alt="License: MIT" /></a>
</p>

<p align="center">
  <a href="./README.md">日本語</a> | <a href="./README.en.md">English</a>
</p>

<p align="center">
  <a href="#quickstart-your-first-conversion">Quickstart</a>
  &nbsp;&middot;&nbsp;
  <a href="#downloads--releases">Downloads</a>
  &nbsp;&middot;&nbsp;
  <a href="#key-features">Features</a>
  &nbsp;&middot;&nbsp;
  <a href="#local-mcp-server-nomayeah-mcpexe">MCP Server</a>
  &nbsp;&middot;&nbsp;
  <a href="#building-from-source">Build</a>
  &nbsp;&middot;&nbsp;
  <a href="#documentation">Documentation</a>
  &nbsp;&middot;&nbsp;
  <a href="#license--third-party-notices">License</a>
</p>

<p align="center">
  <img src="./site/assets/og-image.png" width="100%" alt="NomaYeah — Lossless WAV silence normalizer, 4-format batch exporter, tag editor, and local MCP server for Windows" />
</p>

**NomaYeah** is a native Windows desktop application for lossless WAV silence normalization, 4-format batch conversion (WAV / MP3 / OGG Vorbis / FLAC), direct multi-format metadata & cover artwork editing, and local AI-agent integration via MCP (`nomayeah-mcp.exe`).

> [!NOTE]
> **Desktop GUI language**: The desktop GUI (`nomayeah.exe`) is currently available in **Japanese only** (screenshots in this README show the Japanese interface). The bundled local MCP server (`nomayeah-mcp.exe`) uses English tool schemas and descriptions.

> [!IMPORTANT]
> **How NomaYeah handles your files & C2PA metadata (read first)**
>
> - **C2PA stripping is ON by default**: Both conversion output and direct metadata editing structurally strip C2PA provenance stores (WAV RIFF `C2PA`, ID3 `GEOB` / `APIC`, OGG `METADATA_BLOCK_PICTURE`, FLAC `PICTURE` / leading ID3v2, and pasted PNG `caBX` / JPEG APP11 JUMBF / WebP `C2PA`).
>   - **To preserve C2PA**: In **Convert**, open **Advanced settings** and enable **Keep C2PA** (`keep_c2pa: true` in MCP). In **Tag Edit**, every C2PA removal is listed explicitly on the mandatory pre-save Diff screen, where you can toggle it off (`strip_c2pa: false` in MCP).
>   - **Exceptions**: The standalone Rust library function `audio::normalize_file` leaves all non-`data` chunks intact; ID3v2.2, tag-wide unsynchronisation, extended headers, and compressed/encrypted ID3 frames are left untouched rather than guessed at.
> - **Conversion never alters original WAV files**: Output files are written to the same folder as each input by default, or to a custom output folder selected in Convert settings / confirmation view. Existing files are never overwritten (collisions receive a numbered suffix such as `song (2).wav`). The default `.nomayeah` filename suffix can be toggled off.
> - **Direct Tag Edit modifies existing files only after Diff confirmation**: Editing WAV / MP3 / OGG / FLAC files in place always passes through a mandatory pre-save Diff screen, `FileRevision` optimistic locking, same-folder temporary file writes with post-write self-verification, atomic persist, and a persistent disk Undo journal (plus optional `.bak` backup).

## Supported Environment

| Item | Requirement |
| --- | --- |
| **OS** | Windows 10 (22H2 or later) / Windows 11 (x64) (official support & prebuilt binaries); macOS (source build & local execution) |
| **Graphics (GUI)** | OpenGL 2.0 or higher graphics driver (if unavailable, `nomayeah.exe` shows a native error dialog on launch) |
| **Fonts (GUI)** | Standard Windows UI fonts (`Segoe UI` and `Yu Gothic UI`, falling back to `Meiryo UI`), or macOS system fonts from `/System/Library/Fonts` when built from source (fonts are loaded at runtime rather than bundled) |
| **UI Language (GUI)** | Japanese only (`nomayeah-mcp.exe` tool schemas and descriptions are in English) |

Official support and prebuilt binary releases (Windows NSIS installer and LGPL relink kit) remain **Windows 10 (22H2+) / Windows 11 (x64)**. **macOS source builds and local execution (`cargo build` / `cargo run` / `cargo test`)** are also supported.

## Quickstart: Your First Conversion

1. Launch **NomaYeah** (`nomayeah.exe`).
2. Drag and drop one or more `.wav` files into the **Convert** workspace (or click **Add files**).
3. Choose a preset (or adjust leading/trailing silence — default `500 ms` head / `1000 ms` tail) and check one or more output formats (**WAV**, **MP3**, **OGG**, **FLAC**). Optionally click a track's play button (`Ctrl+Space` or `P`) to preview before/after silence (`B`).
4. Click **Start Conversion** (or **Review output…** to inspect planned paths and tag diffs first). New `.nomayeah.*` files are written without modifying your source WAVs.

<p align="center">
  <img src="./site/assets/img/added-ink.webp" width="100%" alt="NomaYeah Convert screen (Japanese UI): silence settings and 4 output formats on the left, 12 queued tracks on the right." />
  <br />
  <sub>Convert workspace (Japanese UI). Set silence durations and output formats on the left, and audition each track on the right.</sub>
</p>

## Downloads & Releases

- **Current version**: `v1.4.2` (see [`CHANGELOG.md`](./CHANGELOG.md))
- Prebuilt Windows NSIS installers (`NomaYeah_<version>_x64-setup.exe`, bundling both `nomayeah.exe` and `nomayeah-mcp.exe` plus `legal/` notices) and the matching LGPL relink kit (`v<version>-lgpl-relink-kit.zip`) will be published on the [GitHub Releases](https://github.com/nayuengin/noma-yeah/releases) page once binary distribution begins.
- Until prebuilt installers are published on Releases, build NomaYeah from source using the steps below.

## Key Features

### Lossless WAV silence normalization

- Without fade-out, retained PCM/float samples are copied byte-for-byte with no resampling, bit-depth conversion, or re-encoding (8 / 16 / 24 / 32-bit integer PCM, 32 / 64-bit IEEE float, WAVE_FORMAT_EXTENSIBLE).
- Non-`data` RIFF chunks (`bext`, `iXML`, `cue `, `smpl`, `LIST`, `id3 `, vendor chunks) are preserved byte-for-byte when tags are untouched (aside from default C2PA stripping). When tags are edited, only `id3 ` and (if synced) `LIST/INFO` are updated; every other chunk, ordering, and odd-length `0x00` pad byte remains untouched. See [`docs/WAV_PRESERVATION.md`](./docs/WAV_PRESERVATION.md).

### 4-format batch export (WAV / MP3 / OGG Vorbis / FLAC)

- **FLAC**: Pure-Rust `flacenc` lossless compression for 8 / 16 / 24-bit integer PCM (up to 96 kHz, 8 ch). 32-bit WAV inputs are explicitly rejected rather than silently quantized.
- **MP3**: LAME (`libmp3lame`) CBR / VBR output, ID3v2.4 (UTF-8) default with optional ID3v2.3 (UTF-16). Inputs above 48 kHz are resampled via `rubato`.
- **OGG Vorbis**: libvorbis (aoTuV/Lancer) q0–q10 with optional mono downmix. Metadata embedding defaults to `None` to keep files small (`TextOnly` and `Full` are available in Advanced settings).

### Real-time GUI preview playback & A/B comparison

- Streamed virtual timeline preview of WAV silence trim/pad and cosine² fade-out without writing temporary files, plus completed-output 4-format A/B comparison and Tag Edit playback via WASAPI (`cpal`) and `symphonia`.

### Direct metadata & cover artwork editing workspace

- Draft-edit 19 standard fields, extended tags, and multiple cover artwork slots across WAV / MP3 / OGG / FLAC with 3-state multi-selection.
- Drag-and-drop and `Ctrl+V` cover art paste, one-click artwork optimization (resize / JPEG / C2PA strip with size-reduction preview), and artwork extraction.
- Format template transforms (filename ⇔ tag, tag → tag, tracklist → tag) with live preview, auto-numbering (`Ctrl+K`), bounded regex search/replace, text cleanup, and WAV `id3 ` ⇔ `LIST/INFO` sync.
- Mandatory pre-save Diff preview, `FileRevision` optimistic lock, post-write self-verification, atomic replacement, in-memory Undo/Redo, and **persistent batch disk Undo** (reverting tags, artwork, and renames) plus optional `.bak` backup.

<p align="center">
  <img src="./site/assets/img/saveconfirm-ink.webp" width="100%" alt="Pre-save Diff confirmation screen (Japanese UI) displaying 4 file edits and 1 planned C2PA removal." />
  <br />
  <sub>Pre-save confirmation screen (Japanese UI). Review diffs and warnings before writing.</sub>
</p>

### Native Rust architecture with bundled C audio codecs

- The GUI (`egui` / `eframe 0.38`, OpenGL `glow`, no WebView2), RIFF engine, FLAC encoder, Symphonia decoder, WASAPI playback, metadata engine, MCP server (`rmcp`), and `cargo xtask` tooling are implemented in **Rust**.
- MP3 encoding statically links bundled **LAME 3.100 (`libmp3lame`)** C sources via `mp3lame-sys`, and OGG Vorbis encoding statically links bundled **libvorbis (aoTuV/Lancer) + libogg** C sources via `vorbis_rs`. Building on Windows requires MSVC Build Tools and the Windows SDK.

## Local MCP Server (`nomayeah-mcp.exe`)

The NSIS installer places `nomayeah-mcp.exe` next to `nomayeah.exe` (default `%LOCALAPPDATA%\NomaYeah\nomayeah-mcp.exe`).

> [!WARNING]
> **Fail-Closed security**: If no allowed directory is configured (`--allow-dir`, `NOMAYEAH_ALLOWED_DIRS`, or `--accept-client-roots`), all file operations — including reads — are refused.

### Client configuration example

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

### Capabilities (18 tools, 3 resources, 3 prompts)

| Group | Tools / identifiers |
| --- | --- |
| **Discovery & read (3 tools)** | `nomayeah_list_files` (search/filter/paginate WAV/MP3/OGG/FLAC), `nomayeah_read_metadata` (batch tags, audio info, C2PA & WAV sync diagnostics, `FileRevision`), `nomayeah_inspect_artwork` (slots + optional JPEG thumbnails). |
| **Direct tag editing, transforms & renaming (3 tools)** | `nomayeah_edit_metadata`, `nomayeah_transform_tags` (filename/tag/tracklist transforms, auto-number, regex replace, case/whitespace/width cleanup, WAV sync, C2PA/ID3v1 strip), `nomayeah_rename_from_tags`. |
| **Cover artwork operations (4 tools)** | `nomayeah_set_artwork`, `nomayeah_remove_artwork`, `nomayeah_optimize_artwork`, `nomayeah_extract_artwork`. |
| **WAV silence normalization & conversion (2 tools)** | `nomayeah_plan_convert`, `nomayeah_convert_audio` (non-destructive, no-clobber WAV/MP3/OGG/FLAC export with integrated tag/artwork patches). |
| **Plan commit, history, undo & presets (6 tools)** | `nomayeah_apply_plan` (one-time `plan_id` two-phase commit), `nomayeah_list_history`, `nomayeah_undo_batch`, `nomayeah_list_presets`, `nomayeah_save_preset`, `nomayeah_delete_preset`. |
| **Resources (3)** | `nomayeah://capabilities`, `nomayeah://presets`, `nomayeah://history`. |
| **Prompts (3)** | `tag_album_folder`, `prepare_release_bundle`, `prepare_lightweight_ogg`. |

GUI-only interactive operations — live speaker preview playback / A/B listening and revealing files in Windows Explorer — are intentionally outside MCP scope.

For CLI flags (`--allow-dir`, `--accept-client-roots`, `--read-only`, `--plan-ttl-secs`), schemas, template syntax, and structured error codes, see [`docs/MCP_REFERENCE.md`](./docs/MCP_REFERENCE.md).

## Persistent Data Locations

| Data | Default path | Notes |
| --- | --- | --- |
| Presets (shared by GUI & MCP) | `%APPDATA%\nayuengin\NomaYeah\presets.json` | Override root via `NOMAYEAH_DATA_DIR` |
| UI display & playback preferences | `%APPDATA%\nayuengin\NomaYeah\ui_prefs.json` | Override root via `NOMAYEAH_DATA_DIR` |
| Direct-edit Undo journal | `%LOCALAPPDATA%\nayuengin\NomaYeah\undo\` | Override root via `NOMAYEAH_DATA_DIR` (GC limit: 20 batches / 500 MiB) |

On macOS / Unix (source builds), NomaYeah uses XDG fallback paths: `$XDG_CONFIG_HOME/nayuengin/NomaYeah/` (default `~/.config/nayuengin/NomaYeah/`) for `presets.json` and `ui_prefs.json`, and `$XDG_DATA_HOME/nayuengin/NomaYeah/undo/` (default `~/.local/share/nayuengin/NomaYeah/undo/`) for the Undo journal — all overridable via `NOMAYEAH_DATA_DIR`.

## Building from Source

### Prerequisites

- **OS**: Windows 10 (22H2+) / Windows 11 (x64) (official support & prebuilt releases), or macOS (source build & local execution)
- **Rust**: **1.95 or later** stable (`x86_64-pc-windows-msvc` / macOS) — install via `rustup default stable` (note: the standalone dev tooling crate `xtask/` requires Rust 1.88+)
- **Visual Studio Build Tools 2022 (Windows)**: C++ workload and Windows SDK (MSVC compiles bundled C codecs and `build.rs` invokes `rc.exe` to embed icons and version resources)
- **Xcode Command Line Tools (macOS)**: `xcode-select --install` (C compiler required for bundled LAME / libvorbis / libogg codecs)
- **`cargo-deny`**: `cargo install --locked cargo-deny` (required for `cargo xtask verify`)
- **`cargo-packager`**: `cargo install --locked cargo-packager` (only needed to build the NSIS installer via `cargo xtask bundle`)

### Commands

```bash
git clone https://github.com/nayuengin/noma-yeah.git
cd noma-yeah
cargo xtask install-hooks                          # Enable local git hooks (once per clone)
cargo build --release --locked                     # Local release build -> target/release/nomayeah(.exe) and nomayeah-mcp(.exe)
cargo run                                          # Run GUI (debug build)
cargo run --bin nomayeah-mcp -- --allow-dir <dir>  # Run local MCP stdio server
cargo xtask verify                                 # Run all 11 quality gates (Windows; see CONTRIBUTING.md for macOS local verification commands)
cargo xtask notices --check                        # Verify THIRD_PARTY_NOTICES.md matches Cargo.lock (omit --check to regenerate)
cargo xtask dist-build                             # Build pathless dist binaries (--profile dist) + host-path / static-CRT / bare-PDB audit
cargo xtask bundle                                 # Build pathless dist binaries + audit + package Windows NSIS installer (target/dist/bundle/nsis/)
cargo xtask audit-paths <path>...                  # Audit files or extracted bundle directories for host personal paths and PE hygiene
```

For optional mutation testing (`cargo-mutants`), see [`docs/MUTATION_TESTING.md`](./docs/MUTATION_TESTING.md).

### Release & LGPL Relink Kit

Each binary GitHub Release on `nayuengin/noma-yeah` uses the `v<version>` tag format (for example `v1.4.2`) and ships two assets: the Windows NSIS installer (`NomaYeah_<version>_x64-setup.exe`) and the matching LGPL relink kit (`v<version>-lgpl-relink-kit.zip`) built from the same tag. Published releases are retained without pruning so recipients of any distributed installer can always obtain its matching LGPL relink kit.

Maintainers can verify or publish a release from a clean, pushed `vX.Y.Z` tag via `cargo xtask release --tag vX.Y.Z` (`--validate-only` and `--no-upload` run preflight or local build/smoke without uploading) or the **Release** GitHub Actions workflow (triggered on `v[0-9]+.[0-9]+.[0-9]+` tag push or manual `workflow_dispatch` with optional `tag` when uniquely determined; an unconditional read-only `--no-upload` dry-run job gates the `publish` job, which alone holds `contents: write` under `environment: release`). Distribution builds run through `[profile.dist]` (`cargo xtask dist-build` / `cargo xtask bundle`) with dynamic `--remap-path-prefix` rules, `/PDBALTPATH:%_PDB%`, preserved `+crt-static`, and automated fail-closed personal-path and PE hygiene checks so build-machine paths are not embedded in shipped artifacts.

## Documentation

| File | Purpose |
| --- | --- |
| [`README.md`](./README.md) / [`README.en.md`](./README.en.md) | Overview, quickstart, MCP summary, build instructions (JA / EN) |
| [`docs/MCP_REFERENCE.md`](./docs/MCP_REFERENCE.md) | Complete CLI, security, and 18-tool reference for `nomayeah-mcp` |
| [`docs/WAV_PRESERVATION.md`](./docs/WAV_PRESERVATION.md) | WAV / RIFF byte-exact preservation contract and audio test requirements |
| [`CONTRIBUTING.md`](./CONTRIBUTING.md) | Contributor setup, labels, AI disclosure policy, Conventional Commits, PR rules |
| [`AGENTS.md`](./AGENTS.md) | AI maintainer charter, core invariants, documentation sync rules, governance boundaries |
| [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) | Architecture Decision Records (egui, RIFF, direct editing, MCP, playback) |
| [`docs/TROUBLESHOOTING.md`](./docs/TROUBLESHOOTING.md) | Known build, verification, and runtime issues |
| [`docs/WINDOWS_RELINK.md`](./docs/WINDOWS_RELINK.md) | Replacing and relinking `libmp3lame` on Windows |
| [`docs/MUTATION_TESTING.md`](./docs/MUTATION_TESTING.md) | Optional `cargo-mutants` setup and run history |
| [`THIRD_PARTY_NOTICES.md`](./THIRD_PARTY_NOTICES.md) | Third-party dependency, C codec, embedded notice, and NSIS installer license notices |
| [`SECURITY.md`](./SECURITY.md) | Vulnerability reporting (GitHub Private Vulnerability Reporting) and threat model |
| [`CODE_OF_CONDUCT.md`](./CODE_OF_CONDUCT.md) | Contributor Covenant v2.1 and confidential reporting contact |
| [`CHANGELOG.md`](./CHANGELOG.md) | Release history and known limitations |

## Contributors

NomaYeah is supported by its contributors. Thank you!

<a href="https://github.com/TakehiroT"><img src="https://github.com/TakehiroT.png" width="64" height="64" alt="TakehiroT" /></a>

- [@TakehiroT](https://github.com/TakehiroT) — macOS source build & local execution support (#15 / #17)
## License & Third-Party Notices

NomaYeah's own source code and original icon assets (`assets/icons/`) are licensed under the [MIT License](./LICENSE).

MP3 encoding statically links **LAME 3.100 / libmp3lame** (compiled encoder sources only — primarily `LGPL-2.0-or-later`, with `libmp3lame/gain_analysis.c`/`.h` under `LGPL-2.1-or-later`; optional `mpglib` decoder feature is not enabled or linked into binaries, though the unmodified upstream `lame-3.100/` archive is included in the relink kit) through **mp3lame-sys 0.1.11** and **mp3lame-encoder 0.2.5** (`LGPL-3.0-only`). Every binary release ships a matching `v<version>-lgpl-relink-kit.zip` with complete application source, LGPL crate and LAME sources, license texts, Windows relinking instructions, and a SHA-256 manifest.

Other notable components include **vorbis_rs** / **libvorbis (aoTuV)** / **libogg** (`BSD-3-Clause`), **flacenc** / **rmcp** / **cpal** (`Apache-2.0`), **Symphonia 0.6.1** (`MPL-2.0`, unmodified, GUI only), **libloading** (`ISC`), **foldhash** (`Zlib`), **dpi** (`Apache-2.0 AND MIT`, including `LICENSE-LIBM-MIT`), **ICU4X** (`Unicode-3.0`), embedded third-party notices (AccessKit Chromium `BSD-3-Clause`, `image` IJG `libjpeg` 9a attribution, W3C keyboard/cursor definitions, Khronos EGL/WGL registries, UCD 16/17 tables), and the **NSIS 3.09** installer runtime and `nsis_tauri_utils.dll` plugin (including its embedded TLS/crypto dependencies). Installed copies include the project license, third-party notices, GNU LGPL/GPL license texts (`GNU-LGPL-2.0.txt`, `GNU-LGPL-2.1.txt`, `GNU-LGPL-3.0.txt`, `GNU-GPL-3.0.txt`), and Windows relinking guide under `legal/`. See [`THIRD_PARTY_NOTICES.md`](./THIRD_PARTY_NOTICES.md) and [`docs/WINDOWS_RELINK.md`](./docs/WINDOWS_RELINK.md).
