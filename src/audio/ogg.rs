//! Compact Ogg Vorbis export. Shares PCM decoding and resampling with MP3.
use std::num::{NonZeroU32, NonZeroU8};

use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};

use super::mp3::{decode_planar, decode_planar_chunk, maybe_resample, MAX_DIRECT_SAMPLE_RATE};
use super::riff::FmtInfo;
use super::silence::SampleCodec;
use crate::error::{AppError, AppResult};
use crate::metadata::codec::ogg::write_to_ogg_bytes;
use crate::metadata::codec::vorbis::{has_any_text_fields, has_valid_vorbis_text_fields};
use crate::metadata::model::{OggMetadataMode, TrackMetadata};

pub struct OggEncodeResult {
    pub bytes: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
}

/// Result of Ogg Vorbis encoding with optional Vorbis Comment / artwork injection.
#[derive(Debug)]
pub struct OggMetadataEncodeResult {
    pub bytes: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
    pub metadata_written: bool,
    pub artwork_embedded: bool,
    pub c2pa_removed: Vec<String>,
    pub warnings: Vec<String>,
}

pub fn encode_pcm_chunk_to_ogg(
    data: &[u8],
    fmt: &FmtInfo,
    quality: u8,
    mono: bool,
) -> AppResult<OggEncodeResult> {
    if quality > 10 {
        return Err(AppError::Audio(
            "OGG quality must be between 0 and 10".into(),
        ));
    }
    if !(1..=2).contains(&fmt.channels) || !(8_000..=192_000).contains(&fmt.sample_rate) {
        return Err(AppError::UnsupportedFormat(
            "OGG export supports mono/stereo WAV at 8–192 kHz".into(),
        ));
    }
    let encode_error = |error: vorbis_rs::VorbisError| AppError::OggEncode(error.to_string());
    const OGG_BLOCK_FRAMES: usize = 4096;

    if fmt.sample_rate <= MAX_DIRECT_SAMPLE_RATE {
        let codec = SampleCodec::for_fmt(fmt)?;
        let frame_bytes = fmt.frame_bytes();
        if frame_bytes == 0 {
            return Err(AppError::UnsupportedFormat(
                "zero-size frame in fmt chunk".into(),
            ));
        }
        if !data.len().is_multiple_of(frame_bytes) {
            return Err(AppError::UnsupportedFormat(
                "PCM data length is not a multiple of the frame size".into(),
            ));
        }

        let in_channels = usize::from(fmt.channels);
        let out_channels: u16 = if mono { 1 } else { fmt.channels };
        let sample_rate = fmt.sample_rate;
        let mut encoder = VorbisEncoderBuilder::new(
            NonZeroU32::new(sample_rate).expect("validated sample rate"),
            NonZeroU8::new(out_channels as u8).expect("validated channels"),
            Vec::new(),
        )
        .map_err(encode_error)?
        .bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
            target_quality: f32::from(quality) / 10.0,
        })
        .build()
        .map_err(encode_error)?;

        let total_frames = data.len() / frame_bytes;
        let scratch_cap = total_frames.min(OGG_BLOCK_FRAMES);
        let mut left = Vec::with_capacity(scratch_cap);
        let mut right = Vec::with_capacity(if in_channels == 2 { scratch_cap } else { 0 });

        // Stream-decode 4096-frame blocks directly into Vorbis without allocating
        // a full-clip planar f32 buffer or a per-block heap Vec<&[f32]>.
        let chunk_bytes = OGG_BLOCK_FRAMES * frame_bytes;
        for chunk in data.chunks(chunk_bytes) {
            decode_planar_chunk(chunk, codec, in_channels, &mut left, &mut right)?;
            if mono && in_channels == 2 {
                for (l, &r) in left.iter_mut().zip(&right) {
                    *l = *l * 0.5 + r * 0.5;
                }
                encoder
                    .encode_audio_block([left.as_slice()])
                    .map_err(encode_error)?;
            } else if in_channels == 1 {
                encoder
                    .encode_audio_block([left.as_slice()])
                    .map_err(encode_error)?;
            } else {
                encoder
                    .encode_audio_block([left.as_slice(), right.as_slice()])
                    .map_err(encode_error)?;
            }
        }
        let bytes = encoder.finish().map_err(encode_error)?;
        return Ok(OggEncodeResult {
            bytes,
            sample_rate,
            channels: out_channels,
        });
    }

    let planar = decode_planar(data, fmt)?;
    let (mut planar, sample_rate, _) = maybe_resample(planar, fmt)?;
    if mono && planar.len() == 2 {
        let right = planar.pop().expect("stereo channel");
        for (left, right) in planar[0].iter_mut().zip(right) {
            *left = *left * 0.5 + right * 0.5;
        }
    }
    let channels = planar.len() as u16;
    let mut encoder = VorbisEncoderBuilder::new(
        NonZeroU32::new(sample_rate).expect("validated sample rate"),
        NonZeroU8::new(channels as u8).expect("validated channels"),
        Vec::new(),
    )
    .map_err(encode_error)?
    .bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr {
        target_quality: f32::from(quality) / 10.0,
    })
    .build()
    .map_err(encode_error)?;
    // Feed bounded blocks instead of duplicating the entire clip in the C encoder.
    let total = planar[0].len();
    for start in (0..total).step_by(OGG_BLOCK_FRAMES) {
        let end = (start + OGG_BLOCK_FRAMES).min(total);
        if planar.len() == 1 {
            encoder
                .encode_audio_block([&planar[0][start..end]])
                .map_err(encode_error)?;
        } else {
            encoder
                .encode_audio_block([&planar[0][start..end], &planar[1][start..end]])
                .map_err(encode_error)?;
        }
    }
    let bytes = encoder.finish().map_err(encode_error)?;
    Ok(OggEncodeResult {
        bytes,
        sample_rate,
        channels,
    })
}

/// Encodes PCM data to Ogg Vorbis and optionally injects Vorbis Comment /
/// `METADATA_BLOCK_PICTURE` metadata according to `mode`.
///
/// - [`OggMetadataMode::None`] leaves the freshly encoded Ogg stream completely
///   untouched (minimal file size by default).
/// - [`OggMetadataMode::TextOnly`] writes text and custom Vorbis comments only.
/// - [`OggMetadataMode::Full`] writes both text comments and embedded artwork.
pub fn encode_pcm_chunk_to_ogg_with_metadata(
    data: &[u8],
    fmt: &FmtInfo,
    quality: u8,
    mono: bool,
    metadata: Option<&TrackMetadata>,
    mode: OggMetadataMode,
    strip_c2pa: bool,
) -> AppResult<OggMetadataEncodeResult> {
    let encoded = encode_pcm_chunk_to_ogg(data, fmt, quality, mono)?;
    let Some(meta) = metadata else {
        return Ok(OggMetadataEncodeResult {
            bytes: encoded.bytes,
            sample_rate: encoded.sample_rate,
            channels: encoded.channels,
            metadata_written: false,
            artwork_embedded: false,
            c2pa_removed: Vec::new(),
            warnings: Vec::new(),
        });
    };

    let has_any_text = has_any_text_fields(meta);
    let has_valid_text = has_valid_vorbis_text_fields(meta);
    let has_pictures = meta.pictures.iter().any(|pic| pic.raw_bytes.is_some());
    let should_invoke_writer = match mode {
        OggMetadataMode::None => false,
        OggMetadataMode::TextOnly => has_any_text,
        OggMetadataMode::Full => has_any_text || has_pictures,
    };

    if !should_invoke_writer {
        return Ok(OggMetadataEncodeResult {
            bytes: encoded.bytes,
            sample_rate: encoded.sample_rate,
            channels: encoded.channels,
            metadata_written: false,
            artwork_embedded: false,
            c2pa_removed: Vec::new(),
            warnings: Vec::new(),
        });
    }

    let (bytes, outcome) = write_to_ogg_bytes(encoded.bytes, meta, mode, strip_c2pa)?;
    let artwork_embedded = mode == OggMetadataMode::Full && has_pictures;
    let metadata_written = has_valid_text || artwork_embedded;
    Ok(OggMetadataEncodeResult {
        bytes,
        sample_rate: encoded.sample_rate,
        channels: encoded.channels,
        metadata_written,
        artwork_embedded,
        c2pa_removed: outcome.c2pa_removed,
        warnings: outcome.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use vorbis_rs::VorbisDecoder;

    #[test]
    fn empty_audio_is_decodable_and_non_finite_samples_are_rejected() {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_IEEE_FLOAT,
            channels: 1,
            sample_rate: 8_000,
            byte_rate: 32_000,
            block_align: 4,
            bits_per_sample: 32,
            sub_format_tag: None,
        };
        let result = encode_pcm_chunk_to_ogg(&[], &fmt, 1, true).unwrap();
        let mut decoder = VorbisDecoder::new(Cursor::new(result.bytes)).unwrap();
        assert_eq!(decoder.sampling_frequency().get(), 8_000);
        assert!(decoder.decode_audio_block().unwrap().is_none());
        for sample in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(matches!(
                encode_pcm_chunk_to_ogg(&sample.to_le_bytes(), &fmt, 3, false),
                Err(AppError::UnsupportedFormat(_))
            ));
        }
    }

    #[test]
    fn ogg_metadata_modes_none_text_only_and_full_preserve_audio_decoding() {
        use std::collections::BTreeMap;

        use crate::audio::c2pa::tests::png_with_c2pa;
        use crate::metadata::artwork::picture_slot_from_embedded;
        use crate::metadata::codec::ogg as ogg_codec;
        use crate::metadata::model::PictureKind;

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
        let mut data = Vec::new();
        for i in 0..sample_rate / 4 {
            let s = ((i as f32 * 440.0 * std::f32::consts::TAU / sample_rate as f32).sin()
                * 10_000.0) as i16;
            data.extend_from_slice(&s.to_le_bytes());
            data.extend_from_slice(&s.to_le_bytes());
        }

        let raw_base = encode_pcm_chunk_to_ogg(&data, &fmt, 3, false).unwrap();
        let meta = TrackMetadata {
            title: Some("Sample BGM".to_owned()),
            artist: Some("Nayu".to_owned()),
            custom: BTreeMap::from([
                ("MOOD".to_owned(), vec!["Chill".to_owned()]),
                ("BAD=KEY".to_owned(), vec!["Ignored".to_owned()]),
            ]),
            pictures: vec![picture_slot_from_embedded(
                PictureKind::CoverFront,
                Some("image/png"),
                "Cover".to_owned(),
                png_with_c2pa(),
            )],
            ..TrackMetadata::default()
        };

        // 1. None: minimal-size output (same size as raw encode, zero tags/pictures).
        //    Note: each VorbisEncoderBuilder call assigns a fresh random Ogg stream serial
        //    number, so we assert equal byte length and empty Vorbis comments rather than
        //    cross-call header byte equality.
        let none_res = encode_pcm_chunk_to_ogg_with_metadata(
            &data,
            &fmt,
            3,
            false,
            Some(&meta),
            OggMetadataMode::None,
            true,
        )
        .unwrap();
        assert_eq!(none_res.bytes.len(), raw_base.bytes.len());
        assert!(!none_res.metadata_written);
        assert!(!none_res.artwork_embedded);
        assert!(none_res.c2pa_removed.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let none_path = dir.path().join("none.ogg");
        std::fs::write(&none_path, &none_res.bytes).unwrap();
        assert!(ogg_codec::read_path(&none_path)
            .unwrap()
            .metadata
            .is_empty());

        // 2. TextOnly: writes Vorbis comments, excludes pictures, warns on invalid key.
        let text_res = encode_pcm_chunk_to_ogg_with_metadata(
            &data,
            &fmt,
            3,
            false,
            Some(&meta),
            OggMetadataMode::TextOnly,
            true,
        )
        .unwrap();
        assert!(text_res.metadata_written);
        assert!(!text_res.artwork_embedded);
        assert!(!text_res.warnings.is_empty());

        let text_path = dir.path().join("text.ogg");
        std::fs::write(&text_path, &text_res.bytes).unwrap();
        let text_snap = ogg_codec::read_path(&text_path).unwrap();
        assert_eq!(text_snap.metadata.title.as_deref(), Some("Sample BGM"));
        assert_eq!(
            text_snap.metadata.custom.get("MOOD"),
            Some(&vec!["Chill".to_owned()])
        );
        assert!(text_snap.metadata.pictures.is_empty());

        // 3. Full: writes text + picture and strips C2PA from picture.
        let full_res = encode_pcm_chunk_to_ogg_with_metadata(
            &data,
            &fmt,
            3,
            false,
            Some(&meta),
            OggMetadataMode::Full,
            true,
        )
        .unwrap();
        assert!(full_res.metadata_written);
        assert!(full_res.artwork_embedded);
        assert_eq!(full_res.c2pa_removed, vec!["picture[0]:png_cabx"]);

        let full_path = dir.path().join("full.ogg");
        std::fs::write(&full_path, &full_res.bytes).unwrap();
        let full_snap = ogg_codec::read_path(&full_path).unwrap();
        assert_eq!(full_snap.metadata.title.as_deref(), Some("Sample BGM"));
        assert_eq!(full_snap.metadata.pictures.len(), 1);
        assert!(!full_snap.metadata.pictures[0].has_c2pa);
        assert!(full_snap.diagnostics.c2pa_locations.is_empty());

        // Audio stream in both TextOnly and Full decodes cleanly with VorbisDecoder.
        for ogg_bytes in [&text_res.bytes, &full_res.bytes] {
            let mut decoder = VorbisDecoder::new(Cursor::new(ogg_bytes)).unwrap();
            assert_eq!(decoder.sampling_frequency().get(), sample_rate);
            assert_eq!(decoder.channels().get(), 2);
            let mut frames = 0_usize;
            while let Some(block) = decoder.decode_audio_block().unwrap() {
                frames += block.samples()[0].len();
            }
            assert!(
                (frames as i64 - i64::from(sample_rate / 4)).abs() <= 4,
                "decoded {frames} frames"
            );
        }
    }
}
