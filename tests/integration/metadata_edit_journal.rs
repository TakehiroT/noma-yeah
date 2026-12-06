//! End-to-end integration tests for PR 2:
//! - Direct metadata editing across WAV / MP3 / OGG / FLAC
//! - WAV non-tag chunk byte-exact preservation & `data` SHA-256 invariance
//! - Explicit C2PA removal reporting & opt-out
//! - Optimistic locking (`StaleFile`), read-only, Windows file locking (`FileLocked`)
//! - `OnErrorPolicy::Continue` vs `Stop`
//! - Tag → Filename safe renaming (sanitization, collisions, reserved names, 240 UTF-16,
//!   Windows 2-stage case-only rename, intra-batch swap, combined edit+rename rollback)
//! - Persistent Undo journal (byte-exact WAV undo, multi-format artwork undo, blob dedup,
//!   external modification guard on undo)
//! - Full-file `.bak` backups and no-clobber artwork extraction.

use std::fs;
use std::path::Path;

use image::codecs::png::PngEncoder;
use image::{ImageEncoder, Rgba, RgbaImage};
use sha2::{Digest, Sha256};

use wav_silence_normalizer_lib::audio::mp3::{Mp3BitrateMode, Mp3CbrKbps};
use wav_silence_normalizer_lib::audio::riff::{Chunk, RiffFile};
use wav_silence_normalizer_lib::metadata::{
    apply_batch_edit, apply_rename_plan, extract_artwork, inspect_image_c2pa, plan_action_edit,
    plan_batch_edit, plan_rename_from_tags, read_metadata, BatchEditOptions, CaseMode, EditTarget,
    ExtractArtworkOptions, FieldPatch, FieldScope, FullBackupPolicy, ImageInput,
    MetadataWriteOptions, OnErrorPolicy, PicturePatch, RenameConflictPolicy, TagAction, TagField,
    TagPatch, UndoJournal, WavTagPolicy,
};
use wav_silence_normalizer_lib::pipeline::convert::{
    convert, ConvertJob, OggQuality, OutputFormat, OutputMetadataOptions,
};

// =========================================================================
// Pure-Rust synthetic audio & artwork fixture builders
// =========================================================================

fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn pcm16_stereo_fmt_payload(sample_rate: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(16);
    p.extend_from_slice(&1_u16.to_le_bytes());
    p.extend_from_slice(&2_u16.to_le_bytes());
    p.extend_from_slice(&sample_rate.to_le_bytes());
    p.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    p.extend_from_slice(&4_u16.to_le_bytes());
    p.extend_from_slice(&16_u16.to_le_bytes());
    p
}

fn pcm16_stereo_sine(sample_rate: u32, frames: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(frames * 4);
    for i in 0..frames {
        let s = ((i as f32 * 440.0 * std::f32::consts::TAU / sample_rate as f32).sin() * 8_000.0)
            as i16;
        data.extend_from_slice(&s.to_le_bytes());
        data.extend_from_slice(&s.to_le_bytes());
    }
    data
}

fn emit_wav(chunks: Vec<Chunk>) -> Vec<u8> {
    let total_payload: u64 = chunks.iter().map(Chunk::on_disk_size).sum();
    let riff_size = (4 + total_payload) as u32;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    for chunk in chunks {
        out.extend_from_slice(&chunk.id);
        out.extend_from_slice(&(chunk.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&chunk.payload);
        if chunk.has_pad_byte() {
            out.push(0);
        }
    }
    out
}

fn make_minimal_wav(extra_chunks: &[Chunk]) -> Vec<u8> {
    let sample_rate = 44_100_u32;
    let mut chunks = vec![Chunk {
        id: *b"fmt ",
        payload: pcm16_stereo_fmt_payload(sample_rate),
    }];
    chunks.extend(extra_chunks.iter().cloned());
    chunks.push(Chunk {
        id: *b"data",
        payload: pcm16_stereo_sine(sample_rate, 4_410),
    });
    emit_wav(chunks)
}

fn make_list_info_chunk(entries: &[(&[u8; 4], &str)]) -> Chunk {
    let mut payload = b"INFO".to_vec();
    for (fourcc, text) in entries {
        let mut raw = text.as_bytes().to_vec();
        raw.push(0);
        payload.extend_from_slice(*fourcc);
        payload.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        payload.extend_from_slice(&raw);
        if raw.len() % 2 == 1 {
            payload.push(0);
        }
    }
    Chunk {
        id: *b"LIST",
        payload,
    }
}

fn make_minimal_mp3() -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("src.wav");
    let mp3 = dir.path().join("out.mp3");
    fs::write(&wav, make_minimal_wav(&[])).unwrap();
    convert(&ConvertJob {
        input: wav,
        output: mp3.clone(),
        normalize: None,
        format: OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps128)),
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .expect("convert synthetic wav to mp3");
    fs::read(mp3).unwrap()
}

fn make_minimal_ogg() -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("src.wav");
    let ogg = dir.path().join("out.ogg");
    fs::write(&wav, make_minimal_wav(&[])).unwrap();
    convert(&ConvertJob {
        input: wav,
        output: ogg.clone(),
        normalize: None,
        format: OutputFormat::Ogg {
            quality: OggQuality::new(3).unwrap(),
            mono: false,
        },
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .expect("convert synthetic wav to ogg");
    fs::read(ogg).unwrap()
}

fn make_minimal_flac() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"fLaC");
    // STREAMINFO (block type 0, last-metadata-block flag = 0x80, length = 34)
    out.push(0x80);
    out.extend_from_slice(&[0x00, 0x00, 0x22]);
    let mut si = [0_u8; 34];
    si[0..2].copy_from_slice(&4096_u16.to_be_bytes());
    si[2..4].copy_from_slice(&4096_u16.to_be_bytes());
    let sr_ch_bps_ts: u64 = (44_100_u64 << 44) | (1_u64 << 41) | (15_u64 << 36) | 44_100_u64;
    si[10..18].copy_from_slice(&sr_ch_bps_ts.to_be_bytes());
    out.extend_from_slice(&si);
    // Minimal sync frame stub
    out.extend_from_slice(&[0xFF, 0xF8, 0x69, 0x0C, 0x00, 0x00, 0xBF, 0x03, 0x58, 0xFD]);
    out
}

fn make_png(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_pixel(w, h, Rgba(color));
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
        .expect("encode png");
    out
}

fn png_with_c2pa_cabx(png: &[u8]) -> Vec<u8> {
    // Insert a synthetic `caBX` chunk right before `IEND` (12 bytes at end of PNG).
    let payload = b"c2pa-manifest-store-payload";
    let mut out = Vec::with_capacity(png.len() + 12 + payload.len());
    let split = png.len() - 12;
    out.extend_from_slice(&png[..split]);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(b"caBX");
    out.extend_from_slice(payload);
    out.extend_from_slice(&0_u32.to_be_bytes()); // CRC placeholder (not validated by structural detector)
    out.extend_from_slice(&png[split..]);
    out
}

fn dir_entry_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// =========================================================================
// Integration tests
// =========================================================================

#[test]
fn wav_direct_edit_preserves_non_tag_chunks_data_sha256_and_undoes_byte_exact() {
    let dir = tempfile::tempdir().unwrap();
    let wav_path = dir.path().join("master.wav");
    let journal = UndoJournal::open(dir.path().join("undo")).unwrap();

    let bext_payload = vec![0x42_u8; 601]; // odd length -> 0x00 pad byte
    let ixml_payload = b"<BWFXML><PROJECT>NomaYeah</PROJECT></BWFXML>".to_vec();
    let adtl_payload = b"adtl\x00\x00\x00\x00".to_vec();
    let vendor_payload = vec![0x77_u8; 13]; // odd length vendor chunk
    let c2pa_payload = b"jumb-c2pa-manifest".to_vec();

    let orig_bytes = make_minimal_wav(&[
        Chunk {
            id: *b"bext",
            payload: bext_payload.clone(),
        },
        Chunk {
            id: *b"iXML",
            payload: ixml_payload.clone(),
        },
        Chunk {
            id: *b"LIST",
            payload: adtl_payload.clone(),
        },
        Chunk {
            id: *b"VEND",
            payload: vendor_payload.clone(),
        },
        make_list_info_chunk(&[(b"INAM", "Original Title"), (b"DISP", "Keep Me")]),
        Chunk {
            id: *b"C2PA",
            payload: c2pa_payload.clone(),
        },
    ]);
    fs::write(&wav_path, &orig_bytes).unwrap();

    let orig_riff = RiffFile::read(&wav_path).unwrap();
    let orig_data_sha =
        sha256_bytes(&orig_riff.chunks[orig_riff.data_chunk_index().unwrap()].payload);

    let cover_png = png_with_c2pa_cabx(&make_png(16, 16, [20, 120, 220, 255]));
    assert!(inspect_image_c2pa(&cover_png).is_some());

    let patch = TagPatch {
        title: FieldPatch::Set("Updated Master".into()),
        artist: FieldPatch::Set("Nayu".into()),
        album: FieldPatch::Set("Winter EP".into()),
        track_number: FieldPatch::Set(1),
        track_total: FieldPatch::Set(8),
        pictures: PicturePatch::ReplaceFront {
            image: ImageInput::Bytes {
                bytes: cover_png,
                mime_type: Some("image/png".into()),
            },
            optimize: None,
        },
        ..TagPatch::default()
    };

    let plan = plan_batch_edit(
        &[EditTarget {
            path: wav_path.clone(),
            patch,
            expected_revision: None,
            rename_to: None,
            force_rewrite: false,
        }],
        &BatchEditOptions::default(),
    )
    .unwrap();

    // Design doc §8 #5: C2PA removal MUST be explicitly shown in Diff preview.
    assert_eq!(plan.affected_count, 1);
    assert_eq!(plan.c2pa_removal_count, 1);
    assert!(plan.items[0]
        .diff
        .c2pa_removals
        .iter()
        .any(|c| c == "riff:C2PA"));

    let exec = apply_batch_edit(&plan, Some(&journal), Some("Edit WAV master")).unwrap();
    assert_eq!(exec.succeeded, 1);
    assert_eq!(exec.failed, 0);
    assert!(exec.undoable);
    let batch_id = exec.batch_id.clone().unwrap();

    // Verify post-edit tags, C2PA removal, and byte-exact preservation of all non-tag chunks + data SHA-256.
    let edited_snap = read_metadata(&wav_path).unwrap();
    assert_eq!(
        edited_snap.metadata.title.as_deref(),
        Some("Updated Master")
    );
    assert_eq!(edited_snap.metadata.artist.as_deref(), Some("Nayu"));
    assert_eq!(edited_snap.metadata.pictures.len(), 1);
    assert!(!edited_snap.metadata.pictures[0].has_c2pa);
    assert!(edited_snap.diagnostics.c2pa_locations.is_empty());
    assert!(edited_snap.diagnostics.wav_sync_mismatches.is_empty());

    let edited_riff = RiffFile::read(&wav_path).unwrap();
    let edited_data_sha =
        sha256_bytes(&edited_riff.chunks[edited_riff.data_chunk_index().unwrap()].payload);
    assert_eq!(edited_data_sha, orig_data_sha);
    assert_eq!(
        edited_riff
            .chunks
            .iter()
            .find(|c| &c.id == b"bext")
            .unwrap()
            .payload,
        bext_payload
    );
    assert_eq!(
        edited_riff
            .chunks
            .iter()
            .find(|c| &c.id == b"iXML")
            .unwrap()
            .payload,
        ixml_payload
    );
    assert_eq!(
        edited_riff
            .chunks
            .iter()
            .find(|c| &c.id == b"VEND")
            .unwrap()
            .payload,
        vendor_payload
    );
    assert_eq!(
        edited_riff
            .chunks
            .iter()
            .find(|c| &c.id == b"LIST" && c.payload.starts_with(b"adtl"))
            .unwrap()
            .payload,
        adtl_payload
    );

    // Dry-run undo preview and actual Undo -> 100% byte-identical WAV restored!
    let undo_plan = journal.plan_undo(&batch_id).unwrap();
    assert_eq!(undo_plan.restorable_count, 1);
    assert_eq!(undo_plan.blocked_count, 0);

    let undo_res = journal
        .undo_batch(&batch_id, OnErrorPolicy::Continue)
        .unwrap();
    assert_eq!(undo_res.restored_count, 1);
    assert_eq!(undo_res.failed_count, 0);
    assert!(undo_res.fully_undone);

    assert_eq!(
        fs::read(&wav_path).unwrap(),
        orig_bytes,
        "WAV undo must restore original file 100% byte-for-byte (including C2PA, bext, LIST/INFO, padding)"
    );

    // Second undo of the same batch must be rejected.
    assert!(journal
        .undo_batch(&batch_id, OnErrorPolicy::Continue)
        .is_err());
}

#[test]
fn wav_direct_edit_with_strip_c2pa_false_preserves_c2pa_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let wav_path = dir.path().join("keep_c2pa.wav");
    let raw = make_minimal_wav(&[Chunk {
        id: *b"C2PA",
        payload: b"keep-this-manifest".to_vec(),
    }]);
    fs::write(&wav_path, &raw).unwrap();

    let opts = BatchEditOptions {
        write: MetadataWriteOptions {
            strip_c2pa: false,
            ..MetadataWriteOptions::default()
        },
        ..BatchEditOptions::default()
    };
    let plan = plan_batch_edit(
        &[EditTarget {
            path: wav_path.clone(),
            patch: TagPatch {
                title: FieldPatch::Set("Keep C2PA".into()),
                ..TagPatch::default()
            },
            expected_revision: None,
            rename_to: None,
            force_rewrite: false,
        }],
        &opts,
    )
    .unwrap();
    assert!(plan.items[0].diff.c2pa_removals.is_empty());

    let exec = apply_batch_edit(&plan, None, None).unwrap();
    assert_eq!(exec.succeeded, 1);

    let snap = read_metadata(&wav_path).unwrap();
    assert_eq!(snap.metadata.title.as_deref(), Some("Keep C2PA"));
    assert_eq!(snap.diagnostics.c2pa_locations, vec!["riff:C2PA"]);
}

#[test]
fn mp3_ogg_flac_direct_edit_verifies_audio_and_restores_tags_and_artwork_on_undo() {
    let dir = tempfile::tempdir().unwrap();
    let journal = UndoJournal::open(dir.path().join("undo")).unwrap();

    let mp3_path = dir.path().join("01.mp3");
    let ogg_path = dir.path().join("02.ogg");
    let flac_path = dir.path().join("03.flac");
    fs::write(&mp3_path, make_minimal_mp3()).unwrap();
    fs::write(&ogg_path, make_minimal_ogg()).unwrap();
    fs::write(&flac_path, make_minimal_flac()).unwrap();

    // Seed initial tags + C2PA-bearing PNG artwork on all 3 files.
    let initial_png = png_with_c2pa_cabx(&make_png(12, 12, [200, 40, 40, 255]));
    let seed_targets: Vec<EditTarget> = [&mp3_path, &ogg_path, &flac_path]
        .into_iter()
        .enumerate()
        .map(|(i, p)| EditTarget {
            path: p.clone(),
            patch: TagPatch {
                title: FieldPatch::Set(format!("Initial {}", i + 1)),
                artist: FieldPatch::Set("Original Artist".into()),
                pictures: PicturePatch::ReplaceFront {
                    image: ImageInput::Bytes {
                        bytes: initial_png.clone(),
                        mime_type: Some("image/png".into()),
                    },
                    optimize: None,
                },
                ..TagPatch::default()
            },
            expected_revision: None,
            rename_to: None,
            force_rewrite: false,
        })
        .collect();

    let seed_opts = BatchEditOptions {
        write: MetadataWriteOptions {
            strip_c2pa: false,
            ..MetadataWriteOptions::default()
        },
        ..BatchEditOptions::default()
    };
    let seed_plan = plan_batch_edit(&seed_targets, &seed_opts).unwrap();
    let seed_exec = apply_batch_edit(&seed_plan, None, None).unwrap();
    assert_eq!(seed_exec.succeeded, 3);

    // Now apply a direct edit with default `strip_c2pa: true` and a new cover image, recorded to UndoJournal.
    let updated_png = make_png(16, 16, [40, 200, 80, 255]);
    let edit_targets: Vec<EditTarget> = [&mp3_path, &ogg_path, &flac_path]
        .into_iter()
        .enumerate()
        .map(|(i, p)| EditTarget {
            path: p.clone(),
            patch: TagPatch {
                title: FieldPatch::Set(format!("Final {}", i + 1)),
                album: FieldPatch::Set("Release Album".into()),
                track_number: FieldPatch::Set((i + 1) as u32),
                track_total: FieldPatch::Set(3),
                pictures: PicturePatch::ReplaceFront {
                    image: ImageInput::Bytes {
                        bytes: updated_png.clone(),
                        mime_type: Some("image/png".into()),
                    },
                    optimize: None,
                },
                ..TagPatch::default()
            },
            expected_revision: None,
            rename_to: None,
            force_rewrite: false,
        })
        .collect();

    let edit_plan = plan_batch_edit(&edit_targets, &BatchEditOptions::default()).unwrap();
    assert_eq!(edit_plan.affected_count, 3);
    // All 3 files had C2PA-bearing initial artwork -> Diff explicitly reports C2PA removal!
    assert_eq!(edit_plan.c2pa_removal_count, 3);

    let exec = apply_batch_edit(&edit_plan, Some(&journal), Some("Multi-format edit")).unwrap();
    assert_eq!(exec.succeeded, 3);
    assert_eq!(exec.failed, 0);
    let batch_id = exec.batch_id.unwrap();

    // Content-addressed blob deduplication: all 3 files shared the identical `initial_png`,
    // so `blobs/` must hold only 1 blob!
    assert_eq!(fs::read_dir(journal.blobs_dir()).unwrap().count(), 1);

    for (i, p) in [&mp3_path, &ogg_path, &flac_path].into_iter().enumerate() {
        let snap = read_metadata(p).unwrap();
        assert_eq!(
            snap.metadata.title.as_deref(),
            Some(format!("Final {}", i + 1).as_str())
        );
        assert_eq!(snap.metadata.album.as_deref(), Some("Release Album"));
        assert_eq!(snap.metadata.track_number, Some((i + 1) as u32));
        assert!(snap.diagnostics.c2pa_locations.is_empty());
    }

    // Undo restores all 3 files' tags and original C2PA-bearing artwork!
    let undo = journal
        .undo_batch(&batch_id, OnErrorPolicy::Continue)
        .unwrap();
    assert_eq!(undo.restored_count, 3);
    assert!(undo.fully_undone);

    for (i, p) in [&mp3_path, &ogg_path, &flac_path].into_iter().enumerate() {
        let snap = read_metadata(p).unwrap();
        assert_eq!(
            snap.metadata.title.as_deref(),
            Some(format!("Initial {}", i + 1).as_str())
        );
        assert_eq!(snap.metadata.artist.as_deref(), Some("Original Artist"));
        assert_eq!(snap.metadata.album, None);
        assert_eq!(snap.metadata.pictures.len(), 1);
        assert_eq!(
            snap.metadata.pictures[0].raw_bytes.as_deref(),
            Some(initial_png.as_slice())
        );
    }
}

#[test]
fn optimistic_lock_rejects_external_changes_on_plan_apply_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let journal = UndoJournal::open(dir.path().join("undo")).unwrap();
    let wav_path = dir.path().join("guarded.wav");
    fs::write(&wav_path, make_minimal_wav(&[])).unwrap();

    let snap = read_metadata(&wav_path).unwrap();

    // 1. Plan against current revision, then modify file externally before apply.
    let plan = plan_batch_edit(
        &[EditTarget {
            path: wav_path.clone(),
            patch: TagPatch {
                title: FieldPatch::Set("Planned Edit".into()),
                ..TagPatch::default()
            },
            expected_revision: Some(snap.revision.clone()),
            rename_to: None,
            force_rewrite: false,
        }],
        &BatchEditOptions::default(),
    )
    .unwrap();

    // External DAW writes a different WAV over `wav_path`.
    let external_wav = make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", "DAW Export")])]);
    fs::write(&wav_path, &external_wav).unwrap();

    let exec = apply_batch_edit(&plan, Some(&journal), None).unwrap();
    assert_eq!(exec.succeeded, 0);
    assert_eq!(exec.failed, 1);
    assert_eq!(exec.errors[0].code, "stale_file");
    assert!(!exec.errors[0].retryable);
    assert_eq!(fs::read(&wav_path).unwrap(), external_wav);

    // 2. Plan with stale expected_revision fails immediately at plan time.
    let stale_plan_err = plan_batch_edit(
        &[EditTarget {
            path: wav_path.clone(),
            patch: TagPatch {
                title: FieldPatch::Set("Should Fail".into()),
                ..TagPatch::default()
            },
            expected_revision: Some(snap.revision),
            rename_to: None,
            force_rewrite: false,
        }],
        &BatchEditOptions::default(),
    )
    .unwrap_err();
    assert_eq!(stale_plan_err.code(), "stale_file");

    // 3. Apply a fresh edit, then modify file externally -> Undo must refuse with `stale_file`!
    let fresh_plan = plan_batch_edit(
        &[EditTarget {
            path: wav_path.clone(),
            patch: TagPatch {
                title: FieldPatch::Set("Committed Edit".into()),
                ..TagPatch::default()
            },
            expected_revision: None,
            rename_to: None,
            force_rewrite: false,
        }],
        &BatchEditOptions::default(),
    )
    .unwrap();
    let fresh_exec = apply_batch_edit(&fresh_plan, Some(&journal), None).unwrap();
    let batch_id = fresh_exec.batch_id.unwrap();

    // External overwrite after commit.
    let external_after = make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", "External After")])]);
    fs::write(&wav_path, &external_after).unwrap();

    let undo_plan = journal.plan_undo(&batch_id).unwrap();
    assert_eq!(undo_plan.blocked_count, 1);
    assert_eq!(
        undo_plan.items[0].error.as_ref().unwrap().code,
        "stale_file"
    );

    let undo_res = journal
        .undo_batch(&batch_id, OnErrorPolicy::Continue)
        .unwrap();
    assert_eq!(undo_res.restored_count, 0);
    assert_eq!(undo_res.failed_count, 1);
    assert_eq!(undo_res.errors[0].code, "stale_file");
    assert!(!undo_res.fully_undone);
    assert_eq!(fs::read(&wav_path).unwrap(), external_after);
}

#[test]
fn batch_on_error_continue_vs_stop_respects_readonly_failure() {
    let dir = tempfile::tempdir().unwrap();
    let journal = UndoJournal::open(dir.path().join("undo")).unwrap();
    let f1 = dir.path().join("01.wav");
    let f2 = dir.path().join("02.wav");
    let f3 = dir.path().join("03.wav");
    for f in [&f1, &f2, &f3] {
        fs::write(f, make_minimal_wav(&[])).unwrap();
    }

    let make_targets = || {
        vec![&f1, &f2, &f3]
            .into_iter()
            .map(|p| EditTarget {
                path: p.clone(),
                patch: TagPatch {
                    artist: FieldPatch::Set("Batch Artist".into()),
                    ..TagPatch::default()
                },
                expected_revision: None,
                rename_to: None,
                force_rewrite: false,
            })
            .collect::<Vec<_>>()
    };

    // Mark f2 read-only.
    let mut perms = fs::metadata(&f2).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&f2, perms).unwrap();

    // 1. OnErrorPolicy::Stop -> f1 succeeds, f2 fails, f3 stays untouched.
    let stop_plan = plan_batch_edit(
        &make_targets(),
        &BatchEditOptions {
            on_error: OnErrorPolicy::Stop,
            ..BatchEditOptions::default()
        },
    )
    .unwrap();
    let stop_exec = apply_batch_edit(&stop_plan, Some(&journal), None).unwrap();
    assert_eq!(stop_exec.succeeded, 1);
    assert_eq!(stop_exec.failed, 1);
    assert_eq!(
        read_metadata(&f1).unwrap().metadata.artist.as_deref(),
        Some("Batch Artist")
    );
    assert_eq!(read_metadata(&f2).unwrap().metadata.artist, None);
    assert_eq!(read_metadata(&f3).unwrap().metadata.artist, None);

    // Undo f1 cleanly so we can test Continue on a fresh state.
    journal
        .undo_batch(
            stop_exec.batch_id.as_deref().unwrap(),
            OnErrorPolicy::Continue,
        )
        .unwrap();
    assert_eq!(read_metadata(&f1).unwrap().metadata.artist, None);

    // 2. OnErrorPolicy::Continue -> f1 and f3 succeed, f2 fails cleanly with 0 stray temp files.
    let cont_plan = plan_batch_edit(
        &make_targets(),
        &BatchEditOptions {
            on_error: OnErrorPolicy::Continue,
            ..BatchEditOptions::default()
        },
    )
    .unwrap();
    let cont_exec = apply_batch_edit(&cont_plan, Some(&journal), None).unwrap();

    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut p = fs::metadata(&f2).unwrap().permissions();
        p.set_readonly(false);
        fs::set_permissions(&f2, p).unwrap();
    }

    assert_eq!(cont_exec.succeeded, 2);
    assert_eq!(cont_exec.failed, 1);
    assert_eq!(
        read_metadata(&f1).unwrap().metadata.artist.as_deref(),
        Some("Batch Artist")
    );
    assert_eq!(read_metadata(&f2).unwrap().metadata.artist, None);
    assert_eq!(
        read_metadata(&f3).unwrap().metadata.artist.as_deref(),
        Some("Batch Artist")
    );
    // Only the 3 audio files + `undo` folder exist (no leaked `.tmp` files).
    assert_eq!(
        dir_entry_names(dir.path()),
        vec!["01.wav", "02.wav", "03.wav", "undo"]
    );
}

#[test]
fn rename_from_tags_handles_sanitization_conflicts_case_only_swap_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let journal = UndoJournal::open(dir.path().join("undo")).unwrap();

    // 1. Forbidden char sanitization + intra-batch collision (Error vs Number) + reserved name.
    let a = dir.path().join("raw_a.wav");
    let b = dir.path().join("raw_b.wav");
    fs::write(
        &a,
        make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", "AC/DC: Live?")])]),
    )
    .unwrap();
    fs::write(
        &b,
        make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", "AC/DC: Live?")])]),
    )
    .unwrap();

    let err_plan = plan_rename_from_tags(
        &[a.clone(), b.clone()],
        "%title%",
        RenameConflictPolicy::Error,
        "_",
    )
    .unwrap();
    assert_eq!(err_plan.conflict_count, 1);
    assert!(apply_rename_plan(&err_plan, OnErrorPolicy::Continue, Some(&journal)).is_err());

    let num_plan = plan_rename_from_tags(
        &[a.clone(), b.clone()],
        "%title%",
        RenameConflictPolicy::Number,
        "_",
    )
    .unwrap();
    assert_eq!(num_plan.conflict_count, 0);
    assert_eq!(num_plan.rename_count, 2);
    assert!(!num_plan.items[0].sanitized_notes.is_empty());
    assert_eq!(
        num_plan.items[0].to.file_name().unwrap(),
        "AC_DC_ Live_.wav"
    );
    assert_eq!(
        num_plan.items[1].to.file_name().unwrap(),
        "AC_DC_ Live_ (2).wav"
    );

    let rename_exec =
        apply_rename_plan(&num_plan, OnErrorPolicy::Continue, Some(&journal)).unwrap();
    assert_eq!(rename_exec.succeeded, 2);
    assert!(dir.path().join("AC_DC_ Live_.wav").exists());
    assert!(dir.path().join("AC_DC_ Live_ (2).wav").exists());

    // Undo restores original filenames.
    journal
        .undo_batch(
            rename_exec.batch_id.as_deref().unwrap(),
            OnErrorPolicy::Continue,
        )
        .unwrap();
    assert!(a.exists() && b.exists());

    // 2. Windows reserved name & >240 UTF-16 path rejected.
    let reserved = dir.path().join("res.wav");
    fs::write(
        &reserved,
        make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", "CON")])]),
    )
    .unwrap();
    let res_plan = plan_rename_from_tags(
        std::slice::from_ref(&reserved),
        "%title%",
        RenameConflictPolicy::Number,
        "_",
    )
    .unwrap();
    assert_eq!(res_plan.conflict_count, 1);
    assert_eq!(res_plan.errors[0].code, "rename_conflict");

    let long_title = "あ".repeat(250);
    let long_wav = dir.path().join("long.wav");
    fs::write(
        &long_wav,
        make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", &long_title)])]),
    )
    .unwrap();
    let long_plan =
        plan_rename_from_tags(&[long_wav], "%title%", RenameConflictPolicy::Number, "_").unwrap();
    assert_eq!(long_plan.conflict_count, 1);
    assert_eq!(long_plan.errors[0].code, "rename_conflict");

    // 3. Windows 2-stage case-only rename (`track01.mp3` -> `Track01.mp3`) + Undo back to `track01.mp3`.
    let case_dir = tempfile::tempdir().unwrap();
    let lower = case_dir.path().join("track01.mp3");
    fs::write(&lower, make_minimal_mp3()).unwrap();
    let seed = plan_batch_edit(
        &[EditTarget {
            path: lower.clone(),
            patch: TagPatch {
                title: FieldPatch::Set("Track01".into()),
                ..TagPatch::default()
            },
            expected_revision: None,
            rename_to: None,
            force_rewrite: false,
        }],
        &BatchEditOptions::default(),
    )
    .unwrap();
    apply_batch_edit(&seed, None, None).unwrap();

    let case_plan = plan_rename_from_tags(
        std::slice::from_ref(&lower),
        "%title%",
        RenameConflictPolicy::Error,
        "_",
    )
    .unwrap();
    assert_eq!(case_plan.conflict_count, 0);
    assert_eq!(case_plan.rename_count, 1);
    assert!(case_plan.items[0].is_case_only);

    let case_exec = apply_rename_plan(&case_plan, OnErrorPolicy::Continue, Some(&journal)).unwrap();
    assert_eq!(case_exec.succeeded, 1);
    assert_eq!(dir_entry_names(case_dir.path()), vec!["Track01.mp3"]);

    journal
        .undo_batch(
            case_exec.batch_id.as_deref().unwrap(),
            OnErrorPolicy::Continue,
        )
        .unwrap();
    assert_eq!(dir_entry_names(case_dir.path()), vec!["track01.mp3"]);

    // 4. Intra-batch swap (`swap_a.wav` <-> `swap_b.wav`) + Undo back.
    let swap_dir = tempfile::tempdir().unwrap();
    let sa = swap_dir.path().join("swap_a.wav");
    let sb = swap_dir.path().join("swap_b.wav");
    fs::write(
        &sa,
        make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", "swap_b")])]),
    )
    .unwrap();
    fs::write(
        &sb,
        make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", "swap_a")])]),
    )
    .unwrap();

    let swap_plan = plan_rename_from_tags(
        &[sa.clone(), sb.clone()],
        "%title%",
        RenameConflictPolicy::Error,
        "_",
    )
    .unwrap();
    assert_eq!(swap_plan.conflict_count, 0);
    assert_eq!(swap_plan.rename_count, 2);

    let swap_exec = apply_rename_plan(&swap_plan, OnErrorPolicy::Continue, Some(&journal)).unwrap();
    assert_eq!(swap_exec.succeeded, 2);
    assert_eq!(
        read_metadata(&sa).unwrap().metadata.title.as_deref(),
        Some("swap_a")
    );
    assert_eq!(
        read_metadata(&sb).unwrap().metadata.title.as_deref(),
        Some("swap_b")
    );

    let swap_undo = journal
        .undo_batch(
            swap_exec.batch_id.as_deref().unwrap(),
            OnErrorPolicy::Continue,
        )
        .unwrap();
    assert_eq!(swap_undo.restored_count, 2);
    assert!(swap_undo.fully_undone);
    assert_eq!(
        read_metadata(&sa).unwrap().metadata.title.as_deref(),
        Some("swap_b")
    );
    assert_eq!(
        read_metadata(&sb).unwrap().metadata.title.as_deref(),
        Some("swap_a")
    );
}

#[test]
fn combined_tag_edit_and_rename_rolls_back_tag_edit_on_rename_failure() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("song.wav");
    let dst = dir.path().join("renamed.wav");
    let orig_bytes = make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", "Before")])]);
    fs::write(&src, &orig_bytes).unwrap();

    let plan = plan_batch_edit(
        &[EditTarget {
            path: src.clone(),
            patch: TagPatch {
                title: FieldPatch::Set("After".into()),
                ..TagPatch::default()
            },
            expected_revision: None,
            rename_to: Some(dst.clone()),
            force_rewrite: false,
        }],
        &BatchEditOptions::default(),
    )
    .unwrap();

    // Suddenly create an external file occupying `dst` between plan and apply!
    fs::write(&dst, b"external-occupant").unwrap();

    let exec = apply_batch_edit(&plan, None, None).unwrap();
    assert_eq!(exec.succeeded, 0);
    assert_eq!(exec.failed, 1);
    assert_eq!(exec.errors[0].code, "rename_conflict");
    assert!(
        exec.errors[0].detail.contains("rolled back cleanly"),
        "expected rollback confirmation in error detail: {}",
        exec.errors[0].detail
    );

    // Original file must be 100% rolled back byte-for-byte, and external occupant untouched.
    assert_eq!(fs::read(&src).unwrap(), orig_bytes);
    assert_eq!(fs::read(&dst).unwrap(), b"external-occupant");
}

#[test]
fn action_pipeline_end_to_end_syncs_wav_cleans_c2pa_and_supports_full_backup_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let album_dir = dir.path().join("Winter EP");
    fs::create_dir(&album_dir).unwrap();
    let journal = UndoJournal::open(dir.path().join("undo")).unwrap();
    let managed_bak = dir.path().join("managed_backups");

    let track1 = album_dir.join("01 - nayu -  opening   theme.wav");
    let orig_t1 = make_minimal_wav(&[
        make_list_info_chunk(&[(b"INAM", "Stale Info Name")]),
        Chunk {
            id: *b"C2PA",
            payload: b"c2pa-stub".to_vec(),
        },
    ]);
    fs::write(&track1, &orig_t1).unwrap();

    let actions = vec![
        TagAction::FilenameToTag {
            pattern: r"%album%\%track% - %artist% - %title%".into(),
            overwrite_existing: true,
        },
        TagAction::TrimWhitespace {
            fields: FieldScope::AllTextFields,
            collapse_internal_spaces: true,
        },
        TagAction::CaseConvert {
            fields: FieldScope::Fields(vec![TagField::Title, TagField::Artist]),
            mode: CaseMode::Title,
        },
        TagAction::AutoNumber {
            start: 1,
            set_total: true,
            reset_per_directory: false,
            reset_per_disc: false,
            disc_number: None,
            disc_total: None,
        },
        TagAction::SyncWavTags,
        TagAction::StripC2pa,
    ];

    let opts = BatchEditOptions {
        write: MetadataWriteOptions {
            wav_tag_policy: WavTagPolicy::ListInfoOnly, // SyncWavTags overrides to Id3AndListInfoSync
            strip_c2pa: false,                          // StripC2pa overrides to true
            ..MetadataWriteOptions::default()
        },
        full_backup: FullBackupPolicy::ManagedDirectory {
            dir: managed_bak.clone(),
        },
        ..BatchEditOptions::default()
    };

    let (action_out, plan) =
        plan_action_edit(std::slice::from_ref(&track1), &actions, &opts).unwrap();
    assert!(action_out.option_overrides.force_wav_sync);
    assert!(action_out.option_overrides.force_strip_c2pa);
    assert_eq!(plan.affected_count, 1);
    assert_eq!(plan.c2pa_removal_count, 1);

    let exec = apply_batch_edit(&plan, Some(&journal), Some("Action pipeline")).unwrap();
    assert_eq!(exec.succeeded, 1);
    let backup = exec.results[0].backup_path.as_ref().unwrap();
    assert!(backup.starts_with(&managed_bak));
    assert_eq!(fs::read(backup).unwrap(), orig_t1);

    let snap = read_metadata(&track1).unwrap();
    assert_eq!(snap.metadata.album.as_deref(), Some("Winter EP"));
    assert_eq!(snap.metadata.artist.as_deref(), Some("Nayu"));
    assert_eq!(snap.metadata.title.as_deref(), Some("Opening Theme"));
    assert_eq!(snap.metadata.track_number, Some(1));
    assert_eq!(snap.metadata.track_total, Some(1));
    assert!(snap.diagnostics.c2pa_locations.is_empty());
    assert!(snap.diagnostics.wav_sync_mismatches.is_empty());

    // Undo restores exact pre-edit bytes.
    journal
        .undo_batch(exec.batch_id.as_deref().unwrap(), OnErrorPolicy::Continue)
        .unwrap();
    assert_eq!(fs::read(&track1).unwrap(), orig_t1);
}

#[test]
fn same_dir_full_backup_and_artwork_extraction_are_noclobber_and_deduplicate() {
    let dir = tempfile::tempdir().unwrap();
    let f1 = dir.path().join("t1.mp3");
    let f2 = dir.path().join("t2.mp3");
    fs::write(&f1, make_minimal_mp3()).unwrap();
    fs::write(&f2, make_minimal_mp3()).unwrap();

    let c2pa_png = png_with_c2pa_cabx(&make_png(10, 10, [10, 20, 30, 255]));
    let plan = plan_batch_edit(
        &[
            EditTarget {
                path: f1.clone(),
                patch: TagPatch {
                    title: FieldPatch::Set("Song One".into()),
                    pictures: PicturePatch::ReplaceFront {
                        image: ImageInput::Bytes {
                            bytes: c2pa_png.clone(),
                            mime_type: Some("image/png".into()),
                        },
                        optimize: None,
                    },
                    ..TagPatch::default()
                },
                expected_revision: None,
                rename_to: None,
                force_rewrite: false,
            },
            EditTarget {
                path: f2.clone(),
                patch: TagPatch {
                    title: FieldPatch::Set("Song Two".into()),
                    pictures: PicturePatch::ReplaceFront {
                        image: ImageInput::Bytes {
                            bytes: c2pa_png,
                            mime_type: Some("image/png".into()),
                        },
                        optimize: None,
                    },
                    ..TagPatch::default()
                },
                expected_revision: None,
                rename_to: None,
                force_rewrite: false,
            },
        ],
        &BatchEditOptions {
            write: MetadataWriteOptions {
                strip_c2pa: false, // keep C2PA in audio so extract_artwork tests C2PA stripping
                ..MetadataWriteOptions::default()
            },
            full_backup: FullBackupPolicy::SameDirectory,
            ..BatchEditOptions::default()
        },
    )
    .unwrap();
    let exec = apply_batch_edit(&plan, None, None).unwrap();
    assert_eq!(exec.succeeded, 2);
    assert!(dir.path().join("t1.mp3.bak").is_file());
    assert!(dir.path().join("t2.mp3.bak").is_file());

    // Extract artwork with dedup + C2PA strip + dry_run=false.
    let out_dir = dir.path().join("covers");
    let extract_res = extract_artwork(
        &[f1.clone(), f2.clone()],
        &ExtractArtworkOptions {
            output_dir: Some(out_dir.clone()),
            filename_template: "cover".into(),
            picture_index: 0,
            deduplicate_by_sha256: true,
            strip_c2pa: true,
            dry_run: false,
            ..ExtractArtworkOptions::default()
        },
    )
    .unwrap();
    assert_eq!(extract_res.extracted.len(), 1);
    assert_eq!(extract_res.skipped.len(), 1);
    assert!(extract_res.errors.is_empty());
    assert!(extract_res.extracted[0].c2pa_stripped);
    let extracted_bytes = fs::read(&extract_res.extracted[0].output_image).unwrap();
    assert!(inspect_image_c2pa(&extracted_bytes).is_none());

    // Extract again without dedup -> no-clobber creates `cover (2).png` & `cover (3).png`.
    let extract_res2 = extract_artwork(
        &[f1, f2],
        &ExtractArtworkOptions {
            output_dir: Some(out_dir.clone()),
            filename_template: "cover".into(),
            picture_index: 0,
            deduplicate_by_sha256: false,
            strip_c2pa: true,
            dry_run: false,
            ..ExtractArtworkOptions::default()
        },
    )
    .unwrap();
    assert_eq!(extract_res2.extracted.len(), 2);
    assert_eq!(
        extract_res2.extracted[0].output_image.file_name().unwrap(),
        "cover (2).png"
    );
    assert_eq!(
        extract_res2.extracted[1].output_image.file_name().unwrap(),
        "cover (3).png"
    );
}

#[test]
fn wav_tag_policies_id3_only_and_list_info_only_pass_post_write_verification_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let journal = UndoJournal::open(dir.path().join("undo")).unwrap();
    let wav_path = dir.path().join("policy.wav");
    let orig = make_minimal_wav(&[make_list_info_chunk(&[(b"INAM", "Original Info")])]);
    fs::write(&wav_path, &orig).unwrap();

    // 1. Id3Only updates `id3 ` while leaving `LIST/INFO` untouched (creating a detectable sync mismatch).
    let plan_id3 = plan_batch_edit(
        &[EditTarget {
            path: wav_path.clone(),
            patch: TagPatch {
                title: FieldPatch::Set("ID3 Only Title".into()),
                album_artist: FieldPatch::Set("AA".into()),
                ..TagPatch::default()
            },
            expected_revision: None,
            rename_to: None,
            force_rewrite: false,
        }],
        &BatchEditOptions {
            write: MetadataWriteOptions {
                wav_tag_policy: WavTagPolicy::Id3Only,
                ..MetadataWriteOptions::default()
            },
            ..BatchEditOptions::default()
        },
    )
    .unwrap();
    let exec_id3 = apply_batch_edit(&plan_id3, Some(&journal), None).unwrap();
    assert_eq!(exec_id3.succeeded, 1);
    let snap = read_metadata(&wav_path).unwrap();
    assert_eq!(snap.metadata.title.as_deref(), Some("ID3 Only Title"));
    assert!(snap
        .diagnostics
        .wav_sync_mismatches
        .contains(&"title".to_owned()));

    // Undo restores exact original bytes.
    journal
        .undo_batch(
            exec_id3.batch_id.as_deref().unwrap(),
            OnErrorPolicy::Continue,
        )
        .unwrap();
    assert_eq!(fs::read(&wav_path).unwrap(), orig);

    // 2. ListInfoOnly updates `LIST/INFO` text fields cleanly.
    let plan_info = plan_batch_edit(
        &[EditTarget {
            path: wav_path.clone(),
            patch: TagPatch {
                title: FieldPatch::Set("Info Only Title".into()),
                artist: FieldPatch::Set("Info Artist".into()),
                ..TagPatch::default()
            },
            expected_revision: None,
            rename_to: None,
            force_rewrite: false,
        }],
        &BatchEditOptions {
            write: MetadataWriteOptions {
                wav_tag_policy: WavTagPolicy::ListInfoOnly,
                ..MetadataWriteOptions::default()
            },
            ..BatchEditOptions::default()
        },
    )
    .unwrap();
    let exec_info = apply_batch_edit(&plan_info, Some(&journal), None).unwrap();
    assert_eq!(exec_info.succeeded, 1);
    let snap2 = read_metadata(&wav_path).unwrap();
    assert_eq!(snap2.metadata.title.as_deref(), Some("Info Only Title"));
    assert_eq!(snap2.metadata.artist.as_deref(), Some("Info Artist"));
}

#[test]
fn plan_batch_edit_rejects_hardlinked_duplicates_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.wav");
    let b = dir.path().join("b.wav");
    fs::write(&a, make_minimal_wav(&[])).unwrap();
    fs::hard_link(&a, &b).unwrap();

    let dup_err = plan_batch_edit(
        &[
            EditTarget {
                path: a.clone(),
                patch: TagPatch::default(),
                expected_revision: None,
                rename_to: None,
                force_rewrite: false,
            },
            EditTarget {
                path: b,
                patch: TagPatch::default(),
                expected_revision: None,
                rename_to: None,
                force_rewrite: false,
            },
        ],
        &BatchEditOptions::default(),
    )
    .unwrap_err();
    assert_eq!(dup_err.code(), "invalid_path");

    let link = dir.path().join("link.wav");
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(&a, &link);
    #[cfg(not(windows))]
    let created = std::os::unix::fs::symlink(&a, &link);
    if created.is_ok() {
        let link_err = plan_batch_edit(
            &[EditTarget {
                path: link,
                patch: TagPatch::default(),
                expected_revision: None,
                rename_to: None,
                force_rewrite: false,
            }],
            &BatchEditOptions::default(),
        )
        .unwrap_err();
        assert_eq!(link_err.code(), "invalid_path");
    }
}

#[cfg(windows)]
#[test]
fn batch_edit_reports_retryable_file_locked_and_leaves_locked_audio_untouched() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked.mp3");
    let orig = make_minimal_mp3();
    fs::write(&locked, &orig).unwrap();

    let plan = plan_batch_edit(
        &[EditTarget {
            path: locked.clone(),
            patch: TagPatch {
                title: FieldPatch::Set("Locked Edit".into()),
                ..TagPatch::default()
            },
            expected_revision: None,
            rename_to: None,
            force_rewrite: false,
        }],
        &BatchEditOptions::default(),
    )
    .unwrap();

    // Hold target open without FILE_SHARE_DELETE to simulate a media player lock.
    let _lock_guard = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&locked)
        .unwrap();

    let exec = apply_batch_edit(&plan, None, None).unwrap();
    drop(_lock_guard);

    assert_eq!(exec.succeeded, 0);
    assert_eq!(exec.failed, 1);
    assert_eq!(exec.errors[0].code, "file_locked");
    assert_eq!(exec.errors[0].stage, "commit");
    assert!(exec.errors[0].retryable);
    assert_eq!(fs::read(&locked).unwrap(), orig);
    assert_eq!(dir_entry_names(dir.path()), vec!["locked.mp3"]);
}
