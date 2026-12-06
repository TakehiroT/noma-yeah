//! Cover artwork decoding, dimension inspection, resizing, format conversion, and C2PA cleaning.

use std::io::Cursor;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{
    DynamicImage, GenericImageView, ImageEncoder, ImageFormat, ImageReader, Rgba, RgbaImage,
};

use crate::audio::c2pa;
use crate::error::{AppError, AppResult};
use crate::metadata::model::{
    sha256_hex, ArtworkOptimizeSpec, ArtworkSquareMode, ArtworkTargetFormat, ImageInput,
    PictureKind, PicturePatch, PictureSlot,
};

/// Maximum accepted artwork payload size (32 MiB, design doc §5.2).
pub const MAX_ARTWORK_BYTES: usize = 32 * 1024 * 1024;
/// Maximum accepted single side length in pixels (decompression bomb guard).
pub const MAX_ARTWORK_DIMENSION: u32 = 16_384;
/// Maximum accepted total decoded pixel count (64 MP decompression bomb guard).
pub const MAX_ARTWORK_PIXELS: u64 = 64_000_000;
/// Maximum thumbnail edge length for MCP `inspect_artwork` responses (§5.5).
pub const MAX_THUMBNAIL_PX: u32 = 512;

/// Summary returned by [`inspect_artwork_bytes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkInfo {
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
    pub sha256: String,
    pub c2pa_kind: Option<&'static str>,
}

/// Output of [`optimize_artwork`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptimizedArtwork {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub sha256: String,
    pub c2pa_stripped: bool,
    pub c2pa_location: Option<&'static str>,
}

/// Result of applying a [`PicturePatch`] to an existing artwork list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PicturePatchOutcome {
    pub pictures: Vec<PictureSlot>,
    pub c2pa_removals: Vec<String>,
}

/// Structurally inspects PNG, JPEG, or WebP bytes for a C2PA manifest store,
/// returning its location tag (`"png_cabx"`, `"jpeg_app11"`, `"webp_c2pa"`).
#[must_use]
pub fn inspect_image_c2pa(bytes: &[u8]) -> Option<&'static str> {
    c2pa::inspect_image_c2pa(bytes).map(c2pa::ImageC2paKind::location_tag)
}

/// Structurally strips C2PA from PNG, JPEG, or WebP bytes without re-encoding pixels.
/// Returns `Some((cleaned_bytes, location_tag))` when C2PA was found and removed.
#[must_use]
pub fn strip_image_c2pa(bytes: &[u8]) -> Option<(Vec<u8>, &'static str)> {
    c2pa::strip_image_bytes(bytes).map(|(clean, kind)| (clean, kind.location_tag()))
}

/// Validates and inspects PNG/JPEG/WebP bytes without performing a full pixel decode.
pub fn inspect_artwork_bytes(bytes: &[u8]) -> AppResult<ArtworkInfo> {
    if bytes.is_empty() {
        return Err(AppError::UnsupportedImageFormat(
            "artwork image is empty".into(),
        ));
    }
    if bytes.len() > MAX_ARTWORK_BYTES {
        return Err(AppError::ImageTooLarge(format!(
            "artwork size {} bytes exceeds maximum {} bytes",
            bytes.len(),
            MAX_ARTWORK_BYTES
        )));
    }

    let format = detect_supported_format(bytes)?;
    let (width, height) = read_dimensions(bytes, format)?;
    validate_dimensions(width, height)?;

    Ok(ArtworkInfo {
        mime_type: format_to_mime(format).to_owned(),
        width,
        height,
        byte_len: bytes.len(),
        sha256: sha256_hex(bytes),
        c2pa_kind: inspect_image_c2pa(bytes),
    })
}

/// Builds a [`PictureSlot`] from already-embedded picture bytes read out of an audio tag.
///
/// Tolerant by design: if an existing file contains an unusual MIME type or unreadable
/// image header, metadata reading still succeeds with `width/height = None`.
#[must_use]
pub fn picture_slot_from_embedded(
    picture_type: PictureKind,
    declared_mime: Option<&str>,
    description: String,
    bytes: Vec<u8>,
) -> PictureSlot {
    let detected = detect_supported_format(&bytes).ok();
    let (width, height) = detected
        .and_then(|fmt| read_dimensions(&bytes, fmt).ok())
        .map_or((None, None), |(w, h)| (Some(w), Some(h)));

    let mime_type = match declared_mime.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => normalize_mime(m),
        None => detected
            .map(format_to_mime)
            .unwrap_or("application/octet-stream")
            .to_owned(),
    };

    let has_c2pa = c2pa::inspect_image_c2pa(&bytes).is_some();
    let byte_len = bytes.len();
    let sha256 = sha256_hex(&bytes);

    PictureSlot {
        picture_type,
        mime_type,
        description,
        raw_bytes: Some(bytes),
        width,
        height,
        byte_len,
        sha256,
        has_c2pa,
    }
}

/// Loads raw bytes from an [`ImageInput`] with size limit enforcement.
pub fn load_image_input(input: &ImageInput) -> AppResult<Vec<u8>> {
    match input {
        ImageInput::Path { path } => {
            let meta = std::fs::metadata(path).map_err(|source| AppError::Filesystem {
                stage: "read",
                path: path.clone(),
                source,
            })?;
            if meta.len() > MAX_ARTWORK_BYTES as u64 {
                return Err(AppError::ImageTooLarge(format!(
                    "artwork file {} ({} bytes) exceeds maximum {} bytes",
                    path.display(),
                    meta.len(),
                    MAX_ARTWORK_BYTES
                )));
            }
            std::fs::read(path).map_err(|source| AppError::Filesystem {
                stage: "read",
                path: path.clone(),
                source,
            })
        }
        ImageInput::Base64 { base64, .. } => {
            // Base64 expands 3 bytes into 4 chars (+ possible whitespace); reject huge strings before decoding.
            let max_b64 = (MAX_ARTWORK_BYTES / 3 + 2) * 4 + 1024;
            if base64.len() > max_b64 {
                return Err(AppError::ImageTooLarge(format!(
                    "base64 artwork payload exceeds maximum {} bytes",
                    MAX_ARTWORK_BYTES
                )));
            }
            let cleaned: String = base64.chars().filter(|c| !c.is_whitespace()).collect();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(cleaned)
                .map_err(|e| {
                    AppError::UnsupportedImageFormat(format!("invalid base64 image: {e}"))
                })?;
            if bytes.len() > MAX_ARTWORK_BYTES {
                return Err(AppError::ImageTooLarge(format!(
                    "decoded artwork size {} bytes exceeds maximum {} bytes",
                    bytes.len(),
                    MAX_ARTWORK_BYTES
                )));
            }
            Ok(bytes)
        }
        ImageInput::Bytes { bytes, .. } => {
            if bytes.len() > MAX_ARTWORK_BYTES {
                return Err(AppError::ImageTooLarge(format!(
                    "artwork size {} bytes exceeds maximum {} bytes",
                    bytes.len(),
                    MAX_ARTWORK_BYTES
                )));
            }
            Ok(bytes.clone())
        }
    }
}

/// Resizes, squares, re-encodes, and/or strips C2PA from a PNG, JPEG, or WebP image.
///
/// When no pixel transformation or format conversion is needed (for JPEG/PNG inputs),
/// the pixel stream is preserved without generational re-compression while still
/// structurally stripping C2PA if `spec.strip_c2pa` is enabled.
/// WebP inputs are decoded and encoded to JPEG or PNG (PNG when `target_format == Keep`)
/// so the resulting artwork is universally embeddable in audio containers.
pub fn optimize_artwork(bytes: &[u8], spec: &ArtworkOptimizeSpec) -> AppResult<OptimizedArtwork> {
    let info = inspect_artwork_bytes(bytes)?;
    let source_format = detect_supported_format(bytes)?;

    let target_format = match spec.target_format {
        ArtworkTargetFormat::Keep => match source_format {
            ImageFormat::Jpeg => ImageFormat::Jpeg,
            ImageFormat::Png | ImageFormat::WebP => ImageFormat::Png,
            _ => unreachable!("validated by detect_supported_format"),
        },
        ArtworkTargetFormat::Jpeg => ImageFormat::Jpeg,
        ArtworkTargetFormat::Png => ImageFormat::Png,
    };

    let needs_square = spec.square_mode != ArtworkSquareMode::None && info.width != info.height;
    let needs_resize = spec
        .max_dimension
        .is_some_and(|max_dim| max_dim > 0 && (info.width > max_dim || info.height > max_dim));
    let needs_reformat = source_format != target_format;
    let needs_reencode = needs_square || needs_resize || needs_reformat;

    if !needs_reencode {
        let (final_bytes, c2pa_stripped, c2pa_location) = if spec.strip_c2pa {
            match strip_image_c2pa(bytes) {
                Some((clean, tag)) => (clean, true, Some(tag)),
                None => (bytes.to_vec(), false, None),
            }
        } else {
            (bytes.to_vec(), false, None)
        };
        let sha256 = sha256_hex(&final_bytes);
        return Ok(OptimizedArtwork {
            bytes: final_bytes,
            mime_type: format_to_mime(target_format).to_owned(),
            width: info.width,
            height: info.height,
            sha256,
            c2pa_stripped,
            c2pa_location,
        });
    }

    let c2pa_location = info.c2pa_kind;
    let mut img = decode_validated(bytes, source_format)?;

    if needs_square {
        img = apply_square(img, spec.square_mode);
    }

    if let Some(max_dim) = spec.max_dimension {
        if max_dim == 0 {
            return Err(AppError::UnsupportedImageFormat(
                "max_dimension must be greater than zero".into(),
            ));
        }
        let (w, h) = img.dimensions();
        if w > max_dim || h > max_dim {
            img = img.resize(max_dim, max_dim, FilterType::Lanczos3);
        }
    }

    let (width, height) = img.dimensions();
    let encoded = encode_image(&img, target_format, spec.jpeg_quality.unwrap_or(85))?;
    if encoded.len() > MAX_ARTWORK_BYTES {
        return Err(AppError::ImageTooLarge(format!(
            "encoded artwork size {} bytes exceeds maximum {} bytes",
            encoded.len(),
            MAX_ARTWORK_BYTES
        )));
    }
    let sha256 = sha256_hex(&encoded);

    // Re-encoding emits a fresh JPEG/PNG bitstream without C2PA segments/chunks.
    Ok(OptimizedArtwork {
        bytes: encoded,
        mime_type: format_to_mime(target_format).to_owned(),
        width,
        height,
        sha256,
        c2pa_stripped: c2pa_location.is_some(),
        c2pa_location,
    })
}

/// Prepares an [`ImageInput`] into an embeddable [`PictureSlot`], applying optional
/// optimization and C2PA stripping.
pub fn prepare_picture_slot(
    picture_type: PictureKind,
    description: String,
    input: &ImageInput,
    optimize: Option<&ArtworkOptimizeSpec>,
    strip_c2pa: bool,
) -> AppResult<(PictureSlot, Option<&'static str>)> {
    let raw = load_image_input(input)?;
    let effective_spec = match optimize {
        Some(spec) => ArtworkOptimizeSpec {
            strip_c2pa: spec.strip_c2pa || strip_c2pa,
            ..spec.clone()
        },
        None => ArtworkOptimizeSpec {
            max_dimension: None,
            square_mode: ArtworkSquareMode::None,
            target_format: ArtworkTargetFormat::Keep,
            jpeg_quality: None,
            strip_c2pa,
        },
    };
    let optimized = optimize_artwork(&raw, &effective_spec)?;
    let has_c2pa = c2pa::inspect_image_c2pa(&optimized.bytes).is_some();
    let byte_len = optimized.bytes.len();
    let slot = PictureSlot {
        picture_type,
        mime_type: optimized.mime_type,
        description,
        raw_bytes: Some(optimized.bytes),
        width: Some(optimized.width),
        height: Some(optimized.height),
        byte_len,
        sha256: optimized.sha256,
        has_c2pa,
    };
    let removed = optimized
        .c2pa_stripped
        .then_some(optimized.c2pa_location)
        .flatten();
    Ok((slot, removed))
}

/// Generates a JPEG thumbnail bounded by `max_px` (clamped to `1..=512`) for visual preview.
pub fn make_thumbnail_jpeg(bytes: &[u8], max_px: u32) -> AppResult<Vec<u8>> {
    let target_px = max_px.clamp(1, MAX_THUMBNAIL_PX);
    let spec = ArtworkOptimizeSpec {
        max_dimension: Some(target_px),
        square_mode: ArtworkSquareMode::None,
        target_format: ArtworkTargetFormat::Jpeg,
        jpeg_quality: Some(80),
        strip_c2pa: true,
    };
    Ok(optimize_artwork(bytes, &spec)?.bytes)
}

/// Decodes PNG/JPEG/WebP artwork bytes into an RGBA8 thumbnail bounded by `max_px`
/// (clamped to `1..=512`), enforcing all decompression-bomb limits.
pub fn decode_rgba_thumbnail(bytes: &[u8], max_px: u32) -> AppResult<(u32, u32, Vec<u8>)> {
    let _info = inspect_artwork_bytes(bytes)?;
    let source_format = detect_supported_format(bytes)?;
    let mut img = decode_validated(bytes, source_format)?;
    let target_px = max_px.clamp(1, MAX_THUMBNAIL_PX);
    let (w, h) = img.dimensions();
    if w > target_px || h > target_px {
        img = img.resize(target_px, target_px, FilterType::Triangle);
    }
    let rgba = img.to_rgba8();
    let (rw, rh) = rgba.dimensions();
    Ok((rw, rh, rgba.into_raw()))
}

/// Validates and encodes raw RGBA8 pixels (e.g. from OS clipboard `Ctrl+V`) into PNG bytes.
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> AppResult<Vec<u8>> {
    validate_dimensions(width, height)?;
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| AppError::ImageTooLarge("clipboard image dimensions overflow".into()))?;
    if rgba.len() != expected_len {
        return Err(AppError::UnsupportedImageFormat(format!(
            "clipboard RGBA buffer length {} does not match {width}x{height}x4 ({expected_len})",
            rgba.len()
        )));
    }
    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|e| AppError::UnsupportedImageFormat(format!("PNG encode failed: {e}")))?;
    if out.len() > MAX_ARTWORK_BYTES {
        return Err(AppError::ImageTooLarge(format!(
            "encoded clipboard PNG ({} bytes) exceeds maximum {} bytes",
            out.len(),
            MAX_ARTWORK_BYTES
        )));
    }
    Ok(out)
}

/// Applies a [`PicturePatch`] onto an existing slice of [`PictureSlot`]s.
pub fn apply_picture_patch(
    existing: &[PictureSlot],
    patch: &PicturePatch,
    strip_c2pa: bool,
) -> AppResult<PicturePatchOutcome> {
    let mut pictures = existing.to_vec();
    let mut c2pa_removals = Vec::new();

    match patch {
        PicturePatch::Keep => {}
        PicturePatch::ReplaceFront { image, optimize } => {
            let (slot, removed) = prepare_picture_slot(
                PictureKind::CoverFront,
                String::new(),
                image,
                optimize.as_ref(),
                strip_c2pa,
            )?;
            if let Some(tag) = removed {
                c2pa_removals.push(format!("input_artwork:{tag}"));
            }
            if let Some(pos) = pictures
                .iter()
                .position(|p| p.picture_type == PictureKind::CoverFront)
            {
                pictures[pos] = slot;
            } else {
                pictures.insert(0, slot);
            }
        }
        PicturePatch::ReplaceAll {
            picture_type,
            description,
            image,
            optimize,
        } => {
            let (slot, removed) = prepare_picture_slot(
                *picture_type,
                description.clone(),
                image,
                optimize.as_ref(),
                strip_c2pa,
            )?;
            if let Some(tag) = removed {
                c2pa_removals.push(format!("input_artwork:{tag}"));
            }
            pictures = vec![slot];
        }
        PicturePatch::Add {
            picture_type,
            description,
            image,
            optimize,
        } => {
            let (slot, removed) = prepare_picture_slot(
                *picture_type,
                description.clone(),
                image,
                optimize.as_ref(),
                strip_c2pa,
            )?;
            if let Some(tag) = removed {
                c2pa_removals.push(format!("input_artwork:{tag}"));
            }
            pictures.push(slot);
        }
        PicturePatch::RemoveIndices { indices } => {
            let mut idx = 0_usize;
            pictures.retain(|_| {
                let keep = !indices.contains(&idx);
                idx += 1;
                keep
            });
        }
        PicturePatch::RemoveTypes { picture_types } => {
            pictures.retain(|p| !picture_types.contains(&p.picture_type));
        }
        PicturePatch::ClearAll => {
            pictures.clear();
        }
        PicturePatch::OptimizeExisting { optimize } => {
            let effective = ArtworkOptimizeSpec {
                strip_c2pa: optimize.strip_c2pa || strip_c2pa,
                ..optimize.clone()
            };
            for (idx, pic) in pictures.iter_mut().enumerate() {
                let Some(raw) = pic.raw_bytes.as_deref() else {
                    continue;
                };
                let opt = optimize_artwork(raw, &effective)?;
                if opt.c2pa_stripped {
                    if let Some(tag) = opt.c2pa_location {
                        c2pa_removals.push(format!("picture[{idx}]:{tag}"));
                    }
                }
                pic.mime_type = opt.mime_type;
                pic.width = Some(opt.width);
                pic.height = Some(opt.height);
                pic.byte_len = opt.bytes.len();
                pic.sha256 = opt.sha256;
                pic.has_c2pa = c2pa::inspect_image_c2pa(&opt.bytes).is_some();
                pic.raw_bytes = Some(opt.bytes);
            }
        }
    }

    if strip_c2pa {
        for (idx, pic) in pictures.iter_mut().enumerate() {
            if let Some(raw) = pic.raw_bytes.as_deref() {
                if let Some((clean, tag)) = strip_image_c2pa(raw) {
                    c2pa_removals.push(format!("picture[{idx}]:{tag}"));
                    pic.byte_len = clean.len();
                    pic.sha256 = sha256_hex(&clean);
                    pic.has_c2pa = false;
                    pic.raw_bytes = Some(clean);
                }
            }
        }
    }

    Ok(PicturePatchOutcome {
        pictures,
        c2pa_removals,
    })
}

fn detect_supported_format(bytes: &[u8]) -> AppResult<ImageFormat> {
    let format = image::guess_format(bytes)
        .map_err(|e| AppError::UnsupportedImageFormat(format!("unrecognized image header: {e}")))?;
    match format {
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP => Ok(format),
        other => Err(AppError::UnsupportedImageFormat(format!(
            "unsupported image format {other:?}; supported: PNG, JPEG, WebP"
        ))),
    }
}

fn read_dimensions(bytes: &[u8], format: ImageFormat) -> AppResult<(u32, u32)> {
    ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|e| {
            AppError::UnsupportedImageFormat(format!("failed to read image dimensions: {e}"))
        })
}

fn validate_dimensions(width: u32, height: u32) -> AppResult<()> {
    if width == 0 || height == 0 {
        return Err(AppError::UnsupportedImageFormat(
            "image dimensions must be non-zero".into(),
        ));
    }
    if width > MAX_ARTWORK_DIMENSION || height > MAX_ARTWORK_DIMENSION {
        return Err(AppError::ImageTooLarge(format!(
            "image dimensions {width}x{height} exceed maximum edge {MAX_ARTWORK_DIMENSION}"
        )));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_ARTWORK_PIXELS {
        return Err(AppError::ImageTooLarge(format!(
            "image pixel count {pixels} exceeds maximum {MAX_ARTWORK_PIXELS}"
        )));
    }
    Ok(())
}

fn decode_validated(bytes: &[u8], format: ImageFormat) -> AppResult<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(decoder_limits());
    reader
        .decode()
        .map_err(|e| AppError::UnsupportedImageFormat(format!("failed to decode image: {e}")))
}

fn decoder_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_ARTWORK_DIMENSION);
    limits.max_image_height = Some(MAX_ARTWORK_DIMENSION);
    limits.max_alloc = Some(MAX_ARTWORK_PIXELS * 4 + 16 * 1024 * 1024);
    limits
}

fn apply_square(img: DynamicImage, mode: ArtworkSquareMode) -> DynamicImage {
    let (w, h) = img.dimensions();
    if w == h {
        return img;
    }
    match mode {
        ArtworkSquareMode::None => img,
        ArtworkSquareMode::CropCenter => {
            let side = w.min(h);
            let x = (w - side) / 2;
            let y = (h - side) / 2;
            img.crop_imm(x, y, side, side)
        }
        ArtworkSquareMode::Pad => {
            let side = w.max(h);
            let mut canvas = RgbaImage::from_pixel(side, side, Rgba([0, 0, 0, 255]));
            let x = i64::from((side - w) / 2);
            let y = i64::from((side - h) / 2);
            image::imageops::overlay(&mut canvas, &img.to_rgba8(), x, y);
            DynamicImage::ImageRgba8(canvas)
        }
    }
}

fn encode_image(img: &DynamicImage, format: ImageFormat, jpeg_quality: u8) -> AppResult<Vec<u8>> {
    let mut out = Vec::new();
    match format {
        ImageFormat::Jpeg => {
            let rgb = composite_over_black_rgb(img);
            let quality = jpeg_quality.clamp(1, 100);
            let encoder = JpegEncoder::new_with_quality(&mut out, quality);
            encoder
                .write_image(
                    &rgb,
                    rgb.width(),
                    rgb.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|e| AppError::Metadata(format!("JPEG encode failed: {e}")))?;
        }
        ImageFormat::Png => {
            let rgba = img.to_rgba8();
            let encoder = PngEncoder::new(&mut out);
            encoder
                .write_image(
                    &rgba,
                    rgba.width(),
                    rgba.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|e| AppError::Metadata(format!("PNG encode failed: {e}")))?;
        }
        other => {
            return Err(AppError::UnsupportedImageFormat(format!(
                "cannot encode target artwork format {other:?}"
            )));
        }
    }
    Ok(out)
}

fn composite_over_black_rgb(img: &DynamicImage) -> image::RgbImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    image::RgbImage::from_fn(w, h, |x, y| {
        let Rgba([r, g, b, a]) = *rgba.get_pixel(x, y);
        if a == 255 {
            image::Rgb([r, g, b])
        } else {
            let alpha = u16::from(a);
            image::Rgb([
                ((u16::from(r) * alpha) / 255) as u8,
                ((u16::from(g) * alpha) / 255) as u8,
                ((u16::from(b) * alpha) / 255) as u8,
            ])
        }
    })
}

const fn format_to_mime(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Png => "image/png",
        ImageFormat::WebP => "image/webp",
        _ => "application/octet-stream",
    }
}

fn normalize_mime(mime: &str) -> String {
    if mime.eq_ignore_ascii_case("image/jpg") || mime.eq_ignore_ascii_case("image/jpeg") {
        "image/jpeg".to_owned()
    } else if mime.eq_ignore_ascii_case("image/png") {
        "image/png".to_owned()
    } else if mime.eq_ignore_ascii_case("image/webp") {
        "image/webp".to_owned()
    } else {
        mime.to_ascii_lowercase()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn make_test_png(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let img = RgbaImage::from_pixel(width, height, Rgba(color));
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(&img, width, height, image::ExtendedColorType::Rgba8)
            .expect("encode test png");
        out
    }

    pub(crate) fn make_test_jpeg(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(width, height, image::Rgb(color));
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 90)
            .write_image(&img, width, height, image::ExtendedColorType::Rgb8)
            .expect("encode test jpeg");
        out
    }

    fn inject_png_cabx(png: &[u8]) -> Vec<u8> {
        // Insert a minimal `caBX` chunk right after IHDR (8 signature + 25 IHDR = 33 bytes).
        let ihdr_end = 33;
        let payload = b"c2pa-manifest-placeholder";
        let mut chunk = (payload.len() as u32).to_be_bytes().to_vec();
        chunk.extend_from_slice(b"caBX");
        chunk.extend_from_slice(payload);
        chunk.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        [&png[..ihdr_end], &chunk[..], &png[ihdr_end..]].concat()
    }

    #[test]
    fn optimize_preserves_pixels_without_reencode_when_only_stripping_c2pa() {
        let clean = make_test_png(120, 120, [10, 20, 30, 255]);
        let dirty = inject_png_cabx(&clean);

        let spec = ArtworkOptimizeSpec {
            max_dimension: Some(1000),
            square_mode: ArtworkSquareMode::None,
            target_format: ArtworkTargetFormat::Keep,
            jpeg_quality: None,
            strip_c2pa: true,
        };
        let out = optimize_artwork(&dirty, &spec).unwrap();
        assert!(out.c2pa_stripped);
        assert_eq!(out.c2pa_location, Some("png_cabx"));
        assert_eq!(out.bytes, clean, "pixel data must survive byte-for-byte");
        assert_eq!((out.width, out.height), (120, 120));
        assert_eq!(out.mime_type, "image/png");
    }

    #[test]
    fn optimize_resizes_crops_pads_and_converts_to_jpeg() {
        let rect = make_test_png(400, 200, [200, 80, 40, 255]);

        let cropped = optimize_artwork(
            &rect,
            &ArtworkOptimizeSpec {
                max_dimension: Some(100),
                square_mode: ArtworkSquareMode::CropCenter,
                target_format: ArtworkTargetFormat::Jpeg,
                jpeg_quality: Some(85),
                strip_c2pa: true,
            },
        )
        .unwrap();
        assert_eq!((cropped.width, cropped.height), (100, 100));
        assert_eq!(cropped.mime_type, "image/jpeg");

        let padded = optimize_artwork(
            &rect,
            &ArtworkOptimizeSpec {
                max_dimension: Some(256),
                square_mode: ArtworkSquareMode::Pad,
                target_format: ArtworkTargetFormat::Png,
                jpeg_quality: None,
                strip_c2pa: true,
            },
        )
        .unwrap();
        assert_eq!((padded.width, padded.height), (256, 256));
        assert_eq!(padded.mime_type, "image/png");
    }

    fn png_crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                if crc & 1 == 1 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    #[test]
    fn rejects_unsupported_and_oversized_images() {
        let err = inspect_artwork_bytes(b"not an image").unwrap_err();
        assert_eq!(err.code(), "unsupported_image_format");
        assert_eq!(err.stage(), "artwork");

        let err = inspect_artwork_bytes(&[]).unwrap_err();
        assert_eq!(err.code(), "unsupported_image_format");

        // Construct a valid-CRC PNG IHDR claiming 20000x20000 without allocating pixel data.
        let mut huge_png = make_test_png(1, 1, [0, 0, 0, 255]);
        huge_png[16..20].copy_from_slice(&20_000_u32.to_be_bytes());
        huge_png[20..24].copy_from_slice(&20_000_u32.to_be_bytes());
        let crc = png_crc32(&huge_png[12..29]);
        huge_png[29..33].copy_from_slice(&crc.to_be_bytes());
        let err = inspect_artwork_bytes(&huge_png).unwrap_err();
        assert_eq!(err.code(), "image_too_large");

        // Also reject raw payloads exceeding MAX_ARTWORK_BYTES via load_image_input.
        let oversized = vec![0_u8; MAX_ARTWORK_BYTES + 1];
        let err = load_image_input(&ImageInput::Bytes {
            bytes: oversized,
            mime_type: None,
        })
        .unwrap_err();
        assert_eq!(err.code(), "image_too_large");
    }

    #[test]
    fn apply_picture_patch_covers_all_mutation_modes() {
        let img1 = make_test_png(40, 40, [255, 0, 0, 255]);
        let img2 = make_test_png(40, 40, [0, 255, 0, 255]);
        let img3 = make_test_jpeg(80, 40, [0, 0, 255]);

        // Add front + back
        let res = apply_picture_patch(
            &[],
            &PicturePatch::Add {
                picture_type: PictureKind::CoverFront,
                description: "front".into(),
                image: ImageInput::Bytes {
                    bytes: img1.clone(),
                    mime_type: None,
                },
                optimize: None,
            },
            true,
        )
        .unwrap();
        assert_eq!(res.pictures.len(), 1);

        let res = apply_picture_patch(
            &res.pictures,
            &PicturePatch::Add {
                picture_type: PictureKind::CoverBack,
                description: "back".into(),
                image: ImageInput::Bytes {
                    bytes: img2.clone(),
                    mime_type: None,
                },
                optimize: None,
            },
            true,
        )
        .unwrap();
        assert_eq!(res.pictures.len(), 2);

        // OptimizeExisting shrinks & converts to JPEG
        let res = apply_picture_patch(
            &res.pictures,
            &PicturePatch::OptimizeExisting {
                optimize: ArtworkOptimizeSpec {
                    max_dimension: Some(20),
                    square_mode: ArtworkSquareMode::None,
                    target_format: ArtworkTargetFormat::Jpeg,
                    jpeg_quality: Some(80),
                    strip_c2pa: true,
                },
            },
            true,
        )
        .unwrap();
        assert_eq!(res.pictures[0].mime_type, "image/jpeg");
        assert_eq!(res.pictures[0].width, Some(20));

        // RemoveTypes drops CoverBack, leaving CoverFront
        let res = apply_picture_patch(
            &res.pictures,
            &PicturePatch::RemoveTypes {
                picture_types: vec![PictureKind::CoverBack],
            },
            true,
        )
        .unwrap();
        assert_eq!(res.pictures.len(), 1);
        assert_eq!(res.pictures[0].picture_type, PictureKind::CoverFront);

        // ReplaceAll replaces everything with Media
        let res = apply_picture_patch(
            &res.pictures,
            &PicturePatch::ReplaceAll {
                picture_type: PictureKind::Media,
                description: "disc".into(),
                image: ImageInput::Bytes {
                    bytes: img3,
                    mime_type: None,
                },
                optimize: None,
            },
            true,
        )
        .unwrap();
        assert_eq!(res.pictures.len(), 1);
        assert_eq!(res.pictures[0].picture_type, PictureKind::Media);

        // RemoveIndices & ClearAll
        let res = apply_picture_patch(
            &res.pictures,
            &PicturePatch::RemoveIndices { indices: vec![0] },
            true,
        )
        .unwrap();
        assert!(res.pictures.is_empty());

        let with_one = apply_picture_patch(
            &[],
            &PicturePatch::ReplaceFront {
                image: ImageInput::Bytes {
                    bytes: img1,
                    mime_type: None,
                },
                optimize: None,
            },
            true,
        )
        .unwrap();
        assert_eq!(with_one.pictures.len(), 1);
        let cleared =
            apply_picture_patch(&with_one.pictures, &PicturePatch::ClearAll, true).unwrap();
        assert!(cleared.pictures.is_empty());
    }

    #[test]
    fn base64_input_and_thumbnail_generation_work() {
        let jpeg = make_test_jpeg(600, 300, [40, 120, 200]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        let loaded = load_image_input(&ImageInput::Base64 {
            base64: b64,
            mime_type: "image/jpeg".into(),
        })
        .unwrap();
        assert_eq!(loaded, jpeg);

        let thumb = make_thumbnail_jpeg(&jpeg, 128).unwrap();
        let info = inspect_artwork_bytes(&thumb).unwrap();
        assert_eq!(info.mime_type, "image/jpeg");
        assert_eq!(info.width, 128);
        assert_eq!(info.height, 64);
    }

    #[test]
    fn rgba_clipboard_png_encode_and_rgba_thumbnail_decode_round_trip() {
        let rgba: Vec<u8> = [20_u8, 160, 230, 255].repeat(32 * 16);
        let png = encode_rgba_to_png(32, 16, &rgba).unwrap();
        let info = inspect_artwork_bytes(&png).unwrap();
        assert_eq!(info.mime_type, "image/png");
        assert_eq!((info.width, info.height), (32, 16));

        let (tw, th, decoded) = decode_rgba_thumbnail(&png, 16).unwrap();
        assert_eq!((tw, th), (16, 8));
        assert_eq!(decoded.len(), (tw * th * 4) as usize);

        assert!(encode_rgba_to_png(0, 10, &[]).is_err());
        assert!(encode_rgba_to_png(4, 4, &[0_u8; 8]).is_err());
    }
}
