//! Comprehensive round-trip, byte-exact, unknown-frame preservation, C2PA, and
//! property-based tests for the WAV / MP3 / OGG / FLAC metadata codecs.

use std::collections::BTreeMap;
use std::io::Cursor;

use lofty::ape::{ApeItem, ApeTag};
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::AudioFile as _;
use lofty::flac::FlacFile;
use lofty::id3::v1::Id3v1Tag;
use lofty::id3::v2::{
    BinaryFrame, CommentFrame, Frame, FrameId, GeneralEncapsulatedObject, Id3v2Tag, KeyValueFrame,
    PopularimeterFrame, PrivateFrame, RelativeVolumeAdjustmentFrame, TextInformationFrame,
    UniqueFileIdentifierFrame, UnsynchronizedTextFrame,
};
use lofty::mpeg::MpegFile;
use lofty::ogg::VorbisFile;
use lofty::picture::{MimeType, Picture, PictureInformation, PictureType};
use lofty::tag::{ItemValue, TagExt as _};
use lofty::TextEncoding;
use proptest::prelude::*;

use crate::audio::c2pa::tests::{clean_png, id3_tag_with_c2pa, jumbf_store, png_with_c2pa};
use crate::audio::mp3::{encode_pcm_chunk_to_mp3, Mp3BitrateMode, Mp3CbrKbps, Mp3Config};
use crate::audio::ogg::encode_pcm_chunk_to_ogg;
use crate::audio::riff::{Chunk, FmtInfo, RiffFile};
use crate::metadata::artwork::tests::{make_test_jpeg, make_test_png};
use crate::metadata::codec::{flac, mp3, ogg, read_metadata, wav, write_metadata};
use crate::metadata::model::{
    sha256_hex, AudioFormat, FieldPatch, Id3v1Policy, Id3v2VersionPolicy, ImageInput,
    MetadataWriteOptions, OggMetadataMode, PictureKind, PicturePatch, PictureSlot, TagPatch,
    TrackMetadata, WavTagPolicy,
};
use crate::metadata::{apply_tag_patch, artwork};

// =========================================================================
// Synthetic audio container builders (pure Rust, no checked-in binary blobs)
// =========================================================================

fn pcm16_stereo_fmt_payload(sample_rate: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(16);
    p.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    p.extend_from_slice(&2_u16.to_le_bytes()); // stereo
    p.extend_from_slice(&sample_rate.to_le_bytes());
    p.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    p.extend_from_slice(&4_u16.to_le_bytes()); // block_align
    p.extend_from_slice(&16_u16.to_le_bytes()); // bits_per_sample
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

fn make_minimal_wav_bytes(extra_chunks: &[Chunk]) -> Vec<u8> {
    let sample_rate = 44_100_u32;
    let mut chunks = vec![Chunk {
        id: *b"fmt ",
        payload: pcm16_stereo_fmt_payload(sample_rate),
    }];
    chunks.extend(extra_chunks.iter().cloned());
    chunks.push(Chunk {
        id: *b"data",
        payload: pcm16_stereo_sine(sample_rate, 4_410), // 100 ms
    });
    let riff = RiffFile { chunks };
    let mut out = Vec::new();
    riff.emit(&mut out).expect("emit test wav");
    out
}

fn make_minimal_mp3_bytes() -> Vec<u8> {
    let sample_rate = 44_100_u32;
    let fmt = FmtInfo {
        format_tag: FmtInfo::TAG_PCM,
        channels: 2,
        sample_rate,
        byte_rate: sample_rate * 4,
        block_align: 4,
        bits_per_sample: 16,
        sub_format_tag: None,
    };
    let data = pcm16_stereo_sine(sample_rate, 8_820);
    let cfg = Mp3Config {
        bitrate_mode: Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps128),
    };
    encode_pcm_chunk_to_mp3(&data, &fmt, &cfg, &id3::Tag::new(), false)
        .expect("encode test mp3")
        .bytes
}

fn make_minimal_ogg_bytes() -> Vec<u8> {
    let sample_rate = 44_100_u32;
    let fmt = FmtInfo {
        format_tag: FmtInfo::TAG_PCM,
        channels: 2,
        sample_rate,
        byte_rate: sample_rate * 4,
        block_align: 4,
        bits_per_sample: 16,
        sub_format_tag: None,
    };
    let data = pcm16_stereo_sine(sample_rate, 8_820);
    encode_pcm_chunk_to_ogg(&data, &fmt, 3, false)
        .expect("encode test ogg")
        .bytes
}

/// Builds a minimal spec-valid FLAC byte stream (`fLaC` + `STREAMINFO` + optional
/// extra metadata blocks + dummy audio frame payload) that `lofty::flac::FlacFile`
/// parses and writes cleanly.
fn make_minimal_flac_bytes(extra_blocks: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"fLaC");

    // STREAMINFO (type 0, length 34)
    let streaminfo_is_last = extra_blocks.is_empty();
    let header_byte = if streaminfo_is_last { 0x80 } else { 0x00 };
    out.push(header_byte);
    out.extend_from_slice(&[0x00, 0x00, 34]);

    // min_blocksize=4096, max_blocksize=4096
    out.extend_from_slice(&4096_u16.to_be_bytes());
    out.extend_from_slice(&4096_u16.to_be_bytes());
    // min_framesize=0, max_framesize=0
    out.extend_from_slice(&[0; 6]);
    // Packed 64-bit field:
    // sample_rate (20b) = 44100, channels-1 (3b) = 1 (stereo), bps-1 (5b) = 15 (16-bit),
    // total_samples (36b) = 44100 (1 second)
    let sample_rate: u64 = 44_100;
    let channels_minus_1: u64 = 1;
    let bps_minus_1: u64 = 15;
    let total_samples: u64 = 44_100;
    let packed: u64 =
        (sample_rate << 44) | (channels_minus_1 << 41) | (bps_minus_1 << 36) | total_samples;
    out.extend_from_slice(&packed.to_be_bytes());
    // 16-byte MD5 signature
    out.extend_from_slice(&[0xAB; 16]);

    for (idx, (block_type, body)) in extra_blocks.iter().enumerate() {
        let is_last = idx + 1 == extra_blocks.len();
        let ty_byte = (block_type & 0x7F) | if is_last { 0x80 } else { 0x00 };
        let len = body.len() as u32;
        out.push(ty_byte);
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
        out.extend_from_slice(body);
    }

    // Trailing audio frame bytes (must stay untouched across metadata rewrites).
    out.extend_from_slice(&[0xFF, 0xF8, 0x69, 0x18, 0x00, 0x00, 0x12, 0x34, 0x56, 0x78]);
    out
}

/// Builds a rich canonical [`TrackMetadata`] exercising all 19 standard fields,
/// Unicode (Japanese) text, multi-value custom tags, and 2 embedded pictures (JPEG + PNG).
fn rich_metadata() -> TrackMetadata {
    let front_jpg = make_test_jpeg(64, 64, [240, 100, 40]);
    let back_png = make_test_png(32, 32, [40, 120, 220, 255]);

    TrackMetadata {
        title: Some("雪の降る夜 (Opening)".to_owned()),
        artist: Some("Nayu Engin".to_owned()),
        album: Some("Winter EP".to_owned()),
        album_artist: Some("Nayu Collective".to_owned()),
        track_number: Some(3),
        track_total: Some(12),
        disc_number: Some(1),
        disc_total: Some(2),
        date: Some("2026-11-29".to_owned()),
        genre: Some("Electronic".to_owned()),
        composer: Some("Composer Name".to_owned()),
        comment: Some("Mastered for NomaYeah".to_owned()),
        lyrics: Some("Line 1\nLine 2\n静かな夜".to_owned()),
        bpm: Some(128),
        initial_key: Some("F#m".to_owned()),
        copyright: Some("2026 nayuengin".to_owned()),
        publisher: Some("NomaYeah Records".to_owned()),
        isrc: Some("JPXX02600001".to_owned()),
        encoder: Some("NomaYeah 1.4".to_owned()),
        custom: BTreeMap::from([
            (
                "MOOD".to_owned(),
                vec!["Calm".to_owned(), "Atmospheric".to_owned()],
            ),
            ("ENGINEER".to_owned(), vec!["Mastering Eng".to_owned()]),
        ]),
        pictures: vec![
            artwork::picture_slot_from_embedded(
                PictureKind::CoverFront,
                Some("image/jpeg"),
                "Front Cover".to_owned(),
                front_jpg,
            ),
            artwork::picture_slot_from_embedded(
                PictureKind::CoverBack,
                Some("image/png"),
                "Back Cover".to_owned(),
                back_png,
            ),
        ],
    }
}

fn assert_metadata_eq(actual: &TrackMetadata, expected: &TrackMetadata) {
    assert_eq!(actual.title, expected.title, "title");
    assert_eq!(actual.artist, expected.artist, "artist");
    assert_eq!(actual.album, expected.album, "album");
    assert_eq!(actual.album_artist, expected.album_artist, "album_artist");
    assert_eq!(actual.track_number, expected.track_number, "track_number");
    assert_eq!(actual.track_total, expected.track_total, "track_total");
    assert_eq!(actual.disc_number, expected.disc_number, "disc_number");
    assert_eq!(actual.disc_total, expected.disc_total, "disc_total");
    assert_eq!(actual.date, expected.date, "date");
    assert_eq!(actual.genre, expected.genre, "genre");
    assert_eq!(actual.composer, expected.composer, "composer");
    assert_eq!(actual.comment, expected.comment, "comment");
    assert_eq!(actual.lyrics, expected.lyrics, "lyrics");
    assert_eq!(actual.bpm, expected.bpm, "bpm");
    assert_eq!(actual.initial_key, expected.initial_key, "initial_key");
    assert_eq!(actual.copyright, expected.copyright, "copyright");
    assert_eq!(actual.publisher, expected.publisher, "publisher");
    assert_eq!(actual.isrc, expected.isrc, "isrc");
    assert_eq!(actual.encoder, expected.encoder, "encoder");
    assert_eq!(actual.custom, expected.custom, "custom");
    assert_eq!(
        actual.pictures.len(),
        expected.pictures.len(),
        "pictures len"
    );
    for (i, (a, e)) in actual.pictures.iter().zip(&expected.pictures).enumerate() {
        assert_eq!(a.picture_type, e.picture_type, "pic[{i}] type");
        assert_eq!(a.mime_type, e.mime_type, "pic[{i}] mime");
        assert_eq!(a.description, e.description, "pic[{i}] desc");
        assert_eq!(a.raw_bytes, e.raw_bytes, "pic[{i}] bytes");
        assert_eq!(a.width, e.width, "pic[{i}] width");
        assert_eq!(a.height, e.height, "pic[{i}] height");
        assert_eq!(a.sha256, e.sha256, "pic[{i}] sha256");
    }
}

fn make_list_info_chunk(entries: &[(&[u8; 4], &[u8])]) -> Chunk {
    let mut payload = b"INFO".to_vec();
    for (id, raw) in entries {
        payload.extend_from_slice(*id);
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

/// Inserts a comprehensive battery of unknown/unmapped ID3v2 frames into `tag`.
fn insert_unknown_id3_frames(tag: &mut Id3v2Tag, include_v24_only: bool) {
    let _ = tag.insert(Frame::Private(PrivateFrame::new(
        "https://example.com/private".to_owned(),
        vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01],
    )));
    let _ = tag.insert(Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new(
        "http://musicbrainz.org".to_owned(),
        b"mbid-123456".to_vec(),
    )));
    let _ = tag.insert(Frame::Popularimeter(PopularimeterFrame::new(
        "user@example.com",
        196,
        42,
    )));
    let _ = tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid("PCNT".into()),
        vec![0x00, 0x00, 0x00, 0x2A],
    )));
    let _ = tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid("SYLT".into()),
        vec![0x03, b'e', b'n', b'g', 0x02, 0x01, 0x00, b'h', b'i', 0x00],
    )));
    if include_v24_only {
        let _ = tag.insert(Frame::RelativeVolumeAdjustment(
            RelativeVolumeAdjustmentFrame::new(
                "track".to_owned(),
                std::borrow::Cow::Owned(std::collections::HashMap::new()),
            ),
        ));
    }
    // Non-C2PA GEOB must survive even when strip_c2pa is enabled.
    let keep_geob = GeneralEncapsulatedObject::new(
        TextEncoding::UTF8,
        Some("application/octet-stream".to_owned()),
        Some("project.dat".to_owned()),
        Some("keep-me".to_owned()),
        vec![1, 2, 3, 4, 5],
    );
    let _ = tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid("GEOB".into()),
        keep_geob.as_bytes(WriteOptions::new()).unwrap(),
    )));
    // Non-empty description COMM (e.g. iTunNORM) & USLT must survive comment/lyrics edits.
    let _ = tag.insert(Frame::Comment(CommentFrame::new(
        TextEncoding::UTF8,
        *b"eng",
        "iTunNORM",
        " 00000123 00000456",
    )));
    let _ = tag.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
        TextEncoding::UTF8,
        *b"jpn",
        "romanized",
        "shizuka na yoru",
    )));
    // Empty-description COMM / USLT with `jpn` language so we can assert language preservation.
    let _ = tag.insert(Frame::Comment(CommentFrame::new(
        TextEncoding::UTF8,
        *b"jpn",
        "",
        "old comment",
    )));
    let _ = tag.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
        TextEncoding::UTF8,
        *b"jpn",
        "",
        "old lyrics",
    )));
    let _ = tag.insert(Frame::KeyValue(KeyValueFrame::new(
        FrameId::Valid("TIPL".into()),
        TextEncoding::UTF8,
        vec![("producer".into(), "Nayu".into())],
    )));
}

fn assert_unknown_id3_frames_preserved(tag: &Id3v2Tag, expect_v24_only: bool) {
    assert!(
        tag.into_iter().any(|f| matches!(
            f,
            Frame::Private(p)
                if p.owner == "https://example.com/private"
                    && p.private_data.as_ref() == [0xDE, 0xAD, 0xBE, 0xEF, 0x01]
        )),
        "PRIV frame must be preserved"
    );
    assert!(
        tag.into_iter().any(|f| matches!(
            f,
            Frame::UniqueFileIdentifier(u)
                if u.owner == "http://musicbrainz.org" && u.identifier.as_ref() == b"mbid-123456"
        )),
        "UFID frame must be preserved"
    );
    assert!(
        tag.into_iter().any(|f| matches!(
            f,
            Frame::Popularimeter(p) if p.email == "user@example.com" && p.counter == 42
        )),
        "POPM frame must be preserved"
    );
    assert!(
        tag.into_iter().any(
            |f| matches!(f, Frame::Binary(b) if f.id_str() == "PCNT" && *b.data == [0, 0, 0, 42])
        ),
        "PCNT frame must be preserved"
    );
    assert!(
        tag.into_iter()
            .any(|f| matches!(f, Frame::Binary(_) if f.id_str() == "SYLT")),
        "SYLT frame must be preserved"
    );
    if expect_v24_only {
        assert!(
            tag.into_iter().any(
                |f| matches!(f, Frame::RelativeVolumeAdjustment(r) if r.identification == "track")
            ),
            "RVA2 frame must be preserved in ID3v2.4"
        );
    }
    assert!(
        tag.into_iter().any(|f| {
            if let Frame::Binary(b) = f {
                if f.id_str() == "GEOB" {
                    if let Ok(geob) = GeneralEncapsulatedObject::parse(&b.data, b.flags()) {
                        return geob.descriptor.as_deref() == Some("keep-me")
                            && geob.data == [1, 2, 3, 4, 5];
                    }
                }
            }
            false
        }),
        "non-C2PA GEOB frame must be preserved"
    );
    assert!(
        tag.into_iter().any(|f| matches!(
            f,
            Frame::Comment(c)
                if c.description == "iTunNORM" && c.content == " 00000123 00000456"
        )),
        "named COMM frame (iTunNORM) must be preserved"
    );
    assert!(
        tag.into_iter().any(|f| matches!(
            f,
            Frame::UnsynchronizedText(u)
                if u.description == "romanized" && u.content == "shizuka na yoru"
        )),
        "named USLT frame must be preserved"
    );
    // Language preservation on default empty-description COMM & USLT.
    assert!(
        tag.comments().any(|c| c.language == *b"jpn"),
        "default COMM language `jpn` must be preserved"
    );
    assert!(
        tag.unsync_text()
            .any(|u| u.description.is_empty() && u.language == *b"jpn"),
        "default USLT language `jpn` must be preserved"
    );
    assert!(
        tag.into_iter()
            .any(|f| matches!(f, Frame::KeyValue(_) if f.id_str() == "TIPL")),
        "TIPL frame must be preserved"
    );
}

// =========================================================================
// 1. Format-by-format Full 19-Field + Extended + Multi-Artwork Round-Trips
// =========================================================================

#[test]
fn wav_round_trip_all_19_fields_custom_pictures_and_dual_sync() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("track.wav");
    std::fs::write(&path, make_minimal_wav_bytes(&[])).unwrap();

    let expected = rich_metadata();
    for version_policy in [Id3v2VersionPolicy::V24Utf8, Id3v2VersionPolicy::V23Utf16] {
        let opts = MetadataWriteOptions {
            wav_tag_policy: WavTagPolicy::Id3AndListInfoSync,
            id3v2_version: version_policy,
            ..MetadataWriteOptions::default()
        };
        let write_out = write_metadata(&path, &expected, &opts).unwrap();
        assert!(write_out.warnings.is_empty());

        let snap = read_metadata(&path).unwrap();
        assert_eq!(snap.format, AudioFormat::Wav);
        assert_eq!(snap.audio_info.sample_rate, Some(44_100));
        assert_eq!(snap.audio_info.channels, Some(2));
        assert_eq!(snap.audio_info.bits_per_sample, Some(16));
        assert_eq!(snap.audio_info.duration_ms, Some(100));
        assert!(
            snap.diagnostics.wav_sync_mismatches.is_empty(),
            "dual sync must leave zero mismatches: {:?}",
            snap.diagnostics.wav_sync_mismatches
        );
        let expected_id3_label = match version_policy {
            Id3v2VersionPolicy::V23Utf16 => "RIFF id3 (ID3v2.3)",
            _ => "RIFF id3 (ID3v2.4)",
        };
        assert!(snap
            .diagnostics
            .tag_containers
            .iter()
            .any(|c| c == expected_id3_label));
        assert!(snap
            .diagnostics
            .tag_containers
            .iter()
            .any(|c| c == "RIFF LIST/INFO"));
        assert_metadata_eq(&snap.metadata, &expected);
    }
}

#[test]
fn mp3_round_trip_all_19_fields_custom_pictures_v24_and_v23_and_preserve() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("track.mp3");
    std::fs::write(&path, make_minimal_mp3_bytes()).unwrap();

    let expected = rich_metadata();

    // 1. New tag with Preserve defaults to ID3v2.4 UTF-8 (design doc §8 #2).
    let opts_default = MetadataWriteOptions::default();
    write_metadata(&path, &expected, &opts_default).unwrap();
    let snap = read_metadata(&path).unwrap();
    assert_eq!(snap.format, AudioFormat::Mp3);
    assert!(snap
        .diagnostics
        .tag_containers
        .contains(&"ID3v2.4".to_owned()));
    assert_eq!(snap.audio_info.sample_rate, Some(44_100));
    assert_eq!(snap.audio_info.channels, Some(2));
    assert_metadata_eq(&snap.metadata, &expected);

    // 2. Explicit ID3v2.3 UTF-16 write.
    let opts_v23 = MetadataWriteOptions {
        id3v2_version: Id3v2VersionPolicy::V23Utf16,
        ..MetadataWriteOptions::default()
    };
    write_metadata(&path, &expected, &opts_v23).unwrap();
    let snap_v23 = read_metadata(&path).unwrap();
    assert!(snap_v23
        .diagnostics
        .tag_containers
        .contains(&"ID3v2.3".to_owned()));
    assert_metadata_eq(&snap_v23.metadata, &expected);

    // 3. Subsequent edit with Preserve keeps ID3v2.3 intact!
    let mut edited = expected.clone();
    edited.title = Some("改訂タイトル".to_owned());
    write_metadata(&path, &edited, &opts_default).unwrap();
    let snap_preserved = read_metadata(&path).unwrap();
    assert!(
        snap_preserved
            .diagnostics
            .tag_containers
            .contains(&"ID3v2.3".to_owned()),
        "Preserve must keep existing ID3v2.3 version"
    );
    assert_metadata_eq(&snap_preserved.metadata, &edited);
}

#[test]
fn ogg_round_trip_all_19_fields_custom_pictures_and_conversion_modes() {
    let dir = tempfile::tempdir().unwrap();
    let raw_ogg = make_minimal_ogg_bytes();
    let path = dir.path().join("track.ogg");
    std::fs::write(&path, &raw_ogg).unwrap();

    // Capture original vendor string before editing.
    let original_vendor = VorbisFile::read_from(&mut Cursor::new(&raw_ogg), ParseOptions::new())
        .unwrap()
        .vorbis_comments()
        .vendor()
        .to_owned();

    let expected = rich_metadata();
    write_metadata(&path, &expected, &MetadataWriteOptions::default()).unwrap();

    let snap = read_metadata(&path).unwrap();
    assert_eq!(snap.format, AudioFormat::Ogg);
    assert_eq!(snap.audio_info.sample_rate, Some(44_100));
    assert_eq!(snap.audio_info.channels, Some(2));
    assert!(snap
        .diagnostics
        .tag_containers
        .contains(&"VorbisComment".to_owned()));
    assert_metadata_eq(&snap.metadata, &expected);

    // Vendor string must survive untouched.
    let after_bytes = std::fs::read(&path).unwrap();
    let after_vendor = VorbisFile::read_from(&mut Cursor::new(&after_bytes), ParseOptions::new())
        .unwrap()
        .vorbis_comments()
        .vendor()
        .to_owned();
    assert_eq!(after_vendor, original_vendor);

    // Verify in-memory conversion modes (None / TextOnly / Full).
    let (none_bytes, _) =
        ogg::write_to_ogg_bytes(raw_ogg.clone(), &expected, OggMetadataMode::None, true).unwrap();
    assert_eq!(none_bytes, raw_ogg, "OggMetadataMode::None must be a no-op");

    let (text_bytes, _) =
        ogg::write_to_ogg_bytes(raw_ogg.clone(), &expected, OggMetadataMode::TextOnly, true)
            .unwrap();
    let text_path = dir.path().join("text_only.ogg");
    std::fs::write(&text_path, &text_bytes).unwrap();
    let text_snap = read_metadata(&text_path).unwrap();
    assert_eq!(text_snap.metadata.title, expected.title);
    assert!(text_snap.metadata.pictures.is_empty());

    let (full_bytes, _) =
        ogg::write_to_ogg_bytes(raw_ogg, &expected, OggMetadataMode::Full, true).unwrap();
    let full_path = dir.path().join("full.ogg");
    std::fs::write(&full_path, &full_bytes).unwrap();
    let full_snap = read_metadata(&full_path).unwrap();
    assert_metadata_eq(&full_snap.metadata, &expected);
}

#[test]
fn flac_round_trip_all_19_fields_native_pictures_padding_and_block_preservation() {
    let dir = tempfile::tempdir().unwrap();
    let app_block_payload = b"NOMAcustom-app-block-payload";
    let raw_flac = make_minimal_flac_bytes(&[(2 /* APPLICATION */, app_block_payload)]);
    let path = dir.path().join("track.flac");
    std::fs::write(&path, &raw_flac).unwrap();

    let expected = rich_metadata();
    let opts = MetadataWriteOptions::default();
    assert_eq!(opts.flac_padding_bytes, 4096);
    write_metadata(&path, &expected, &opts).unwrap();

    let snap = read_metadata(&path).unwrap();
    assert_eq!(snap.format, AudioFormat::Flac);
    assert_eq!(snap.audio_info.sample_rate, Some(44_100));
    assert_eq!(snap.audio_info.channels, Some(2));
    assert_eq!(snap.audio_info.bits_per_sample, Some(16));
    assert_eq!(snap.audio_info.duration_ms, Some(1000));
    assert!(snap
        .diagnostics
        .tag_containers
        .contains(&"FLAC VORBIS_COMMENT".to_owned()));
    assert!(snap
        .diagnostics
        .tag_containers
        .contains(&"FLAC PICTURE".to_owned()));
    assert_metadata_eq(&snap.metadata, &expected);

    // Verify APPLICATION block & 4096-byte PADDING block & trailing audio bytes survived.
    let saved_bytes = std::fs::read(&path).unwrap();
    assert!(
        saved_bytes
            .windows(app_block_payload.len())
            .any(|w| w == app_block_payload),
        "APPLICATION metadata block must be preserved byte-for-byte"
    );
    assert!(
        saved_bytes.ends_with(&[0xFF, 0xF8, 0x69, 0x18, 0x00, 0x00, 0x12, 0x34, 0x56, 0x78]),
        "FLAC audio stream bytes must survive untouched"
    );
    assert!(has_flac_block(
        &saved_bytes,
        1, /* PADDING */
        Some(4096)
    ));
    assert!(has_flac_block(&saved_bytes, 6 /* PICTURE */, None));

    // Clearing all tags & pictures must remove both VORBIS_COMMENT and PICTURE blocks.
    write_metadata(&path, &TrackMetadata::default(), &opts).unwrap();
    let cleared = read_metadata(&path).unwrap();
    assert!(cleared.metadata.is_empty());
}

fn has_flac_block(bytes: &[u8], expected_type: u8, expected_len: Option<usize>) -> bool {
    let Some(mut pos) = bytes.windows(4).position(|w| w == b"fLaC").map(|p| p + 4) else {
        return false;
    };
    while pos + 4 <= bytes.len() {
        let header = bytes[pos];
        let is_last = (header & 0x80) != 0;
        let ty = header & 0x7F;
        let len = ((bytes[pos + 1] as usize) << 16)
            | ((bytes[pos + 2] as usize) << 8)
            | bytes[pos + 3] as usize;
        pos += 4;
        if ty == expected_type && expected_len.is_none_or(|want| want == len) {
            return true;
        }
        pos += len;
        if is_last {
            break;
        }
    }
    false
}

// =========================================================================
// 2. WAV Byte-Exact Non-Tag Chunk Preservation & Dual-Tag Diagnostics
// =========================================================================

#[test]
fn wav_edit_preserves_all_non_tag_chunks_order_odd_padding_and_data_sha256() {
    let dir = tempfile::tempdir().unwrap();
    let bext_odd = vec![0x42_u8; 601]; // odd length -> requires 0x00 pad byte
    let ixml = b"<BWFXML><PROJECT>NomaYeah</PROJECT></BWFXML>".to_vec();
    let cue = vec![0x01, 0x00, 0x00, 0x00, 0xAA, 0xBB, 0xCC, 0xDD];
    let smpl = vec![0x11; 36];
    let list_adtl = b"adtltxtx\x04\0\0\0note".to_vec();
    let vendor_odd = b"VEND-odd-13!!".to_vec(); // 13 bytes -> odd!
    let custom_disp = b"Custom Display Name\0".as_slice();
    let list_info = make_list_info_chunk(&[
        (b"INAM", b"Old Title\0"),
        (b"DISP", custom_disp), // non-managed INFO subchunk must survive!
    ]);

    // Existing uppercase `ID3 ` chunk placed BEFORE `data` to verify position + case preservation.
    let mut existing_id3 = Id3v2Tag::new();
    let _ = existing_id3.insert(Frame::Text(TextInformationFrame::new(
        FrameId::Valid("TIT2".into()),
        TextEncoding::UTF8,
        "Old ID3 Title",
    )));
    let mut existing_id3_bytes = Vec::new();
    existing_id3
        .dump_to(&mut existing_id3_bytes, WriteOptions::new())
        .unwrap();

    let extra = vec![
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
            payload: existing_id3_bytes,
        },
    ];
    let raw_wav = make_minimal_wav_bytes(&extra);
    let path = dir.path().join("studio_master.wav");
    std::fs::write(&path, &raw_wav).unwrap();

    let before_riff = RiffFile::read(&path).unwrap();
    let before_data_sha =
        sha256_hex(&before_riff.chunks[before_riff.data_chunk_index().unwrap()].payload);

    // Check mismatch diagnostics before sync (ID3 says "Old ID3 Title", LIST/INFO says "Old Title").
    let before_snap = read_metadata(&path).unwrap();
    assert_eq!(before_snap.metadata.title.as_deref(), Some("Old ID3 Title"));
    assert_eq!(before_snap.diagnostics.wav_sync_mismatches, vec!["title"]);

    // Edit tags and artwork.
    let updated = rich_metadata();
    write_metadata(&path, &updated, &MetadataWriteOptions::default()).unwrap();

    let after_riff = RiffFile::read(&path).unwrap();
    let after_ids: Vec<[u8; 4]> = after_riff.chunks.iter().map(|c| c.id).collect();
    let before_ids: Vec<[u8; 4]> = before_riff.chunks.iter().map(|c| c.id).collect();
    assert_eq!(
        after_ids, before_ids,
        "chunk order and uppercase `ID3 ` FourCC must stay identical"
    );

    // Every non-tag chunk must be byte-for-byte identical.
    for id in [
        *b"fmt ", *b"bext", *b"iXML", *b"cue ", *b"smpl", *b"VEND", *b"data",
    ] {
        let before_chunk = before_riff.chunks.iter().find(|c| c.id == id).unwrap();
        let after_chunk = after_riff.chunks.iter().find(|c| c.id == id).unwrap();
        assert_eq!(
            after_chunk.payload,
            before_chunk.payload,
            "chunk {:?} payload mutated",
            String::from_utf8_lossy(&id)
        );
        assert_eq!(after_chunk.has_pad_byte(), before_chunk.has_pad_byte());
    }
    let after_data_sha =
        sha256_hex(&after_riff.chunks[after_riff.data_chunk_index().unwrap()].payload);
    assert_eq!(after_data_sha, before_data_sha, "data SHA-256 must match");

    // LIST/adtl must be untouched, and LIST/INFO must retain non-managed DISP subchunk.
    let adtl = after_riff
        .chunks
        .iter()
        .find(|c| c.id == *b"LIST" && c.payload.starts_with(b"adtl"))
        .expect("LIST/adtl survived");
    assert_eq!(adtl.payload, list_adtl);

    let info = after_riff
        .chunks
        .iter()
        .find(|c| c.id == *b"LIST" && c.payload.starts_with(b"INFO"))
        .expect("LIST/INFO survived");
    assert!(
        info.payload
            .windows(custom_disp.len())
            .any(|w| w == custom_disp),
        "non-managed LIST/INFO subchunk DISP must survive byte-for-byte"
    );

    // Verify Id3Only leaves LIST/INFO untouched and ListInfoOnly warns on pictures.
    let info_snapshot = info.payload.clone();
    let mut id3_only_meta = updated.clone();
    id3_only_meta.title = Some("Only In ID3".to_owned());
    write_metadata(
        &path,
        &id3_only_meta,
        &MetadataWriteOptions {
            wav_tag_policy: WavTagPolicy::Id3Only,
            ..MetadataWriteOptions::default()
        },
    )
    .unwrap();
    let after_id3_only = RiffFile::read(&path).unwrap();
    let info_after = after_id3_only
        .chunks
        .iter()
        .find(|c| c.id == *b"LIST" && c.payload.starts_with(b"INFO"))
        .unwrap();
    assert_eq!(
        info_after.payload, info_snapshot,
        "Id3Only must not touch LIST/INFO"
    );

    let list_only_out = write_metadata(
        &path,
        &updated,
        &MetadataWriteOptions {
            wav_tag_policy: WavTagPolicy::ListInfoOnly,
            ..MetadataWriteOptions::default()
        },
    )
    .unwrap();
    assert!(
        list_only_out
            .warnings
            .iter()
            .any(|w| w.contains("LIST/INFO")),
        "ListInfoOnly must warn when pictures are present"
    );
}

#[test]
fn wav_reads_tracked_metadata_fixture_without_error() {
    let fixture_path = std::path::Path::new("tests/fixtures/metadata.wav");
    let snap = read_metadata(fixture_path).unwrap();
    assert_eq!(snap.format, AudioFormat::Wav);
    assert!(snap.diagnostics.riff_chunks.contains(&"bext".to_owned()));
    assert!(snap.diagnostics.riff_chunks.contains(&"iXML".to_owned()));
}

// =========================================================================
// 3. Unknown Frame Preservation (MP3 and WAV `id3 `)
// =========================================================================

#[test]
fn mp3_and_wav_preserve_unknown_id3_frames_across_edits() {
    let dir = tempfile::tempdir().unwrap();

    // --- MP3 ---
    let mp3_path = dir.path().join("unknowns.mp3");
    std::fs::write(&mp3_path, make_minimal_mp3_bytes()).unwrap();
    {
        let mut tag = Id3v2Tag::new();
        insert_unknown_id3_frames(&mut tag, true);
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&mp3_path)
            .unwrap();
        tag.save_to(&mut f, WriteOptions::new()).unwrap();
    }

    let updated = rich_metadata();
    write_metadata(&mp3_path, &updated, &MetadataWriteOptions::default()).unwrap();

    let mpeg = MpegFile::read_from(
        &mut std::fs::File::open(&mp3_path).unwrap(),
        ParseOptions::new(),
    )
    .unwrap();
    assert_unknown_id3_frames_preserved(mpeg.id3v2().expect("id3v2"), true);
    let snap = read_metadata(&mp3_path).unwrap();
    assert_metadata_eq(&snap.metadata, &updated);

    // --- WAV `id3 ` ---
    let mut wav_tag = Id3v2Tag::new();
    insert_unknown_id3_frames(&mut wav_tag, true);
    let mut id3_bytes = Vec::new();
    wav_tag
        .dump_to(&mut id3_bytes, WriteOptions::new())
        .unwrap();

    let wav_path = dir.path().join("unknowns.wav");
    std::fs::write(
        &wav_path,
        make_minimal_wav_bytes(&[Chunk {
            id: *b"id3 ",
            payload: id3_bytes,
        }]),
    )
    .unwrap();

    write_metadata(&wav_path, &updated, &MetadataWriteOptions::default()).unwrap();

    let riff = RiffFile::read(&wav_path).unwrap();
    let id3_chunk = riff.chunks.iter().find(|c| c.id == *b"id3 ").unwrap();
    let parsed_wav_tag = super::id3v2::parse_id3v2_bytes(&id3_chunk.payload).unwrap();
    assert_unknown_id3_frames_preserved(&parsed_wav_tag, true);
    let wav_snap = read_metadata(&wav_path).unwrap();
    assert_metadata_eq(&wav_snap.metadata, &updated);
}

// =========================================================================
// 4. MP3 ID3v1 / APEv2 Policies & ID3v2.2 Upgrade Warning
// =========================================================================

#[test]
fn mp3_preserves_apev2_handles_id3v1_fallback_sync_and_strip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.mp3");
    std::fs::write(&path, make_minimal_mp3_bytes()).unwrap();

    // Attach only APEv2 first -> fallback read works.
    {
        let mut ape = ApeTag::new();
        ape.insert(
            ApeItem::new("Title".to_owned(), ItemValue::Text("From APE".to_owned())).unwrap(),
        );
        ape.insert(
            ApeItem::new(
                "REPLAYGAIN_TRACK_GAIN".to_owned(),
                ItemValue::Text("-6.5 dB".to_owned()),
            )
            .unwrap(),
        );
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        ape.save_to(&mut f, WriteOptions::new()).unwrap();
    }
    let ape_snap = read_metadata(&path).unwrap();
    assert_eq!(ape_snap.metadata.title.as_deref(), Some("From APE"));
    assert_eq!(ape_snap.diagnostics.tag_containers, vec!["APEv2"]);

    // Attach ID3v1 too -> ID3v1 wins over APEv2 when ID3v2 is absent (§2.4 A).
    {
        let v1 = Id3v1Tag {
            title: Some("From ID3v1".to_owned()),
            artist: Some("V1 Artist".to_owned()),
            album: Some("V1 Album".to_owned()),
            year: Some(2025),
            comment: Some("V1 Comment".to_owned()),
            track_number: Some(4),
            genre: Some(52), // Electronic
        };
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        v1.save_to(&mut f, WriteOptions::new()).unwrap();
    }
    let v1_snap = read_metadata(&path).unwrap();
    assert_eq!(v1_snap.metadata.title.as_deref(), Some("From ID3v1"));
    assert_eq!(v1_snap.metadata.track_number, Some(4));
    assert_eq!(v1_snap.diagnostics.tag_containers, vec!["ID3v1", "APEv2"]);

    // Write ID3v2 with KeepUntouched -> ID3v1 and APEv2 (including ReplayGain) survive!
    let new_meta = TrackMetadata {
        title: Some("New V2 Title".to_owned()),
        artist: Some("New Artist".to_owned()),
        date: Some("2026".to_owned()),
        ..TrackMetadata::default()
    };
    write_metadata(&path, &new_meta, &MetadataWriteOptions::default()).unwrap();
    let mpeg = MpegFile::read_from(
        &mut std::fs::File::open(&path).unwrap(),
        ParseOptions::new(),
    )
    .unwrap();
    assert_eq!(
        mpeg.id3v1().and_then(|t| t.title.as_deref()),
        Some("From ID3v1")
    );
    assert!(
        mpeg.ape()
            .and_then(|a| a.get("REPLAYGAIN_TRACK_GAIN"))
            .is_some(),
        "APEv2 ReplayGain must survive ID3v2 edits"
    );

    // Sync ID3v1 -> ID3v1 mirrors new metadata while APEv2 still survives.
    write_metadata(
        &path,
        &new_meta,
        &MetadataWriteOptions {
            id3v1_policy: Id3v1Policy::Sync,
            ..MetadataWriteOptions::default()
        },
    )
    .unwrap();
    let mpeg = MpegFile::read_from(
        &mut std::fs::File::open(&path).unwrap(),
        ParseOptions::new(),
    )
    .unwrap();
    assert_eq!(
        mpeg.id3v1().and_then(|t| t.title.as_deref()),
        Some("New V2 Title")
    );
    assert!(mpeg.ape().is_some());

    // Strip ID3v1 -> ID3v1 removed while ID3v2 and APEv2 survive.
    write_metadata(
        &path,
        &new_meta,
        &MetadataWriteOptions {
            id3v1_policy: Id3v1Policy::Strip,
            ..MetadataWriteOptions::default()
        },
    )
    .unwrap();
    let mpeg = MpegFile::read_from(
        &mut std::fs::File::open(&path).unwrap(),
        ParseOptions::new(),
    )
    .unwrap();
    assert!(mpeg.id3v1().is_none(), "ID3v1 must be stripped");
    assert!(mpeg.id3v2().is_some());
    assert!(mpeg.ape().is_some());
}

#[test]
fn mp3_detects_and_upgrades_id3v22_with_warning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v22.mp3");

    // Minimal valid ID3v2.2 header + TT2 ("Old V22") frame prepended to real MP3 frames.
    let frame_body = b"\x00Old V22";
    let mut v22 = Vec::new();
    v22.extend_from_slice(b"ID3");
    v22.extend_from_slice(&[2, 0, 0]); // ID3v2.2.0, flags=0
    let tag_size = (6 + frame_body.len()) as u32;
    v22.extend_from_slice(&[
        ((tag_size >> 21) & 0x7F) as u8,
        ((tag_size >> 14) & 0x7F) as u8,
        ((tag_size >> 7) & 0x7F) as u8,
        (tag_size & 0x7F) as u8,
    ]);
    v22.extend_from_slice(b"TT2");
    v22.extend_from_slice(&[0, 0, frame_body.len() as u8]);
    v22.extend_from_slice(frame_body);
    v22.extend_from_slice(&make_minimal_mp3_bytes());
    std::fs::write(&path, &v22).unwrap();

    let snap = read_metadata(&path).unwrap();
    assert_eq!(snap.metadata.title.as_deref(), Some("Old V22"));
    assert!(snap
        .diagnostics
        .tag_containers
        .contains(&"ID3v2.2".to_owned()));
    assert!(
        snap.diagnostics
            .warnings
            .iter()
            .any(|w| w.contains("ID3v2.2")),
        "reading ID3v2.2 must warn about upgrade"
    );

    let write_out =
        write_metadata(&path, &snap.metadata, &MetadataWriteOptions::default()).unwrap();
    assert!(write_out.warnings.iter().any(|w| w.contains("ID3v2.2")));

    let upgraded = read_metadata(&path).unwrap();
    assert!(upgraded
        .diagnostics
        .tag_containers
        .contains(&"ID3v2.4".to_owned()));
    assert_eq!(upgraded.metadata.title.as_deref(), Some("Old V22"));
}

// =========================================================================
// 5. FLAC Leading ID3v2 Repair & METADATA_BLOCK_PICTURE Normalization
// =========================================================================

#[test]
fn flac_normalizes_vorbis_embedded_picture_and_repairs_leading_id3v2() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("weird.flac");

    // Prepend a non-standard ID3v2 tag with C2PA to a FLAC file containing a
    // non-standard METADATA_BLOCK_PICTURE inside its VORBIS_COMMENT block.
    let pic_bytes = make_test_png(16, 16, [10, 200, 100, 255]);
    let flac_pic = Picture::unchecked(pic_bytes.clone())
        .pic_type(PictureType::CoverFront)
        .mime_type(MimeType::Png)
        .description("Legacy VC Pic")
        .build();
    let encoded_b64 = flac_pic.as_flac_bytes(PictureInformation::default(), true);
    let comment_entry = format!(
        "METADATA_BLOCK_PICTURE={}",
        String::from_utf8(encoded_b64).unwrap()
    );

    let mut vc_block = Vec::new();
    let vendor = b"test-vendor";
    vc_block.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    vc_block.extend_from_slice(vendor);
    vc_block.extend_from_slice(&2_u32.to_le_bytes()); // 2 comments
    let title_entry = b"TITLE=Flac Legacy";
    vc_block.extend_from_slice(&(title_entry.len() as u32).to_le_bytes());
    vc_block.extend_from_slice(title_entry);
    vc_block.extend_from_slice(&(comment_entry.len() as u32).to_le_bytes());
    vc_block.extend_from_slice(comment_entry.as_bytes());

    let mut bytes = id3_tag_with_c2pa(id3::Version::Id3v24);
    bytes.extend_from_slice(&make_minimal_flac_bytes(&[(
        4, /* VORBIS_COMMENT */
        &vc_block,
    )]));
    std::fs::write(&path, &bytes).unwrap();

    // Reading absorbs the legacy METADATA_BLOCK_PICTURE AND warns about both anomalies + C2PA.
    let snap = read_metadata(&path).unwrap();
    assert_eq!(snap.metadata.title.as_deref(), Some("Flac Legacy"));
    assert_eq!(snap.metadata.pictures.len(), 1);
    assert_eq!(
        snap.metadata.pictures[0].raw_bytes.as_deref(),
        Some(pic_bytes.as_slice())
    );
    assert!(snap.diagnostics.warnings.len() >= 2);
    assert!(snap
        .diagnostics
        .c2pa_locations
        .contains(&"id3:GEOB".to_owned()));

    // First save WITHOUT strip_flac_id3v2 -> cleans C2PA from leading ID3v2 and normalizes picture.
    let out1 = write_metadata(&path, &snap.metadata, &MetadataWriteOptions::default()).unwrap();
    assert!(out1.c2pa_removed.contains(&"id3:GEOB".to_owned()));
    let after1 = read_metadata(&path).unwrap();
    assert!(after1.diagnostics.c2pa_locations.is_empty());
    assert!(after1
        .diagnostics
        .tag_containers
        .contains(&"FLAC PICTURE".to_owned()));

    // Save WITH strip_flac_id3v2 -> removes the non-standard leading ID3v2 header completely.
    write_metadata(
        &path,
        &after1.metadata,
        &MetadataWriteOptions {
            strip_flac_id3v2: true,
            ..MetadataWriteOptions::default()
        },
    )
    .unwrap();
    let final_bytes = std::fs::read(&path).unwrap();
    assert_eq!(&final_bytes[..4], b"fLaC", "leading ID3v2 must be removed");
    let final_snap = read_metadata(&path).unwrap();
    assert!(final_snap.diagnostics.warnings.is_empty());
    assert_eq!(final_snap.metadata.pictures.len(), 1);
}

// =========================================================================
// 6. C2PA Inspection & Stripping Across All 4 Formats + WebP Artwork Input
// =========================================================================

#[test]
fn c2pa_is_inspected_and_stripped_across_wav_mp3_ogg_flac_and_webp_artwork() {
    let dir = tempfile::tempdir().unwrap();
    let dirty_png = png_with_c2pa();
    let clean_png_bytes = clean_png();

    // --- WAV ---
    let wav_path = dir.path().join("c2pa.wav");
    std::fs::write(
        &wav_path,
        make_minimal_wav_bytes(&[
            Chunk {
                id: *b"C2PA",
                payload: jumbf_store(),
            },
            Chunk {
                id: *b"id3 ",
                payload: id3_tag_with_c2pa(id3::Version::Id3v24),
            },
        ]),
    )
    .unwrap();
    let wav_snap = read_metadata(&wav_path).unwrap();
    assert!(wav_snap
        .diagnostics
        .c2pa_locations
        .contains(&"riff:C2PA".to_owned()));
    assert!(wav_snap
        .diagnostics
        .c2pa_locations
        .contains(&"id3:GEOB".to_owned()));
    assert!(wav_snap
        .diagnostics
        .c2pa_locations
        .contains(&"picture[0]:png_cabx".to_owned()));

    let wav_out = write_metadata(
        &wav_path,
        &wav_snap.metadata,
        &MetadataWriteOptions::default(),
    )
    .unwrap();
    assert!(wav_out.c2pa_removed.contains(&"riff:C2PA".to_owned()));
    assert!(wav_out.c2pa_removed.contains(&"id3:GEOB".to_owned()));
    assert!(wav_out
        .c2pa_removed
        .contains(&"picture[0]:png_cabx".to_owned()));
    let wav_clean = read_metadata(&wav_path).unwrap();
    assert!(wav_clean.diagnostics.c2pa_locations.is_empty());
    assert_eq!(
        wav_clean.metadata.pictures[0].raw_bytes.as_deref(),
        Some(clean_png_bytes.as_slice())
    );

    // --- MP3 ---
    let mp3_path = dir.path().join("c2pa.mp3");
    let mut mp3_bytes = id3_tag_with_c2pa(id3::Version::Id3v23);
    mp3_bytes.extend_from_slice(&make_minimal_mp3_bytes());
    std::fs::write(&mp3_path, &mp3_bytes).unwrap();
    let mp3_snap = read_metadata(&mp3_path).unwrap();
    assert!(mp3_snap
        .diagnostics
        .c2pa_locations
        .contains(&"id3:GEOB".to_owned()));
    assert!(mp3_snap
        .diagnostics
        .c2pa_locations
        .contains(&"picture[0]:png_cabx".to_owned()));
    let mp3_out = write_metadata(
        &mp3_path,
        &mp3_snap.metadata,
        &MetadataWriteOptions::default(),
    )
    .unwrap();
    assert!(mp3_out.c2pa_removed.contains(&"id3:GEOB".to_owned()));
    assert!(mp3_out
        .c2pa_removed
        .contains(&"picture[0]:png_cabx".to_owned()));
    let mp3_clean = read_metadata(&mp3_path).unwrap();
    assert!(mp3_clean.diagnostics.c2pa_locations.is_empty());
    assert_eq!(
        mp3_clean.metadata.pictures[0].raw_bytes.as_deref(),
        Some(clean_png_bytes.as_slice())
    );

    // --- OGG ---
    let ogg_path = dir.path().join("c2pa.ogg");
    std::fs::write(&ogg_path, make_minimal_ogg_bytes()).unwrap();
    let dirty_slot = artwork::picture_slot_from_embedded(
        PictureKind::CoverFront,
        Some("image/png"),
        "cover".to_owned(),
        dirty_png.clone(),
    );
    let dirty_meta = TrackMetadata {
        title: Some("Dirty OGG".to_owned()),
        pictures: vec![dirty_slot.clone()],
        ..TrackMetadata::default()
    };
    write_metadata(
        &ogg_path,
        &dirty_meta,
        &MetadataWriteOptions {
            strip_c2pa: false,
            ..MetadataWriteOptions::default()
        },
    )
    .unwrap();
    let ogg_snap = read_metadata(&ogg_path).unwrap();
    assert_eq!(
        ogg_snap.diagnostics.c2pa_locations,
        vec!["picture[0]:png_cabx"]
    );
    let ogg_out = write_metadata(
        &ogg_path,
        &ogg_snap.metadata,
        &MetadataWriteOptions::default(),
    )
    .unwrap();
    assert_eq!(ogg_out.c2pa_removed, vec!["picture[0]:png_cabx"]);
    let ogg_clean = read_metadata(&ogg_path).unwrap();
    assert!(ogg_clean.diagnostics.c2pa_locations.is_empty());
    assert_eq!(
        ogg_clean.metadata.pictures[0].raw_bytes.as_deref(),
        Some(clean_png_bytes.as_slice())
    );

    // --- FLAC ---
    let flac_path = dir.path().join("c2pa.flac");
    std::fs::write(&flac_path, make_minimal_flac_bytes(&[])).unwrap();
    write_metadata(
        &flac_path,
        &dirty_meta,
        &MetadataWriteOptions {
            strip_c2pa: false,
            ..MetadataWriteOptions::default()
        },
    )
    .unwrap();
    let flac_snap = read_metadata(&flac_path).unwrap();
    assert_eq!(
        flac_snap.diagnostics.c2pa_locations,
        vec!["picture[0]:png_cabx"]
    );
    let flac_out = write_metadata(
        &flac_path,
        &flac_snap.metadata,
        &MetadataWriteOptions::default(),
    )
    .unwrap();
    assert_eq!(flac_out.c2pa_removed, vec!["picture[0]:png_cabx"]);
    let flac_clean = read_metadata(&flac_path).unwrap();
    assert!(flac_clean.diagnostics.c2pa_locations.is_empty());

    // --- WebP artwork input with C2PA via TagPatch::ReplaceFront ---
    // Create a real lossless WebP via `image`, inject a RIFF `C2PA` chunk, and apply via patch.
    let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 80, 160, 255]));
    let mut clean_webp = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut clean_webp), image::ImageFormat::WebP)
        .unwrap();
    let mut dirty_webp = clean_webp.clone();
    let c2pa_payload = jumbf_store();
    dirty_webp.extend_from_slice(b"C2PA");
    dirty_webp.extend_from_slice(&(c2pa_payload.len() as u32).to_le_bytes());
    dirty_webp.extend_from_slice(&c2pa_payload);
    if c2pa_payload.len() % 2 == 1 {
        dirty_webp.push(0);
    }
    let new_riff_size = (dirty_webp.len() - 8) as u32;
    dirty_webp[4..8].copy_from_slice(&new_riff_size.to_le_bytes());

    let patch = TagPatch {
        title: FieldPatch::Set("WebP Cover Track".to_owned()),
        pictures: PicturePatch::ReplaceFront {
            image: ImageInput::Bytes {
                bytes: dirty_webp,
                mime_type: Some("image/webp".to_owned()),
            },
            optimize: None,
        },
        ..TagPatch::default()
    };
    let (patched, removals) = apply_tag_patch(&TrackMetadata::default(), &patch, true).unwrap();
    assert_eq!(removals, vec!["input_artwork:webp_c2pa"]);
    assert_eq!(patched.pictures.len(), 1);
    assert_eq!(patched.pictures[0].mime_type, "image/png");
    assert!(!patched.pictures[0].has_c2pa);
    assert_eq!(patched.pictures[0].width, Some(16));
    assert_eq!(patched.pictures[0].height, Some(16));
}

#[test]
fn mp3_encode_id3v2_bytes_helper_works_for_conversion_pipeline() {
    let meta = TrackMetadata {
        title: Some("Converted".to_owned()),
        artist: Some("Nayu".to_owned()),
        ..TrackMetadata::default()
    };
    let (bytes_v24, _) =
        mp3::encode_id3v2_bytes(None, &meta, &MetadataWriteOptions::default()).unwrap();
    assert_eq!(&bytes_v24[..4], b"ID3\x04");

    let (bytes_v23, _) = mp3::encode_id3v2_bytes(
        None,
        &meta,
        &MetadataWriteOptions {
            id3v2_version: Id3v2VersionPolicy::V23Utf16,
            ..MetadataWriteOptions::default()
        },
    )
    .unwrap();
    assert_eq!(&bytes_v23[..4], b"ID3\x03");
}

#[test]
fn flac_write_to_flac_bytes_helper_works_for_conversion_pipeline() {
    let raw = make_minimal_flac_bytes(&[]);
    let meta = TrackMetadata {
        title: Some("In-Memory FLAC".to_owned()),
        artist: Some("Nayu".to_owned()),
        ..TrackMetadata::default()
    };
    let (tagged, _) =
        flac::write_to_flac_bytes(raw, &meta, &MetadataWriteOptions::default()).unwrap();
    let parsed = FlacFile::read_from(&mut Cursor::new(&tagged), ParseOptions::new()).unwrap();
    assert_eq!(
        parsed.vorbis_comments().and_then(|v| v.get("TITLE")),
        Some("In-Memory FLAC")
    );
}

// =========================================================================
// 7. Property-Based Tests (`proptest`)
// =========================================================================

/// Generates non-empty text strings without NUL or leading/trailing control chars
/// that represent realistic arbitrary UTF-8 tag values (ASCII + Japanese + symbols).
fn safe_tag_text() -> impl Strategy<Value = String> {
    prop::string::string_regex("[A-Za-z0-9 _\\-\\.\\(\\)あ-んア-ン一-龥]{1,24}")
        .expect("valid regex")
        .prop_filter("non-empty", |s| !s.trim().is_empty())
}

fn safe_custom_key() -> impl Strategy<Value = String> {
    prop::string::string_regex("X_[A-Z0-9_]{1,12}").expect("valid regex")
}

fn arbitrary_metadata() -> impl Strategy<Value = TrackMetadata> {
    (
        prop::option::of(safe_tag_text()),
        prop::option::of(safe_tag_text()),
        prop::option::of(safe_tag_text()),
        prop::option::of(1_u32..=99),
        prop::option::of(1_u32..=99),
        prop::option::of(2000_u32..=2099),
        prop::option::of(40_u32..=240),
        prop::collection::btree_map(
            safe_custom_key(),
            prop::collection::vec(safe_tag_text(), 1..=3),
            0..=3,
        ),
    )
        .prop_map(
            |(title, artist, album, track_number, track_total, year, bpm, custom)| TrackMetadata {
                title,
                artist,
                album,
                track_number,
                track_total,
                date: year.map(|y| format!("{y:04}")),
                bpm,
                custom,
                ..TrackMetadata::default()
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn canonical_metadata_round_trips_across_wav_and_flac(meta in arbitrary_metadata()) {
        // WAV in-memory RIFF round-trip (ID3v2.4 + LIST/INFO sync)
        let mut riff = RiffFile {
            chunks: vec![
                Chunk { id: *b"fmt ", payload: pcm16_stereo_fmt_payload(44_100) },
                Chunk { id: *b"bext", payload: b"odd-bext!".to_vec() },
                Chunk { id: *b"data", payload: vec![0_u8; 400] },
            ],
        };
        let opts = MetadataWriteOptions::default();
        wav::apply_to_riff(&mut riff, &meta, &opts).unwrap();
        let read_wav = wav::read_from_riff(&riff).unwrap();
        prop_assert_eq!(&read_wav.metadata, &meta);
        prop_assert!(read_wav.diagnostics.wav_sync_mismatches.is_empty());
        prop_assert_eq!(riff.chunks[1].payload.as_slice(), b"odd-bext!");

        // FLAC in-memory round-trip
        let raw_flac = make_minimal_flac_bytes(&[]);
        let (tagged_flac, _) = flac::write_to_flac_bytes(raw_flac, &meta, &opts).unwrap();
        let parsed = FlacFile::read_from(&mut Cursor::new(&tagged_flac), ParseOptions::new()).unwrap();
        let read_meta = parsed
            .vorbis_comments()
            .map(super::vorbis::read_vorbis_comments)
            .unwrap_or_default();
        prop_assert_eq!(&read_meta, &meta);
    }

    #[test]
    fn id3v2_round_trips_arbitrary_metadata_in_v24_and_v23(meta in arbitrary_metadata()) {
        for policy in [Id3v2VersionPolicy::V24Utf8, Id3v2VersionPolicy::V23Utf16] {
            let opts = MetadataWriteOptions {
                id3v2_version: policy,
                ..MetadataWriteOptions::default()
            };
            let (bytes, _) = mp3::encode_id3v2_bytes(None, &meta, &opts).unwrap();
            let decoded = if bytes.is_empty() {
                TrackMetadata::default()
            } else {
                let tag = super::id3v2::parse_id3v2_bytes(&bytes).unwrap();
                super::id3v2::read_id3v2_tag(&tag).metadata
            };
            prop_assert_eq!(&decoded, &meta);
        }
    }

    #[test]
    fn arbitrary_list_info_and_artwork_bytes_never_panic(
        bytes in prop::collection::vec(any::<u8>(), 0..=512)
    ) {
        let mut info_payload = b"INFO".to_vec();
        info_payload.extend_from_slice(&bytes);
        let mut riff = RiffFile {
            chunks: vec![
                Chunk { id: *b"fmt ", payload: pcm16_stereo_fmt_payload(44_100) },
                Chunk { id: *b"LIST", payload: info_payload },
                Chunk { id: *b"data", payload: vec![0_u8; 40] },
            ],
        };
        let _ = wav::read_from_riff(&riff);
        let _ = wav::apply_to_riff(&mut riff, &TrackMetadata::default(), &MetadataWriteOptions::default());

        let _ = artwork::inspect_artwork_bytes(&bytes);
        let _ = artwork::inspect_image_c2pa(&bytes);
        let _ = artwork::strip_image_c2pa(&bytes);
    }

    #[test]
    fn tag_patch_keep_is_identity_and_merge_is_associative(
        a_title in prop::option::of(safe_tag_text()),
        b_title in prop::option::of(safe_tag_text()),
        c_title in prop::option::of(safe_tag_text()),
    ) {
        let to_patch = |opt: Option<String>| TagPatch {
            title: match opt {
                Some(v) => FieldPatch::Set(v),
                None => FieldPatch::Keep,
            },
            ..TagPatch::default()
        };
        let a = to_patch(a_title);
        let b = to_patch(b_title);
        let c = to_patch(c_title);
        let keep = TagPatch::default();
        prop_assert_eq!(a.merge(&keep), a.clone());
        prop_assert_eq!(keep.merge(&a), a.clone());
        prop_assert_eq!(a.merge(&b).merge(&c), a.merge(&b.merge(&c)));
    }
}

#[test]
fn id3v2_handles_iso_and_free_string_dates_across_v24_and_v23() {
    for date in ["2026", "2026-11-29", "Summer 2026"] {
        let meta = TrackMetadata {
            date: Some(date.to_owned()),
            ..TrackMetadata::default()
        };
        for policy in [Id3v2VersionPolicy::V24Utf8, Id3v2VersionPolicy::V23Utf16] {
            let opts = MetadataWriteOptions {
                id3v2_version: policy,
                ..MetadataWriteOptions::default()
            };
            let (bytes, _) = mp3::encode_id3v2_bytes(None, &meta, &opts).unwrap();
            if policy == Id3v2VersionPolicy::V23Utf16 && date == "2026-11-29" {
                assert!(bytes.windows(4).any(|w| w == b"TYER"));
                assert!(bytes.windows(4).any(|w| w == b"TDAT"));
            }
            let parsed = super::id3v2::parse_id3v2_bytes(&bytes).unwrap();
            let decoded = super::id3v2::read_id3v2_tag(&parsed).metadata;
            assert_eq!(
                decoded.date.as_deref(),
                Some(date),
                "date {date:?} failed for {policy:?}"
            );
        }
    }
}

#[test]
fn vorbis_comments_support_all_read_aliases_without_dropping_extra_fields() {
    let mut vc = lofty::ogg::VorbisComments::new();
    vc.push("ALBUM_ARTIST".into(), "Alias Album Artist".into());
    vc.push("TRACKNUMBER".into(), "5".into());
    vc.push("TOTALTRACKS".into(), "10".into());
    vc.push("DISCNUMBER".into(), "2".into());
    vc.push("TOTALDISCS".into(), "3".into());
    vc.push("YEAR".into(), "2024".into());
    vc.push("DESCRIPTION".into(), "Fallback Description".into());
    vc.push("UNSYNCEDLYRICS".into(), "Alias Lyrics".into());
    vc.push("LABEL".into(), "Alias Label".into());

    let parsed = super::vorbis::read_vorbis_comments(&vc);
    assert_eq!(parsed.album_artist.as_deref(), Some("Alias Album Artist"));
    assert_eq!(parsed.track_number, Some(5));
    assert_eq!(parsed.track_total, Some(10));
    assert_eq!(parsed.disc_number, Some(2));
    assert_eq!(parsed.disc_total, Some(3));
    assert_eq!(parsed.date.as_deref(), Some("2024"));
    assert_eq!(parsed.comment.as_deref(), Some("Fallback Description"));
    assert_eq!(parsed.lyrics.as_deref(), Some("Alias Lyrics"));
    assert_eq!(parsed.publisher.as_deref(), Some("Alias Label"));
    assert!(parsed.custom.is_empty());

    // When BOTH primary COMMENT and alias DESCRIPTION exist, DESCRIPTION stays in custom.
    vc.push("COMMENT".into(), "Primary Comment".into());
    let both = super::vorbis::read_vorbis_comments(&vc);
    assert_eq!(both.comment.as_deref(), Some("Primary Comment"));
    assert_eq!(
        both.custom.get("DESCRIPTION"),
        Some(&vec!["Fallback Description".to_owned()])
    );
}

#[test]
fn wav_list_info_aliases_ialb_iprt_and_ieng_map_cleanly_and_normalize_on_sync() {
    let list_info = make_list_info_chunk(&[
        (b"INAM", b"Legacy Title\0"),
        (b"IART", b"Legacy Artist\0"),
        (b"IALB", b"Legacy Album\0"),
        (b"IPRT", b"7/14\0"),
        (b"IENG", b"Sound Eng\0"),
    ]);
    let mut riff = RiffFile {
        chunks: vec![
            Chunk {
                id: *b"fmt ",
                payload: pcm16_stereo_fmt_payload(44_100),
            },
            list_info,
            Chunk {
                id: *b"data",
                payload: vec![0_u8; 400],
            },
        ],
    };

    let read = wav::read_from_riff(&riff).unwrap();
    assert_eq!(read.metadata.title.as_deref(), Some("Legacy Title"));
    assert_eq!(read.metadata.artist.as_deref(), Some("Legacy Artist"));
    assert_eq!(read.metadata.album.as_deref(), Some("Legacy Album"));
    assert_eq!(read.metadata.track_number, Some(7));
    assert_eq!(read.metadata.track_total, Some(14));
    assert_eq!(
        read.metadata.custom.get("ENGINEER"),
        Some(&vec!["Sound Eng".to_owned()])
    );

    // Writing with Id3AndListInfoSync normalizes IALB->IPRD and IPRT->ITRK cleanly.
    wav::apply_to_riff(&mut riff, &read.metadata, &MetadataWriteOptions::default()).unwrap();
    let info_chunk = riff
        .chunks
        .iter()
        .find(|c| c.id == *b"LIST" && c.payload.starts_with(b"INFO"))
        .unwrap();
    assert!(info_chunk.payload.windows(4).any(|w| w == b"IPRD"));
    assert!(!info_chunk.payload.windows(4).any(|w| w == b"IALB"));
    assert!(info_chunk.payload.windows(4).any(|w| w == b"ITRK"));
    assert!(!info_chunk.payload.windows(4).any(|w| w == b"IPRT"));

    let reread = wav::read_from_riff(&riff).unwrap();
    assert!(reread.diagnostics.wav_sync_mismatches.is_empty());
    assert_eq!(reread.metadata, read.metadata);
}

#[test]
fn unsupported_extension_returns_unsupported_format_error() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("song.m4a");
    std::fs::write(&bad, b"fake").unwrap();
    let err = read_metadata(&bad).unwrap_err();
    assert_eq!(err.code(), "unsupported_format");
    let err = write_metadata(
        &bad,
        &TrackMetadata::default(),
        &MetadataWriteOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err.code(), "unsupported_format");
}

#[test]
fn picture_slot_without_raw_bytes_strips_payload_in_json() {
    let slot: PictureSlot = artwork::picture_slot_from_embedded(
        PictureKind::CoverFront,
        Some("image/png"),
        "cover".to_owned(),
        make_test_png(8, 8, [1, 2, 3, 255]),
    );
    let compact = slot.without_raw_bytes();
    assert!(compact.raw_bytes.is_none());
    let json = serde_json::to_string(&compact).unwrap();
    assert!(
        !json.contains("raw_bytes"),
        "raw_bytes must be omitted when None: {json}"
    );
}
