//! End-to-end integration tests for PR 3:
//! - Conversion pipeline Stage 4 metadata patching across WAV / MP3 / OGG
//! - WAV byte-exact bypass when `metadata_patch == None`
//! - WAV non-tag chunk + `data` SHA-256 preservation when `metadata_patch == Some(_)`
//! - WAV dual-tag sync (`Id3AndListInfoSync`, `Id3Only`, `ListInfoOnly`) & `copy_metadata: false`
//! - MP3 ID3v2.4 / ID3v2.3 / Preserve policies, unknown-frame preservation, artwork embedding
//! - OGG lightweight default (`OggMetadataMode::None`) + `TextOnly` + `Full`
//! - Artwork optimization (resize, center-crop, JPEG/PNG conversion) & C2PA removal
//!   across PNG (`caBX`), JPEG (APP11 JUMBF), and WebP (`C2PA`)
//! - Patch composition priority (`action_patch < batch_patch < file_override`),
//!   non-destructive `plan_conversion_metadata` preview, and `plan_outputs_with_template`
//! - Silence normalization invariance when metadata patching is enabled (§6.1)
//! - Fail-closed validation (unsafe artwork paths, corrupt/oversized images, no-clobber)

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ImageEncoder, Rgb, RgbImage, Rgba, RgbaImage};
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::AudioFile as _;
use lofty::id3::v2::{
    BinaryFrame, CommentFrame, Frame, FrameId, GeneralEncapsulatedObject, Id3v2Tag, KeyValueFrame,
    PrivateFrame, TextInformationFrame, UniqueFileIdentifierFrame,
};
use lofty::iff::wav::WavFile;
use lofty::mpeg::MpegFile;
use lofty::tag::TagExt as _;
use lofty::TextEncoding;
use sha2::{Digest, Sha256};

use wav_silence_normalizer_lib::audio::mp3::{Mp3BitrateMode, Mp3CbrKbps};
use wav_silence_normalizer_lib::audio::normalize::NormalizeConfig;
use wav_silence_normalizer_lib::audio::riff::{Chunk, RiffFile};
use wav_silence_normalizer_lib::error::AppError;
use wav_silence_normalizer_lib::metadata::{
    read_metadata, ArtworkOptimizeSpec, ArtworkSquareMode, ArtworkTargetFormat, FieldPatch,
    Id3v2VersionPolicy, ImageInput, OggMetadataMode, PicturePatch, TagAction, TagPatch, Template,
    WavTagPolicy, MAX_ARTWORK_BYTES,
};
use wav_silence_normalizer_lib::pipeline::{
    compose_conversion_patch, convert, plan_conversion_metadata, plan_outputs_with_template,
    ConvertJob, OggQuality, OutputFormat, OutputFormatKind, OutputMetadataOptions,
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

fn pcm16_stereo_with_silence(sample_rate: u32) -> Vec<u8> {
    // 200 ms leading silence + 400 ms tone + 300 ms trailing silence = 900 ms total.
    let head = (sample_rate / 5) as usize;
    let body = (sample_rate * 2 / 5) as usize;
    let tail = (sample_rate * 3 / 10) as usize;
    let mut data = Vec::with_capacity((head + body + tail) * 4);
    data.resize(head * 4, 0);
    for i in 0..body {
        let s = ((i as f32 * 440.0 * std::f32::consts::TAU / sample_rate as f32).sin() * 12_000.0)
            as i16;
        data.extend_from_slice(&s.to_le_bytes());
        data.extend_from_slice(&s.to_le_bytes());
    }
    data.resize(data.len() + tail * 4, 0);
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

fn make_list_info_chunk(entries: &[(&[u8; 4], &[u8])]) -> Chunk {
    let mut payload = b"INFO".to_vec();
    for (fourcc, raw) in entries {
        payload.extend_from_slice(*fourcc);
        payload.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        payload.extend_from_slice(raw);
        if raw.len() % 2 == 1 {
            payload.push(0);
        }
    }
    Chunk {
        id: *b"LIST",
        payload,
    }
}

fn make_wav(extra_chunks: &[Chunk]) -> Vec<u8> {
    let sample_rate = 44_100_u32;
    let mut chunks = vec![Chunk {
        id: *b"fmt ",
        payload: pcm16_stereo_fmt_payload(sample_rate),
    }];
    chunks.extend(extra_chunks.iter().cloned());
    chunks.push(Chunk {
        id: *b"data",
        payload: pcm16_stereo_with_silence(sample_rate),
    });
    emit_wav(chunks)
}

fn make_png(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_pixel(w, h, Rgba(color));
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
        .expect("encode png");
    out
}

fn make_jpeg(w: u32, h: u32, color: [u8; 3]) -> Vec<u8> {
    let img = RgbImage::from_pixel(w, h, Rgb(color));
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 90)
        .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .expect("encode jpeg");
    out
}

fn make_c2pa_jumbf_store() -> Vec<u8> {
    const UUID: [u8; 16] = [
        0x63, 0x32, 0x70, 0x61, 0x00, 0x11, 0x00, 0x10, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B,
        0x71,
    ];
    let mut body = 30_u32.to_be_bytes().to_vec();
    body.extend_from_slice(b"jumd");
    body.extend_from_slice(&UUID);
    body.push(0x03);
    body.extend_from_slice(b"c2pa\0");
    body.extend_from_slice(&12_u32.to_be_bytes());
    body.extend_from_slice(b"json{}{}");
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(b"jumb");
    out.extend_from_slice(&body);
    out
}

fn inject_png_cabx(png: &[u8]) -> Vec<u8> {
    // Signature (8) + IHDR length(4)+type(4)+body(13)+crc(4) = 33 bytes.
    let ihdr_end = 33;
    let store = make_c2pa_jumbf_store();
    let mut chunk = (store.len() as u32).to_be_bytes().to_vec();
    chunk.extend_from_slice(b"caBX");
    chunk.extend_from_slice(&store);
    chunk.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    [&png[..ihdr_end], &chunk[..], &png[ihdr_end..]].concat()
}

fn inject_jpeg_c2pa_app11(jpeg: &[u8]) -> Vec<u8> {
    let store = make_c2pa_jumbf_store();
    let mut payload = b"JP".to_vec();
    payload.extend_from_slice(&0x0211_u16.to_be_bytes());
    payload.extend_from_slice(&1_u32.to_be_bytes());
    payload.extend_from_slice(&store);
    let mut segment = vec![0xFF, 0xEB];
    segment.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    segment.extend_from_slice(&payload);
    [&jpeg[..2], &segment[..], &jpeg[2..]].concat()
}

fn make_webp_with_c2pa(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_pixel(w, h, Rgba(color));
    let mut raw_webp = Vec::new();
    image::codecs::webp::WebPEncoder::new_lossless(&mut raw_webp)
        .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
        .expect("encode lossless webp");

    // Append a top-level `C2PA` RIFF/WEBP chunk per C2PA 2.2 Appendix A.3.5.
    let store = make_c2pa_jumbf_store();
    let mut body = raw_webp[12..].to_vec();
    if body.len() % 2 == 1 {
        body.push(0);
    }
    body.extend_from_slice(b"C2PA");
    body.extend_from_slice(&(store.len() as u32).to_le_bytes());
    body.extend_from_slice(&store);
    if store.len() % 2 == 1 {
        body.push(0);
    }

    let riff_size = (4 + body.len()) as u32;
    let mut out = Vec::with_capacity(12 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&body);
    out
}

/// Builds an ID3v2.3 tag with standard title, unknown frames (`PRIV`, `UFID`,
/// `iTunNORM`, `TIPL`, non-C2PA `GEOB`), optional C2PA `GEOB`, and optional APIC.
fn make_rich_id3v23_bytes(include_c2pa_geob: bool, apic_png: Option<Vec<u8>>) -> Vec<u8> {
    let mut tag = Id3v2Tag::new();
    let _ = tag.insert(Frame::Text(TextInformationFrame::new(
        FrameId::Valid("TIT2".into()),
        TextEncoding::UTF8,
        "Original Title",
    )));
    let _ = tag.insert(Frame::Text(TextInformationFrame::new(
        FrameId::Valid("TPE1".into()),
        TextEncoding::UTF8,
        "Original Artist",
    )));
    let _ = tag.insert(Frame::Private(PrivateFrame::new(
        "https://nomayeah.test/priv".to_owned(),
        vec![0xCA, 0xFE, 0xBA, 0xBE],
    )));
    let _ = tag.insert(Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new(
        "http://musicbrainz.org".to_owned(),
        b"mbid-pr3-test".to_vec(),
    )));
    let _ = tag.insert(Frame::Comment(CommentFrame::new(
        TextEncoding::UTF8,
        *b"eng",
        "iTunNORM",
        " 00000777 00000888",
    )));
    let _ = tag.insert(Frame::KeyValue(KeyValueFrame::new(
        FrameId::Valid("TIPL".into()),
        TextEncoding::UTF8,
        vec![("engineer".into(), "Mastering Lab".into())],
    )));

    let keep_geob = GeneralEncapsulatedObject::new(
        TextEncoding::UTF8,
        Some("application/octet-stream".to_owned()),
        Some("session.bin".to_owned()),
        Some("keep-geob".to_owned()),
        vec![9, 8, 7, 6],
    );
    let _ = tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid("GEOB".into()),
        keep_geob.as_bytes(WriteOptions::new()).unwrap(),
    )));

    if include_c2pa_geob {
        let c2pa_geob = GeneralEncapsulatedObject::new(
            TextEncoding::UTF8,
            Some("application/c2pa".to_owned()),
            Some("manifest.c2pa".to_owned()),
            Some("c2pa".to_owned()),
            make_c2pa_jumbf_store(),
        );
        let _ = tag.insert(Frame::Binary(BinaryFrame::new(
            FrameId::Valid("GEOB".into()),
            c2pa_geob.as_bytes(WriteOptions::new()).unwrap(),
        )));
    }

    if let Some(png) = apic_png {
        let pic = lofty::picture::Picture::unchecked(png)
            .pic_type(lofty::picture::PictureType::CoverFront)
            .mime_type(lofty::picture::MimeType::Png)
            .description("Original Cover")
            .build();
        let _ = tag.insert_picture(pic);
    }

    let mut out = Vec::new();
    tag.dump_to(&mut out, WriteOptions::new().use_id3v23(true))
        .expect("dump id3v23");
    out
}

fn cbr_128() -> OutputFormat {
    OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps128))
}

fn ogg_q3() -> OutputFormat {
    OutputFormat::Ogg {
        quality: OggQuality::new(3).unwrap(),
        mono: false,
    }
}

fn assert_unknown_frames_survived(tag: &Id3v2Tag) {
    assert!(
        tag.into_iter().any(|f| matches!(
            f,
            Frame::Private(p)
                if p.owner == "https://nomayeah.test/priv"
                    && p.private_data.as_ref() == [0xCA, 0xFE, 0xBA, 0xBE]
        )),
        "PRIV frame must survive"
    );
    assert!(
        tag.into_iter().any(|f| matches!(
            f,
            Frame::UniqueFileIdentifier(u)
                if u.owner == "http://musicbrainz.org" && u.identifier.as_ref() == b"mbid-pr3-test"
        )),
        "UFID frame must survive"
    );
    assert!(
        tag.into_iter().any(|f| matches!(
            f,
            Frame::Comment(c) if c.description == "iTunNORM" && c.content == " 00000777 00000888"
        )),
        "named COMM frame (iTunNORM) must survive"
    );
    assert!(
        tag.into_iter()
            .any(|f| matches!(f, Frame::KeyValue(_) if f.id_str() == "TIPL")),
        "TIPL frame must survive"
    );
    assert!(
        tag.into_iter().any(|f| {
            if let Frame::Binary(b) = f {
                if f.id_str() == "GEOB" {
                    if let Ok(geob) = GeneralEncapsulatedObject::parse(&b.data, b.flags()) {
                        return geob.descriptor.as_deref() == Some("keep-geob")
                            && geob.data == [9, 8, 7, 6];
                    }
                }
            }
            false
        }),
        "non-C2PA GEOB frame must survive"
    );
    assert!(
        !tag.into_iter().any(|f| {
            if let Frame::Binary(b) = f {
                if f.id_str() == "GEOB" {
                    if let Ok(geob) = GeneralEncapsulatedObject::parse(&b.data, b.flags()) {
                        return geob.mime_type.as_deref() == Some("application/c2pa");
                    }
                }
            }
            false
        }),
        "C2PA GEOB frame must be removed"
    );
}

// =========================================================================
// 1. WAV byte-exact bypass (metadata_patch == None)
// =========================================================================

#[test]
fn wav_conversion_without_patch_stays_100_percent_byte_exact() {
    let dir = tempfile::tempdir().unwrap();
    let bext_odd = vec![0x42_u8; 601]; // odd length -> 0x00 pad byte
    let ixml = b"<BWFXML><PROJECT>NomaYeah</PROJECT></BWFXML>".to_vec();
    let cue = vec![0x01, 0x00, 0x00, 0x00, 0xAA, 0xBB, 0xCC, 0xDD];
    let smpl = vec![0x22_u8; 36];
    let list_adtl = b"adtltxtx\x04\0\0\0note".to_vec();
    let vendor_odd = b"VEND-odd-13!!".to_vec();
    let list_info = make_list_info_chunk(&[(b"INAM", b"Original Title\0"), (b"DISP", b"DAW\0")]);
    let id3_bytes = make_rich_id3v23_bytes(false, None);

    let source_bytes = make_wav(&[
        Chunk {
            id: *b"bext",
            payload: bext_odd.clone(),
        },
        Chunk {
            id: *b"iXML",
            payload: ixml.clone(),
        },
        Chunk {
            id: *b"cue ",
            payload: cue.clone(),
        },
        Chunk {
            id: *b"smpl",
            payload: smpl.clone(),
        },
        Chunk {
            id: *b"LIST",
            payload: list_adtl.clone(),
        },
        Chunk {
            id: *b"VEND",
            payload: vendor_odd.clone(),
        },
        list_info,
        Chunk {
            id: *b"ID3 ",
            payload: id3_bytes,
        },
    ]);
    let input = dir.path().join("master.wav");
    fs::write(&input, &source_bytes).unwrap();

    // Pure copy (no normalize, no metadata_patch) must be bit-for-bit identical.
    let copy_out = dir.path().join("master.copy.wav");
    let report = convert(&ConvertJob {
        input: input.clone(),
        output: copy_out.clone(),
        normalize: None,
        format: OutputFormat::Wav,
        copy_metadata: false,
        keep_c2pa: true,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    assert_eq!(fs::read(&copy_out).unwrap(), source_bytes);
    assert!(!report.metadata_written);
    assert!(!report.artwork_embedded);
    assert!(!report.c2pa_removed);

    // Normalized WAV without metadata_patch keeps all non-data chunks byte-exact.
    let norm_out = dir.path().join("master.nomayeah.wav");
    let norm_report = convert(&ConvertJob {
        input: input.clone(),
        output: norm_out.clone(),
        normalize: Some(NormalizeConfig::default()),
        format: OutputFormat::Wav,
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    assert!(norm_report.normalize_applied);
    assert!(!norm_report.metadata_written);
    let before_riff = RiffFile::read(&input).unwrap();
    let after_riff = RiffFile::read(&norm_out).unwrap();
    assert_eq!(before_riff.chunks.len(), after_riff.chunks.len());
    for (before, after) in before_riff.chunks.iter().zip(&after_riff.chunks) {
        assert_eq!(before.id, after.id);
        if before.id != *b"data" {
            assert_eq!(before.payload, after.payload);
            assert_eq!(before.has_pad_byte(), after.has_pad_byte());
        }
    }
    assert_eq!(fs::read(&input).unwrap(), source_bytes);
}

// =========================================================================
// 2. WAV conversion with TagPatch: non-tag byte-exact + dual sync + artwork opt
// =========================================================================

#[test]
fn wav_conversion_with_patch_preserves_non_tag_chunks_data_sha256_and_policies() {
    let dir = tempfile::tempdir().unwrap();
    let bext_odd = vec![0x55_u8; 601];
    let ixml = b"<BWFXML><TAKE>7</TAKE></BWFXML>".to_vec();
    let cue = vec![0x01, 0x00, 0x00, 0x00, 0x10, 0x20, 0x30, 0x40];
    let smpl = vec![0x33_u8; 36];
    let list_adtl = b"adtltxtx\x04\0\0\0mark".to_vec();
    let vendor_odd = b"VEND-odd-15!!!!".to_vec();
    let custom_disp = b"Keep DAW Display\0";
    let list_info = make_list_info_chunk(&[(b"INAM", b"Original Title\0"), (b"DISP", custom_disp)]);
    let id3_bytes = make_rich_id3v23_bytes(true, None);

    let source_bytes = make_wav(&[
        Chunk {
            id: *b"bext",
            payload: bext_odd.clone(),
        },
        Chunk {
            id: *b"iXML",
            payload: ixml.clone(),
        },
        Chunk {
            id: *b"cue ",
            payload: cue.clone(),
        },
        Chunk {
            id: *b"smpl",
            payload: smpl.clone(),
        },
        Chunk {
            id: *b"LIST",
            payload: list_adtl.clone(),
        },
        Chunk {
            id: *b"VEND",
            payload: vendor_odd.clone(),
        },
        Chunk {
            id: *b"C2PA",
            payload: make_c2pa_jumbf_store(),
        },
        list_info,
        Chunk {
            id: *b"ID3 ",
            payload: id3_bytes,
        },
    ]);
    let input = dir.path().join("studio.wav");
    fs::write(&input, &source_bytes).unwrap();
    let before_riff = RiffFile::read(&input).unwrap();
    let before_data_sha =
        sha256_bytes(&before_riff.chunks[before_riff.data_chunk_index().unwrap()].payload);

    // 400x200 PNG carrying C2PA `caBX`, saved on disk as `ImageInput::Path`.
    let cover_path = dir.path().join("cover.png");
    fs::write(
        &cover_path,
        inject_png_cabx(&make_png(400, 200, [220, 80, 40, 255])),
    )
    .unwrap();

    let patch = TagPatch {
        title: FieldPatch::Set("雪の降る夜".to_owned()),
        album: FieldPatch::Set("Winter EP".to_owned()),
        track_number: FieldPatch::Set(2),
        track_total: FieldPatch::Set(8),
        custom: BTreeMap::from([(
            "mood".to_owned(),
            FieldPatch::Set(vec!["Calm".to_owned(), "Warm".to_owned()]),
        )]),
        pictures: PicturePatch::ReplaceFront {
            image: ImageInput::Path {
                path: cover_path.clone(),
            },
            optimize: Some(ArtworkOptimizeSpec {
                max_dimension: Some(128),
                square_mode: ArtworkSquareMode::CropCenter,
                target_format: ArtworkTargetFormat::Jpeg,
                jpeg_quality: Some(85),
                strip_c2pa: true,
            }),
        },
        ..TagPatch::default()
    };

    // Case A: Id3AndListInfoSync (default) with copy_metadata = true.
    let out_sync = dir.path().join("studio.sync.wav");
    let report = convert(&ConvertJob {
        input: input.clone(),
        output: out_sync.clone(),
        normalize: None,
        format: OutputFormat::Wav,
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: Some(patch.clone()),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();

    assert!(report.metadata_written);
    assert!(report.metadata_copied);
    assert!(report.artwork_embedded);
    assert!(report.c2pa_removed);
    assert!(report.metadata_warnings.is_empty());

    let after_riff = RiffFile::read(&out_sync).unwrap();
    // C2PA chunk removed, uppercase `ID3 ` preserved in place, non-tag chunks byte-exact.
    assert!(!after_riff.chunks.iter().any(|c| c.id == *b"C2PA"));
    assert!(after_riff.chunks.iter().any(|c| c.id == *b"ID3 "));
    for id in [
        *b"fmt ", *b"bext", *b"iXML", *b"cue ", *b"smpl", *b"VEND", *b"data",
    ] {
        let before_chunk = before_riff.chunks.iter().find(|c| c.id == id).unwrap();
        let after_chunk = after_riff.chunks.iter().find(|c| c.id == id).unwrap();
        assert_eq!(after_chunk.payload, before_chunk.payload);
        assert_eq!(after_chunk.has_pad_byte(), before_chunk.has_pad_byte());
    }
    let after_data_sha =
        sha256_bytes(&after_riff.chunks[after_riff.data_chunk_index().unwrap()].payload);
    assert_eq!(after_data_sha, before_data_sha);

    let adtl = after_riff
        .chunks
        .iter()
        .find(|c| c.id == *b"LIST" && c.payload.starts_with(b"adtl"))
        .unwrap();
    assert_eq!(adtl.payload, list_adtl);
    let info = after_riff
        .chunks
        .iter()
        .find(|c| c.id == *b"LIST" && c.payload.starts_with(b"INFO"))
        .unwrap();
    assert!(info
        .payload
        .windows(custom_disp.len())
        .any(|w| w == custom_disp));

    // Read back with canonical codec: zero mismatches, ID3v2.3 preserved, artwork 128x128 JPEG.
    let snap = read_metadata(&out_sync).unwrap();
    assert!(snap.diagnostics.wav_sync_mismatches.is_empty());
    assert!(snap.diagnostics.c2pa_locations.is_empty());
    assert!(snap
        .diagnostics
        .tag_containers
        .contains(&"RIFF ID3 (ID3v2.3)".to_owned()));
    assert_eq!(snap.metadata.title.as_deref(), Some("雪の降る夜"));
    assert_eq!(snap.metadata.artist.as_deref(), Some("Original Artist"));
    assert_eq!(snap.metadata.album.as_deref(), Some("Winter EP"));
    assert_eq!(snap.metadata.track_number, Some(2));
    assert_eq!(snap.metadata.track_total, Some(8));
    assert_eq!(
        snap.metadata.custom.get("MOOD"),
        Some(&vec!["Calm".to_owned(), "Warm".to_owned()])
    );
    assert_eq!(snap.metadata.pictures.len(), 1);
    assert_eq!(snap.metadata.pictures[0].mime_type, "image/jpeg");
    assert_eq!(snap.metadata.pictures[0].width, Some(128));
    assert_eq!(snap.metadata.pictures[0].height, Some(128));
    assert!(!snap.metadata.pictures[0].has_c2pa);

    // Unknown ID3 frames survived structurally in the WAV `ID3 ` chunk (ID3v2.3 UTF-16).
    let wav_bytes = fs::read(&out_sync).unwrap();
    let parsed_wav = WavFile::read_from(&mut Cursor::new(&wav_bytes), ParseOptions::new()).unwrap();
    let parsed_id3 = parsed_wav.id3v2().expect("embedded ID3v2 tag");
    assert_unknown_frames_survived(parsed_id3);
    assert_eq!(snap.metadata.comment, None);

    // Case B: WavTagPolicy::ListInfoOnly skips pictures with explicit warning.
    let out_info = dir.path().join("studio.info_only.wav");
    let info_report = convert(&ConvertJob {
        input: input.clone(),
        output: out_info.clone(),
        normalize: None,
        format: OutputFormat::Wav,
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: Some(patch.clone()),
        metadata_options: OutputMetadataOptions {
            wav_tag_policy: WavTagPolicy::ListInfoOnly,
            ..OutputMetadataOptions::default()
        },
    })
    .unwrap();
    assert!(!info_report.artwork_embedded);
    assert!(info_report
        .metadata_warnings
        .iter()
        .any(|w| w.contains("LIST/INFO")));

    // Case C: copy_metadata = false drops inherited artist & unknown frames while keeping bext/data.
    let out_fresh = dir.path().join("studio.fresh.wav");
    let fresh_report = convert(&ConvertJob {
        input: input.clone(),
        output: out_fresh.clone(),
        normalize: None,
        format: OutputFormat::Wav,
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: Some(patch),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    assert!(fresh_report.metadata_written);
    assert!(!fresh_report.metadata_copied);
    assert!(fresh_report.artwork_embedded);
    let fresh_snap = read_metadata(&out_fresh).unwrap();
    assert_eq!(fresh_snap.metadata.title.as_deref(), Some("雪の降る夜"));
    assert_eq!(fresh_snap.metadata.artist, None);
    assert!(fresh_snap
        .diagnostics
        .tag_containers
        .contains(&"RIFF id3 (ID3v2.4)".to_owned()));
    let fresh_riff = RiffFile::read(&out_fresh).unwrap();
    assert_eq!(
        fresh_riff
            .chunks
            .iter()
            .find(|c| c.id == *b"bext")
            .unwrap()
            .payload,
        bext_odd
    );
    assert!(!fresh_riff
        .chunks
        .iter()
        .find(|c| c.id == *b"id3 ")
        .unwrap()
        .payload
        .windows(b"nomayeah.test/priv".len())
        .any(|w| w == b"nomayeah.test/priv"));

    // Source input is never modified.
    assert_eq!(fs::read(&input).unwrap(), source_bytes);
}

// =========================================================================
// 3. MP3 conversion: ID3v2 version policies, unknown frames, patch & artwork
// =========================================================================

#[test]
fn mp3_conversion_supports_tag_patch_id3_versions_unknown_frames_and_artwork_opt() {
    let dir = tempfile::tempdir().unwrap();
    let src_wav = dir.path().join("track.wav");
    let id3_v23 = make_rich_id3v23_bytes(true, None);
    fs::write(
        &src_wav,
        make_wav(&[Chunk {
            id: *b"id3 ",
            payload: id3_v23,
        }]),
    )
    .unwrap();

    let cover_png = inject_png_cabx(&make_png(300, 150, [20, 180, 120, 255]));
    let patch = TagPatch {
        title: FieldPatch::Set("日本語タイトル".to_owned()),
        album: FieldPatch::Set("Spring EP".to_owned()),
        bpm: FieldPatch::Set(132),
        pictures: PicturePatch::ReplaceFront {
            image: ImageInput::Bytes {
                bytes: cover_png,
                mime_type: Some("image/png".to_owned()),
            },
            optimize: Some(ArtworkOptimizeSpec {
                max_dimension: Some(100),
                square_mode: ArtworkSquareMode::Pad,
                target_format: ArtworkTargetFormat::Jpeg,
                jpeg_quality: Some(85),
                strip_c2pa: true,
            }),
        },
        ..TagPatch::default()
    };

    for (policy, expected_container) in [
        (Id3v2VersionPolicy::Preserve, "ID3v2.3"),
        (Id3v2VersionPolicy::V24Utf8, "ID3v2.4"),
        (Id3v2VersionPolicy::V23Utf16, "ID3v2.3"),
    ] {
        let out_mp3 = dir.path().join(format!("out_{policy:?}.mp3"));
        let report = convert(&ConvertJob {
            input: src_wav.clone(),
            output: out_mp3.clone(),
            normalize: None,
            format: cbr_128(),
            copy_metadata: true,
            keep_c2pa: false,
            metadata_patch: Some(patch.clone()),
            metadata_options: OutputMetadataOptions {
                id3v2_version: policy,
                ..OutputMetadataOptions::default()
            },
        })
        .unwrap();

        assert!(report.metadata_written);
        assert!(report.metadata_copied);
        assert!(report.artwork_embedded);
        assert!(report.c2pa_removed);

        let snap = read_metadata(&out_mp3).unwrap();
        assert!(
            snap.diagnostics
                .tag_containers
                .contains(&expected_container.to_owned()),
            "policy {policy:?} expected {expected_container}, got {:?}",
            snap.diagnostics.tag_containers
        );
        assert!(snap.diagnostics.c2pa_locations.is_empty());
        assert_eq!(snap.metadata.title.as_deref(), Some("日本語タイトル"));
        assert_eq!(snap.metadata.artist.as_deref(), Some("Original Artist"));
        assert_eq!(snap.metadata.album.as_deref(), Some("Spring EP"));
        assert_eq!(snap.metadata.bpm, Some(132));
        assert_eq!(snap.metadata.pictures.len(), 1);
        assert_eq!(snap.metadata.pictures[0].mime_type, "image/jpeg");
        assert_eq!(snap.metadata.pictures[0].width, Some(100));
        assert_eq!(snap.metadata.pictures[0].height, Some(100));
        assert!(!snap.metadata.pictures[0].has_c2pa);

        // Unknown frames (`PRIV`, `UFID`, `iTunNORM`, `TIPL`, non-C2PA `GEOB`) survived structurally.
        let mp3_bytes = fs::read(&out_mp3).unwrap();
        let parsed_mp3 =
            MpegFile::read_from(&mut Cursor::new(&mp3_bytes), ParseOptions::new()).unwrap();
        let parsed_id3 = parsed_mp3.id3v2().expect("MP3 ID3v2 tag");
        assert_unknown_frames_survived(parsed_id3);
    }

    // copy_metadata = false + patch: no inherited artist or unknown frames, defaults to ID3v2.4.
    let fresh_mp3 = dir.path().join("fresh.mp3");
    let fresh_report = convert(&ConvertJob {
        input: src_wav.clone(),
        output: fresh_mp3.clone(),
        normalize: None,
        format: cbr_128(),
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: Some(patch),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    assert!(fresh_report.metadata_written);
    assert!(!fresh_report.metadata_copied);
    assert!(fresh_report.artwork_embedded);
    assert!(fresh_report.c2pa_removed);

    let fresh_snap = read_metadata(&fresh_mp3).unwrap();
    assert!(fresh_snap
        .diagnostics
        .tag_containers
        .contains(&"ID3v2.4".to_owned()));
    assert_eq!(fresh_snap.metadata.title.as_deref(), Some("日本語タイトル"));
    assert_eq!(fresh_snap.metadata.artist, None);
    assert!(!fs::read(&fresh_mp3)
        .unwrap()
        .windows(b"nomayeah.test/priv".len())
        .any(|w| w == b"nomayeah.test/priv"));

    // Bare WAV + copy_metadata = true + metadata_patch = None -> no empty ID3 header.
    let bare_wav = dir.path().join("bare.wav");
    fs::write(&bare_wav, make_wav(&[])).unwrap();
    let bare_mp3 = dir.path().join("bare.mp3");
    let bare_report = convert(&ConvertJob {
        input: bare_wav,
        output: bare_mp3.clone(),
        normalize: None,
        format: cbr_128(),
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    assert!(!bare_report.metadata_written);
    assert!(!bare_report.metadata_copied);
    assert!(!bare_report.artwork_embedded);
    assert_ne!(&fs::read(&bare_mp3).unwrap()[..3], b"ID3");
}

// =========================================================================
// 4. OGG conversion: lightweight default None vs TextOnly vs Full
// =========================================================================

#[test]
fn ogg_conversion_protects_lightweight_default_and_supports_text_only_and_full() {
    let dir = tempfile::tempdir().unwrap();
    let inherited_c2pa_png = inject_png_cabx(&make_png(120, 120, [90, 40, 200, 255]));
    let src_wav = dir.path().join("bgm.wav");
    fs::write(
        &src_wav,
        make_wav(&[Chunk {
            id: *b"id3 ",
            payload: make_rich_id3v23_bytes(true, Some(inherited_c2pa_png.clone())),
        }]),
    )
    .unwrap();

    let patch = TagPatch {
        album: FieldPatch::Set("Ambient BGM".to_owned()),
        genre: FieldPatch::Set("Ambient".to_owned()),
        custom: BTreeMap::from([("LOOP".to_owned(), FieldPatch::Set(vec!["true".to_owned()]))]),
        ..TagPatch::default()
    };

    // 1. Default OggMetadataMode::None: zero tags, zero pictures, minimal file size.
    let out_none = dir.path().join("bgm.none.ogg");
    let rep_none = convert(&ConvertJob {
        input: src_wav.clone(),
        output: out_none.clone(),
        normalize: None,
        format: ogg_q3(),
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: Some(patch.clone()),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    assert!(!rep_none.metadata_written);
    assert!(!rep_none.metadata_copied);
    assert!(!rep_none.artwork_embedded);
    assert!(!rep_none.c2pa_removed);
    let snap_none = read_metadata(&out_none).unwrap();
    assert!(snap_none.metadata.is_empty());

    // 2. OggMetadataMode::TextOnly: writes Vorbis comments, excludes pictures.
    let out_text = dir.path().join("bgm.text.ogg");
    let rep_text = convert(&ConvertJob {
        input: src_wav.clone(),
        output: out_text.clone(),
        normalize: None,
        format: ogg_q3(),
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: Some(patch.clone()),
        metadata_options: OutputMetadataOptions {
            ogg_metadata_mode: OggMetadataMode::TextOnly,
            ..OutputMetadataOptions::default()
        },
    })
    .unwrap();
    assert!(rep_text.metadata_written);
    assert!(rep_text.metadata_copied);
    assert!(!rep_text.artwork_embedded);
    assert!(!rep_text.c2pa_removed);
    let snap_text = read_metadata(&out_text).unwrap();
    assert_eq!(snap_text.metadata.title.as_deref(), Some("Original Title"));
    assert_eq!(snap_text.metadata.album.as_deref(), Some("Ambient BGM"));
    assert_eq!(snap_text.metadata.genre.as_deref(), Some("Ambient"));
    assert_eq!(
        snap_text.metadata.custom.get("LOOP"),
        Some(&vec!["true".to_owned()])
    );
    assert!(snap_text.metadata.pictures.is_empty());

    // 3. OggMetadataMode::Full (keep_c2pa = false): writes text + inherited artwork with C2PA stripped.
    let out_full = dir.path().join("bgm.full.ogg");
    let rep_full = convert(&ConvertJob {
        input: src_wav.clone(),
        output: out_full.clone(),
        normalize: None,
        format: ogg_q3(),
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: Some(patch.clone()),
        metadata_options: OutputMetadataOptions {
            ogg_metadata_mode: OggMetadataMode::Full,
            ..OutputMetadataOptions::default()
        },
    })
    .unwrap();
    assert!(rep_full.metadata_written);
    assert!(rep_full.metadata_copied);
    assert!(rep_full.artwork_embedded);
    assert!(
        rep_full.c2pa_removed,
        "inherited APIC C2PA stripped before OGG Full embedding must be reported"
    );
    let snap_full = read_metadata(&out_full).unwrap();
    assert_eq!(snap_full.metadata.title.as_deref(), Some("Original Title"));
    assert_eq!(snap_full.metadata.album.as_deref(), Some("Ambient BGM"));
    assert_eq!(snap_full.metadata.pictures.len(), 1);
    assert!(!snap_full.metadata.pictures[0].has_c2pa);
    assert!(snap_full.diagnostics.c2pa_locations.is_empty());
    assert!(rep_full.output_size_bytes > rep_none.output_size_bytes);

    // 4. OggMetadataMode::Full (keep_c2pa = true): preserves inherited PNG C2PA verbatim.
    let out_keep = dir.path().join("bgm.keep.ogg");
    let rep_keep = convert(&ConvertJob {
        input: src_wav.clone(),
        output: out_keep.clone(),
        normalize: None,
        format: ogg_q3(),
        copy_metadata: true,
        keep_c2pa: true,
        metadata_patch: Some(patch),
        metadata_options: OutputMetadataOptions {
            ogg_metadata_mode: OggMetadataMode::Full,
            ..OutputMetadataOptions::default()
        },
    })
    .unwrap();
    assert!(!rep_keep.c2pa_removed);
    let snap_keep = read_metadata(&out_keep).unwrap();
    assert_eq!(snap_keep.metadata.pictures.len(), 1);
    assert!(snap_keep.metadata.pictures[0].has_c2pa);
    assert_eq!(
        snap_keep.metadata.pictures[0].raw_bytes.as_deref(),
        Some(inherited_c2pa_png.as_slice())
    );

    // Verify VorbisDecoder decodes every OGG cleanly.
    for path in [&out_none, &out_text, &out_full, &out_keep] {
        let bytes = fs::read(path).unwrap();
        let mut decoder = vorbis_rs::VorbisDecoder::new(Cursor::new(&bytes)).unwrap();
        let mut frames = 0_usize;
        while let Some(block) = decoder.decode_audio_block().unwrap() {
            frames += block.samples()[0].len();
        }
        assert!(frames > 35_000, "unexpected decoded frames: {frames}");
    }
}

// =========================================================================
// 5. Attached PNG / JPEG / WebP artwork C2PA stripping across all formats
// =========================================================================

#[test]
fn attached_png_jpeg_and_webp_c2pa_is_stripped_across_wav_mp3_ogg_and_flac() {
    let dir = tempfile::tempdir().unwrap();
    let src_wav = dir.path().join("clean_src.wav");
    fs::write(&src_wav, make_wav(&[])).unwrap();

    let clean_png = make_png(64, 64, [10, 20, 30, 255]);
    let dirty_png = inject_png_cabx(&clean_png);

    let clean_jpeg = make_jpeg(64, 64, [40, 80, 120]);
    let dirty_jpeg = inject_jpeg_c2pa_app11(&clean_jpeg);

    let dirty_webp = make_webp_with_c2pa(64, 64, [200, 150, 50, 255]);
    let webp_path = dir.path().join("cover.webp");
    fs::write(&webp_path, &dirty_webp).unwrap();

    let cases: Vec<(&str, ImageInput, Option<&[u8]>, &str)> = vec![
        (
            "png",
            ImageInput::Bytes {
                bytes: dirty_png,
                mime_type: Some("image/png".to_owned()),
            },
            Some(&clean_png),
            "image/png",
        ),
        (
            "jpeg",
            ImageInput::Base64 {
                base64: base64::engine::general_purpose::STANDARD.encode(&dirty_jpeg),
                mime_type: "image/jpeg".to_owned(),
            },
            Some(&clean_jpeg),
            "image/jpeg",
        ),
        (
            "webp",
            ImageInput::Path { path: webp_path },
            None, // WebP is transcoded to PNG for universal container embedding.
            "image/png",
        ),
    ];

    for (label, image_input, expected_exact_bytes, expected_mime) in cases {
        let patch = TagPatch {
            title: FieldPatch::Set(format!("Artwork {label}")),
            pictures: PicturePatch::ReplaceFront {
                image: image_input,
                optimize: None,
            },
            ..TagPatch::default()
        };

        for (ext, format, options) in [
            ("wav", OutputFormat::Wav, OutputMetadataOptions::default()),
            ("mp3", cbr_128(), OutputMetadataOptions::default()),
            (
                "ogg",
                ogg_q3(),
                OutputMetadataOptions {
                    ogg_metadata_mode: OggMetadataMode::Full,
                    ..OutputMetadataOptions::default()
                },
            ),
            ("flac", OutputFormat::Flac, OutputMetadataOptions::default()),
        ] {
            let out = dir.path().join(format!("art_{label}.{ext}"));
            let report = convert(&ConvertJob {
                input: src_wav.clone(),
                output: out.clone(),
                normalize: None,
                format,
                copy_metadata: false,
                keep_c2pa: false,
                metadata_patch: Some(patch.clone()),
                metadata_options: options,
            })
            .unwrap();
            assert!(report.c2pa_removed, "{label}/{ext}: c2pa_removed expected");
            assert!(report.artwork_embedded, "{label}/{ext}: artwork_embedded");
            assert!(report.metadata_written, "{label}/{ext}: metadata_written");

            let snap = read_metadata(&out).unwrap();
            assert!(
                snap.diagnostics.c2pa_locations.is_empty(),
                "{label}/{ext}: unexpected residual c2pa: {:?}",
                snap.diagnostics.c2pa_locations
            );
            assert_eq!(snap.metadata.pictures.len(), 1);
            assert!(!snap.metadata.pictures[0].has_c2pa);
            assert_eq!(snap.metadata.pictures[0].mime_type, expected_mime);
            assert_eq!(snap.metadata.pictures[0].width, Some(64));
            assert_eq!(snap.metadata.pictures[0].height, Some(64));
            if let Some(expected_bytes) = expected_exact_bytes {
                assert_eq!(
                    snap.metadata.pictures[0].raw_bytes.as_deref(),
                    Some(expected_bytes),
                    "{label}/{ext}: pixel bytes must survive without generational re-encoding"
                );
            }
        }
    }
}

// =========================================================================
// 6. Patch composition priority, batch preview, and template output planning
// =========================================================================

#[test]
fn conversion_patch_priority_actions_preview_and_template_output_planning() {
    let dir = tempfile::tempdir().unwrap();
    let inputs: Vec<_> = ["01 - Opening.wav", "02 - Interlude.wav", "03 - Finale.wav"]
        .into_iter()
        .map(|name| {
            let p = dir.path().join(name);
            fs::write(
                &p,
                make_wav(&[make_list_info_chunk(&[(b"IART", b"Source Artist\0")])]),
            )
            .unwrap();
            p
        })
        .collect();

    let cover_png = inject_png_cabx(&make_png(240, 120, [10, 120, 240, 255]));
    let actions = vec![
        TagAction::FilenameToTag {
            pattern: "%track% - %title%".to_owned(),
            overwrite_existing: true,
        },
        TagAction::AutoNumber {
            start: 1,
            set_total: true,
            reset_per_directory: false,
            reset_per_disc: false,
            disc_number: None,
            disc_total: None,
        },
    ];
    let batch_patch = TagPatch {
        artist: FieldPatch::Set("Nayu".to_owned()),
        album: FieldPatch::Set("Winter EP".to_owned()),
        date: FieldPatch::Set("2026".to_owned()),
        pictures: PicturePatch::ReplaceFront {
            image: ImageInput::Bytes {
                bytes: cover_png,
                mime_type: Some("image/png".to_owned()),
            },
            optimize: Some(ArtworkOptimizeSpec {
                max_dimension: Some(100),
                square_mode: ArtworkSquareMode::CropCenter,
                target_format: ArtworkTargetFormat::Jpeg,
                jpeg_quality: Some(85),
                strip_c2pa: true,
            }),
        },
        ..TagPatch::default()
    };
    let track2_override = TagPatch {
        artist: FieldPatch::Set("Guest Artist".to_owned()),
        custom: BTreeMap::from([("ROLE".to_owned(), FieldPatch::Set(vec!["Solo".to_owned()]))]),
        ..TagPatch::default()
    };
    let overrides = vec![None, Some(track2_override), None];
    let options = OutputMetadataOptions {
        ogg_metadata_mode: OggMetadataMode::Full,
        ..OutputMetadataOptions::default()
    };

    // Priority check via `compose_conversion_patch`: file_override > batch_patch > action_patch.
    assert!(compose_conversion_patch(None, None, None).is_none());
    let composed = compose_conversion_patch(
        Some(&TagPatch {
            title: FieldPatch::Set("FromAction".to_owned()),
            artist: FieldPatch::Set("ActionArtist".to_owned()),
            ..TagPatch::default()
        }),
        Some(&TagPatch {
            artist: FieldPatch::Set("BatchArtist".to_owned()),
            album: FieldPatch::Set("BatchAlbum".to_owned()),
            ..TagPatch::default()
        }),
        Some(&TagPatch {
            artist: FieldPatch::Set("OverrideArtist".to_owned()),
            ..TagPatch::default()
        }),
    )
    .unwrap();
    assert_eq!(composed.title, FieldPatch::Set("FromAction".to_owned()));
    assert_eq!(
        composed.artist,
        FieldPatch::Set("OverrideArtist".to_owned())
    );
    assert_eq!(composed.album, FieldPatch::Set("BatchAlbum".to_owned()));

    // Preview via `plan_conversion_metadata` (non-destructive).
    let planned_meta = plan_conversion_metadata(
        &inputs,
        OutputFormatKind::Mp3,
        true,
        false,
        &actions,
        Some(&batch_patch),
        &overrides,
        &options,
    )
    .unwrap();
    assert_eq!(planned_meta.len(), 3);
    assert_eq!(
        planned_meta[0].resolved_metadata.title.as_deref(),
        Some("Opening")
    );
    assert_eq!(
        planned_meta[0].resolved_metadata.artist.as_deref(),
        Some("Nayu")
    );
    assert_eq!(planned_meta[0].resolved_metadata.track_number, Some(1));
    assert_eq!(planned_meta[0].resolved_metadata.track_total, Some(3));
    assert_eq!(
        planned_meta[1].resolved_metadata.artist.as_deref(),
        Some("Guest Artist")
    );
    assert_eq!(
        planned_meta[1].resolved_metadata.custom.get("ROLE"),
        Some(&vec!["Solo".to_owned()])
    );
    assert!(planned_meta[0]
        .diff
        .c2pa_removals
        .iter()
        .any(|loc| loc.contains("png_cabx")));
    assert!(planned_meta[0].diff.pictures_changed);

    // Plan template-formatted MP3 output paths from the resolved metadata.
    let template = Template::parse("$num(%track%,2) - %artist% - %title%").unwrap();
    let resolved_list: Vec<_> = planned_meta
        .iter()
        .map(|p| p.resolved_metadata.clone())
        .collect();
    let planned_paths = plan_outputs_with_template(
        &inputs,
        OutputFormatKind::Mp3,
        false,
        Some(&template),
        Some(&resolved_list),
        "_",
    )
    .unwrap();
    let names: Vec<_> = planned_paths
        .iter()
        .map(|p| p.output.file_name().unwrap().to_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        names,
        [
            "01 - Nayu - Opening.mp3",
            "02 - Guest Artist - Interlude.mp3",
            "03 - Nayu - Finale.mp3",
        ]
    );

    // Execute every planned MP3 job and read back tags + optimized 100x100 JPEG artwork.
    for (path_plan, meta_plan) in planned_paths.iter().zip(&planned_meta) {
        let report = convert(&ConvertJob {
            input: path_plan.input.clone(),
            output: path_plan.output.clone(),
            normalize: Some(NormalizeConfig::default()),
            format: cbr_128(),
            copy_metadata: true,
            keep_c2pa: false,
            metadata_patch: meta_plan.effective_patch.clone(),
            metadata_options: options,
        })
        .unwrap();
        assert!(report.metadata_written);
        assert!(report.artwork_embedded);
        assert!(report.c2pa_removed);

        let snap = read_metadata(&path_plan.output).unwrap();
        assert_eq!(snap.metadata.title, meta_plan.resolved_metadata.title);
        assert_eq!(snap.metadata.artist, meta_plan.resolved_metadata.artist);
        assert_eq!(snap.metadata.album.as_deref(), Some("Winter EP"));
        assert_eq!(
            snap.metadata.track_number,
            meta_plan.resolved_metadata.track_number
        );
        assert_eq!(snap.metadata.track_total, Some(3));
        assert_eq!(snap.metadata.pictures.len(), 1);
        assert_eq!(snap.metadata.pictures[0].width, Some(100));
        assert_eq!(snap.metadata.pictures[0].height, Some(100));
        assert_eq!(snap.metadata.pictures[0].mime_type, "image/jpeg");
        assert!(!snap.metadata.pictures[0].has_c2pa);
    }
}

// =========================================================================
// 7. Silence normalization invariance (§6.1)
// =========================================================================

#[test]
fn normalize_with_metadata_patch_produces_identical_audio_data_and_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("tone.wav");
    fs::write(&input, make_wav(&[])).unwrap();

    let cfg = NormalizeConfig::default();
    let out_plain = dir.path().join("tone.plain.wav");
    let out_tagged = dir.path().join("tone.tagged.wav");

    let rep_plain = convert(&ConvertJob {
        input: input.clone(),
        output: out_plain.clone(),
        normalize: Some(cfg),
        format: OutputFormat::Wav,
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();

    let rep_tagged = convert(&ConvertJob {
        input: input.clone(),
        output: out_tagged.clone(),
        normalize: Some(cfg),
        format: OutputFormat::Wav,
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: Some(TagPatch {
            title: FieldPatch::Set("Normalized Track".to_owned()),
            artist: FieldPatch::Set("Nayu".to_owned()),
            pictures: PicturePatch::ReplaceFront {
                image: ImageInput::Bytes {
                    bytes: make_png(64, 64, [255, 128, 0, 255]),
                    mime_type: Some("image/png".to_owned()),
                },
                optimize: None,
            },
            ..TagPatch::default()
        }),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();

    assert_eq!(
        rep_tagged.detected_head_silence_ms,
        rep_plain.detected_head_silence_ms
    );
    assert_eq!(
        rep_tagged.detected_tail_silence_ms,
        rep_plain.detected_tail_silence_ms
    );
    assert_eq!(
        rep_tagged.resulting_duration_ms,
        rep_plain.resulting_duration_ms
    );
    assert_eq!(rep_tagged.fade_out_applied, rep_plain.fade_out_applied);

    let plain_riff = RiffFile::read(&out_plain).unwrap();
    let tagged_riff = RiffFile::read(&out_tagged).unwrap();
    let plain_data = &plain_riff.chunks[plain_riff.data_chunk_index().unwrap()].payload;
    let tagged_data = &tagged_riff.chunks[tagged_riff.data_chunk_index().unwrap()].payload;
    assert_eq!(
        tagged_data, plain_data,
        "WAV PCM sample bytes must be 100% invariant under metadata patching"
    );
}

// =========================================================================
// 8. Fail-closed validation & no-clobber on artwork errors
// =========================================================================

#[test]
fn conversion_rejects_invalid_artwork_without_creating_output_files() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("src.wav");
    fs::write(&input, make_wav(&[])).unwrap();

    // 1. Corrupt image bytes.
    let out_corrupt = dir.path().join("corrupt.mp3");
    let err = convert(&ConvertJob {
        input: input.clone(),
        output: out_corrupt.clone(),
        normalize: None,
        format: cbr_128(),
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: Some(TagPatch {
            pictures: PicturePatch::ReplaceFront {
                image: ImageInput::Bytes {
                    bytes: b"not-a-valid-image".to_vec(),
                    mime_type: None,
                },
                optimize: None,
            },
            ..TagPatch::default()
        }),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap_err();
    assert_eq!(err.code(), "unsupported_image_format");
    assert_eq!(err.stage(), "artwork");
    assert!(!out_corrupt.exists());

    // 2. Oversized image payload (> 32 MiB).
    let out_huge = dir.path().join("huge.wav");
    let err = convert(&ConvertJob {
        input: input.clone(),
        output: out_huge.clone(),
        normalize: None,
        format: OutputFormat::Wav,
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: Some(TagPatch {
            pictures: PicturePatch::ReplaceFront {
                image: ImageInput::Bytes {
                    bytes: vec![0_u8; MAX_ARTWORK_BYTES + 1],
                    mime_type: None,
                },
                optimize: None,
            },
            ..TagPatch::default()
        }),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap_err();
    assert_eq!(err.code(), "image_too_large");
    assert_eq!(err.stage(), "artwork");
    assert!(!out_huge.exists());

    // 3. Unsafe artwork path (traversal / unsupported extension).
    let txt_path = dir.path().join("bad.txt");
    fs::write(&txt_path, b"not an image").unwrap();
    let out_bad_ext = dir.path().join("bad_ext.wav");
    let err = convert(&ConvertJob {
        input: input.clone(),
        output: out_bad_ext.clone(),
        normalize: None,
        format: OutputFormat::Wav,
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: Some(TagPatch {
            pictures: PicturePatch::ReplaceFront {
                image: ImageInput::Path { path: txt_path },
                optimize: None,
            },
            ..TagPatch::default()
        }),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap_err();
    assert_eq!(err.code(), "unsupported_image_format");
    assert!(!out_bad_ext.exists());

    let out_traversal = dir.path().join("traversal.wav");
    let err = convert(&ConvertJob {
        input: input.clone(),
        output: out_traversal.clone(),
        normalize: None,
        format: OutputFormat::Wav,
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: Some(TagPatch {
            pictures: PicturePatch::ReplaceFront {
                image: ImageInput::Path {
                    path: dir.path().join("..").join("cover.png"),
                },
                optimize: None,
            },
            ..TagPatch::default()
        }),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap_err();
    assert!(matches!(err, AppError::InvalidPath { .. }));
    assert!(!out_traversal.exists());

    // 4. Existing destination file is never overwritten even when metadata_patch is set.
    let existing = dir.path().join("protected.ogg");
    fs::write(&existing, b"keep-me").unwrap();
    let err = convert(&ConvertJob {
        input,
        output: existing.clone(),
        normalize: None,
        format: ogg_q3(),
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: Some(TagPatch {
            title: FieldPatch::Set("Blocked".to_owned()),
            ..TagPatch::default()
        }),
        metadata_options: OutputMetadataOptions {
            ogg_metadata_mode: OggMetadataMode::TextOnly,
            ..OutputMetadataOptions::default()
        },
    })
    .unwrap_err();
    assert!(matches!(err, AppError::OutputConflict(_)));
    assert_eq!(fs::read(&existing).unwrap(), b"keep-me");
}

// =========================================================================
// 9. Session + Worker E2E with batch/per-file metadata patches & OGG Full
// =========================================================================

#[test]
fn session_worker_applies_metadata_patches_and_options_across_wav_mp3_and_ogg() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use wav_silence_normalizer_lib::selection;
    use wav_silence_normalizer_lib::session::worker::Worker;
    use wav_silence_normalizer_lib::session::{
        Command, FormatSet, Phase, Session, Settings, Status,
    };

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("ep_track.wav");
    fs::write(
        &input,
        make_wav(&[make_list_info_chunk(&[(b"INAM", b"Raw Stem\0")])]),
    )
    .unwrap();

    let (wake, wakeups) = mpsc::channel();
    let worker = Worker::spawn(move || {
        let _ = wake.send(());
    });
    let mut session = Session::default();

    let sel = selection::resolve(std::slice::from_ref(&input));
    assert!(sel.issues.is_empty());
    session.apply(Command::Add(sel.items, sel.issues));
    let entry_id = session.files[0].id;

    session.apply(Command::SetBatchMetadataPatch(Box::new(TagPatch {
        album: FieldPatch::Set("Live Session".to_owned()),
        artist: FieldPatch::Set("Nayu".to_owned()),
        pictures: PicturePatch::ReplaceFront {
            image: ImageInput::Bytes {
                bytes: inject_png_cabx(&make_png(160, 160, [30, 140, 210, 255])),
                mime_type: Some("image/png".to_owned()),
            },
            optimize: Some(ArtworkOptimizeSpec {
                max_dimension: Some(80),
                square_mode: ArtworkSquareMode::None,
                target_format: ArtworkTargetFormat::Jpeg,
                jpeg_quality: Some(85),
                strip_c2pa: true,
            }),
        },
        ..TagPatch::default()
    })));
    session.apply(Command::SetFileMetadataOverride(
        entry_id,
        Some(Box::new(TagPatch {
            title: FieldPatch::Set("Overridden Title".to_owned()),
            ..TagPatch::default()
        })),
    ));

    let settings = Settings {
        formats: FormatSet::only(OutputFormatKind::Wav)
            .with(OutputFormatKind::Mp3)
            .with(OutputFormatKind::Ogg)
            .with(OutputFormatKind::Flac),
        metadata_options: OutputMetadataOptions {
            wav_tag_policy: WavTagPolicy::Id3AndListInfoSync,
            id3v2_version: Id3v2VersionPolicy::V23Utf16,
            ogg_metadata_mode: OggMetadataMode::Full,
        },
        ..Settings::default()
    };

    let mut run_step = |cmd: Command, done: fn(&Session) -> bool| {
        for effect in session.apply(cmd) {
            worker.execute(effect);
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done(&session) {
            let left = deadline.saturating_duration_since(Instant::now());
            wakeups.recv_timeout(left).expect("worker stalled");
            while let Some(event) = worker.try_recv() {
                for effect in session.apply(event) {
                    worker.execute(effect);
                }
            }
        }
    };

    run_step(Command::ProcessAll(settings.clone()), |s| {
        matches!(s.phase, Phase::Ready(_))
    });
    run_step(Command::ProcessAll(settings), |s| {
        matches!(s.phase, Phase::Idle)
    });

    assert_eq!(session.files.len(), 4);
    for file in &session.files {
        let Status::Done(report) = &file.status else {
            panic!("expected Done, got {:?}", file.status);
        };
        assert!(report.metadata_written);
        assert!(report.artwork_embedded);
        assert!(report.c2pa_removed);

        let snap = read_metadata(std::path::Path::new(&report.output_path)).unwrap();
        assert_eq!(snap.metadata.title.as_deref(), Some("Overridden Title"));
        assert_eq!(snap.metadata.artist.as_deref(), Some("Nayu"));
        assert_eq!(snap.metadata.album.as_deref(), Some("Live Session"));
        assert_eq!(snap.metadata.pictures.len(), 1);
        assert_eq!(snap.metadata.pictures[0].width, Some(80));
        assert_eq!(snap.metadata.pictures[0].height, Some(80));
        assert_eq!(snap.metadata.pictures[0].mime_type, "image/jpeg");
        assert!(!snap.metadata.pictures[0].has_c2pa);
        assert!(snap.diagnostics.c2pa_locations.is_empty());
    }

    // Confirm MP3 used the requested ID3v2.3 UTF-16 policy.
    let mp3_snap = read_metadata(&dir.path().join("ep_track.nomayeah.mp3")).unwrap();
    assert!(mp3_snap
        .diagnostics
        .tag_containers
        .contains(&"ID3v2.3".to_owned()));

    // Confirm FLAC contains native VORBIS_COMMENT + PICTURE blocks and decodes losslessly.
    let flac_path = dir.path().join("ep_track.nomayeah.flac");
    let flac_snap = read_metadata(&flac_path).unwrap();
    assert!(flac_snap
        .diagnostics
        .tag_containers
        .contains(&"FLAC VORBIS_COMMENT".to_owned()));
    assert!(flac_snap
        .diagnostics
        .tag_containers
        .contains(&"FLAC PICTURE".to_owned()));
    let mut reader = claxon::FlacReader::open(&flac_path).unwrap();
    assert_eq!(reader.streaminfo().sample_rate, 44_100);
    assert_eq!(reader.streaminfo().channels, 2);
    assert_eq!(reader.streaminfo().bits_per_sample, 16);
    assert!(reader.samples().all(|s| s.is_ok()));
}

// =========================================================================
// 10. SyncWavTags action + Id3Only + OGG ReplaceFront C2PA precision
// =========================================================================

#[test]
fn sync_wav_tags_action_id3_only_policy_and_ogg_replace_front_c2pa_accuracy() {
    let dir = tempfile::tempdir().unwrap();
    let dirty_png = inject_png_cabx(&make_png(64, 64, [200, 30, 30, 255]));
    let clean_png = make_png(64, 64, [30, 200, 30, 255]);

    // Mismatched WAV: ID3 says "Original Title", LIST/INFO says "Stale INFO Title".
    let src_wav = dir.path().join("mismatch.wav");
    fs::write(
        &src_wav,
        make_wav(&[
            make_list_info_chunk(&[
                (b"INAM", b"Stale INFO Title\0"),
                (b"IART", b"Original Artist\0"),
            ]),
            Chunk {
                id: *b"id3 ",
                payload: make_rich_id3v23_bytes(false, Some(dirty_png)),
            },
        ]),
    )
    .unwrap();

    let before_snap = read_metadata(&src_wav).unwrap();
    assert_eq!(before_snap.diagnostics.wav_sync_mismatches, vec!["title"]);

    // 1. SyncWavTags action via plan_conversion_metadata forces Stage 4 WAV sync.
    let planned = plan_conversion_metadata(
        std::slice::from_ref(&src_wav),
        OutputFormatKind::Wav,
        true,
        false,
        &[TagAction::SyncWavTags],
        None,
        &[],
        &OutputMetadataOptions::default(),
    )
    .unwrap();
    assert!(
        planned[0].effective_patch.is_some(),
        "SyncWavTags must opt out of the WAV bypass so id3 and LIST/INFO synchronize"
    );

    let synced_wav = dir.path().join("synced.wav");
    convert(&ConvertJob {
        input: src_wav.clone(),
        output: synced_wav.clone(),
        normalize: None,
        format: OutputFormat::Wav,
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: planned[0].effective_patch.clone(),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    let synced_snap = read_metadata(&synced_wav).unwrap();
    assert!(synced_snap.diagnostics.wav_sync_mismatches.is_empty());
    assert_eq!(
        synced_snap.metadata.title.as_deref(),
        Some("Original Title")
    );

    // 2. WavTagPolicy::Id3Only updates ID3 while leaving existing LIST/INFO untouched.
    let id3_only_wav = dir.path().join("id3_only.wav");
    convert(&ConvertJob {
        input: src_wav.clone(),
        output: id3_only_wav.clone(),
        normalize: None,
        format: OutputFormat::Wav,
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: Some(TagPatch {
            title: FieldPatch::Set("Only ID3 Changed".to_owned()),
            ..TagPatch::default()
        }),
        metadata_options: OutputMetadataOptions {
            wav_tag_policy: WavTagPolicy::Id3Only,
            ..OutputMetadataOptions::default()
        },
    })
    .unwrap();
    let id3_only_snap = read_metadata(&id3_only_wav).unwrap();
    assert_eq!(
        id3_only_snap.metadata.title.as_deref(),
        Some("Only ID3 Changed")
    );
    assert_eq!(id3_only_snap.diagnostics.wav_sync_mismatches, vec!["title"]);

    // 3. OGG Full with ReplaceFront(clean_png): source C2PA CoverFront was replaced,
    //    not inherited, so `c2pa_removed` must be `false`.
    let ogg_replaced = dir.path().join("replaced.ogg");
    let rep = convert(&ConvertJob {
        input: src_wav,
        output: ogg_replaced.clone(),
        normalize: None,
        format: ogg_q3(),
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: Some(TagPatch {
            pictures: PicturePatch::ReplaceFront {
                image: ImageInput::Bytes {
                    bytes: clean_png.clone(),
                    mime_type: Some("image/png".to_owned()),
                },
                optimize: None,
            },
            ..TagPatch::default()
        }),
        metadata_options: OutputMetadataOptions {
            ogg_metadata_mode: OggMetadataMode::Full,
            ..OutputMetadataOptions::default()
        },
    })
    .unwrap();
    assert!(!rep.c2pa_removed);
    assert!(rep.artwork_embedded);
    let ogg_snap = read_metadata(&ogg_replaced).unwrap();
    assert_eq!(
        ogg_snap.metadata.pictures[0].raw_bytes.as_deref(),
        Some(clean_png.as_slice())
    );
}

// =========================================================================
// 11. FLAC conversion metadata planning, ReplaceFront C2PA precision, and
//     copy_metadata=false clean export
// =========================================================================

#[test]
fn flac_conversion_plans_diffs_handles_copy_metadata_false_and_replace_front_c2pa() {
    let dir = tempfile::tempdir().unwrap();
    let dirty_png = inject_png_cabx(&make_png(64, 64, [200, 30, 30, 255]));
    let clean_png = make_png(64, 64, [30, 200, 30, 255]);

    let src_wav = dir.path().join("source.wav");
    fs::write(
        &src_wav,
        make_wav(&[Chunk {
            id: *b"id3 ",
            payload: make_rich_id3v23_bytes(false, Some(dirty_png)),
        }]),
    )
    .unwrap();

    // 1. plan_conversion_metadata previews FLAC field diff and C2PA removal cleanly.
    let batch_patch = TagPatch {
        album: FieldPatch::Set("FLAC Archive".to_owned()),
        ..TagPatch::default()
    };
    let planned = plan_conversion_metadata(
        std::slice::from_ref(&src_wav),
        OutputFormatKind::Flac,
        true,
        false,
        &[],
        Some(&batch_patch),
        &[],
        &OutputMetadataOptions::default(),
    )
    .unwrap();
    assert_eq!(planned.len(), 1);
    assert_eq!(
        planned[0].resolved_metadata.title.as_deref(),
        Some("Original Title")
    );
    assert_eq!(
        planned[0].resolved_metadata.album.as_deref(),
        Some("FLAC Archive")
    );
    assert!(planned[0]
        .diff
        .c2pa_removals
        .iter()
        .any(|c| c == "picture[0]:png_cabx"));

    // 2. ReplaceFront(clean_png) replaces the C2PA cover rather than inheriting it -> c2pa_removed == false.
    let flac_replaced = dir.path().join("replaced.flac");
    let rep = convert(&ConvertJob {
        input: src_wav.clone(),
        output: flac_replaced.clone(),
        normalize: None,
        format: OutputFormat::Flac,
        copy_metadata: true,
        keep_c2pa: false,
        metadata_patch: Some(TagPatch {
            pictures: PicturePatch::ReplaceFront {
                image: ImageInput::Bytes {
                    bytes: clean_png.clone(),
                    mime_type: Some("image/png".to_owned()),
                },
                optimize: None,
            },
            ..TagPatch::default()
        }),
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    assert!(!rep.c2pa_removed);
    assert!(rep.metadata_copied);
    assert!(rep.metadata_written);
    assert!(rep.artwork_embedded);
    let flac_snap = read_metadata(&flac_replaced).unwrap();
    assert_eq!(flac_snap.metadata.title.as_deref(), Some("Original Title"));
    assert_eq!(
        flac_snap.metadata.pictures[0].raw_bytes.as_deref(),
        Some(clean_png.as_slice())
    );

    // 3. copy_metadata=false with no patch produces a clean tagless FLAC with PADDING.
    let flac_bare = dir.path().join("bare.flac");
    let bare_rep = convert(&ConvertJob {
        input: src_wav,
        output: flac_bare.clone(),
        normalize: None,
        format: OutputFormat::Flac,
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    assert!(!bare_rep.metadata_copied);
    assert!(!bare_rep.metadata_written);
    assert!(!bare_rep.artwork_embedded);
    assert!(!bare_rep.c2pa_removed);
    let bare_snap = read_metadata(&flac_bare).unwrap();
    assert!(bare_snap.metadata.is_empty());
    assert!(bare_snap.diagnostics.tag_containers.is_empty());
}
