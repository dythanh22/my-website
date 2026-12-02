use anyhow::{Context, anyhow, bail};
use chrono::Utc;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, DynamicImage, ImageEncoder, ImageFormat, ImageReader, Limits};
use img_parts::jpeg::Jpeg;
use img_parts::png::Png;
use img_parts::webp::WebP;
use img_parts::{Bytes, ImageEXIF, ImageICC};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use uuid::Uuid;

pub const MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024; // 10 MiB
pub const MAX_IMAGE_DIM: u32 = 10_000;
pub const MAX_DECODE_PIXELS: u64 = 40_000_000;
pub const MAX_DECODE_ALLOC_BYTES: u64 = 160 * 1024 * 1024;
pub const PROCESS_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct MediaPipeline {
    semaphore: Arc<Semaphore>,
    max_concurrent: usize,
}

impl MediaPipeline {
    pub fn new(max_concurrent: usize) -> Self {
        let permits = max_concurrent.clamp(1, 16);
        Self {
            semaphore: Arc::new(Semaphore::new(permits)),
            max_concurrent: permits,
        }
    }

    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }

    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }
}

#[derive(Debug, Clone)]
pub struct StoredMedia {
    pub id: String,
    pub sha256: String,
    pub storage_path: String,
    pub mime_type: String,
    pub width: i64,
    pub height: i64,
    pub dominant_tint: Option<String>,
}

#[derive(Debug)]
struct ProcessedImage {
    bytes: Vec<u8>,
    ext: &'static str,
    mime_type: &'static str,
    width: i64,
    height: i64,
    dominant_tint: Option<String>,
    sha256: String,
}

fn detect_format(bytes: &[u8]) -> anyhow::Result<(ImageFormat, &'static str, &'static str)> {
    let fmt = image::guess_format(bytes).context("Unsupported or corrupt image format")?;
    match fmt {
        ImageFormat::Png => Ok((fmt, "png", "image/png")),
        ImageFormat::Jpeg => Ok((fmt, "jpg", "image/jpeg")),
        ImageFormat::WebP => Ok((fmt, "webp", "image/webp")),
        ImageFormat::Gif => Ok((fmt, "gif", "image/gif")),
        other => bail!("Unsupported image format: {other:?}"),
    }
}

fn read_exif_orientation(bytes: &[u8]) -> u32 {
    let mut cursor = Cursor::new(bytes);
    let Ok(exif_data) = exif::Reader::new().read_from_container(&mut cursor) else {
        return 1;
    };
    exif_data
        .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .unwrap_or(1)
}

fn apply_exif_orientation(img: DynamicImage, orientation: u32) -> DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

fn extract_icc_and_has_metadata(fmt: ImageFormat, bytes: &[u8]) -> (Option<Bytes>, bool) {
    match fmt {
        ImageFormat::Jpeg => {
            if let Ok(jpeg) = Jpeg::from_bytes(Bytes::copy_from_slice(bytes)) {
                let icc = jpeg.icc_profile();
                let has_exif = jpeg.exif().is_some();
                let has_xmp_or_com = jpeg.segments().iter().any(|seg| {
                    let m = seg.marker();
                    // APP1 (EXIF/XMP = 0xE1), APP13 (IPTC = 0xED), COM (0xFE)
                    m == 0xE1 || m == 0xED || m == 0xFE
                });
                return (icc, has_exif || has_xmp_or_com);
            }
            (None, false)
        }
        ImageFormat::Png => {
            if let Ok(png) = Png::from_bytes(Bytes::copy_from_slice(bytes)) {
                let icc = png.icc_profile();
                let has_meta = png.exif().is_some()
                    || png.chunks().iter().any(|c| {
                        let k = c.kind();
                        k == *b"tEXt" || k == *b"iTXt" || k == *b"zTXt" || k == *b"eXIf"
                    });
                return (icc, has_meta);
            }
            (None, false)
        }
        ImageFormat::WebP => {
            if let Ok(webp) = WebP::from_bytes(Bytes::copy_from_slice(bytes)) {
                let icc = webp.icc_profile();
                let has_meta = webp.exif().is_some()
                    || webp.chunks().iter().any(|c| {
                        let id = c.id();
                        id == *b"EXIF" || id == *b"XMP "
                    });
                return (icc, has_meta);
            }
            (None, false)
        }
        _ => (None, false),
    }
}

fn attach_icc_and_strip_metadata(
    fmt: ImageFormat,
    encoded: Vec<u8>,
    icc: Option<Bytes>,
) -> anyhow::Result<Vec<u8>> {
    match fmt {
        ImageFormat::Jpeg => {
            let mut jpeg = Jpeg::from_bytes(Bytes::from(encoded))
                .map_err(|e| anyhow!("Failed parsing re-encoded JPEG: {e}"))?;
            jpeg.set_exif(None);
            if let Some(profile) = icc {
                jpeg.set_icc_profile(Some(profile));
            }
            let mut out = Vec::new();
            jpeg.encoder()
                .write_to(&mut out)
                .context("Failed serializing JPEG with ICC profile")?;
            Ok(out)
        }
        ImageFormat::Png => {
            let mut png = Png::from_bytes(Bytes::from(encoded))
                .map_err(|e| anyhow!("Failed parsing re-encoded PNG: {e}"))?;
            png.set_exif(None);
            if let Some(profile) = icc {
                png.set_icc_profile(Some(profile));
            }
            let mut out = Vec::new();
            png.encoder()
                .write_to(&mut out)
                .context("Failed serializing PNG with ICC profile")?;
            Ok(out)
        }
        ImageFormat::WebP => {
            let mut webp = WebP::from_bytes(Bytes::from(encoded))
                .map_err(|e| anyhow!("Failed parsing WebP container: {e}"))?;
            // Strip both EXIF and XMP metadata chunks explicitly.
            webp.remove_chunks_by_id(*b"XMP ");
            webp.set_exif(None);
            webp.set_icc_profile(icc);
            // If VP8X remains (e.g. for ICCP or alpha), clear the XMP flag bit (0x04)
            // because img-parts only recalculates ICC/EXIF bits on VP8X.
            if let Some(vp8x) = webp
                .chunks_mut()
                .iter_mut()
                .find(|chunk| chunk.id() == *b"VP8X")
                && let img_parts::riff::RiffContent::Data(data) = vp8x.content_mut()
                && !data.is_empty()
            {
                let mut patched = data.to_vec();
                patched[0] &= !0x04;
                *data = Bytes::from(patched);
            }
            let mut out = Vec::new();
            webp.encoder()
                .write_to(&mut out)
                .context("Failed serializing stripped WebP container")?;

            // Verify stripped WebP still parses cleanly and contains no EXIF or XMP chunks.
            let verified = WebP::from_bytes(Bytes::copy_from_slice(&out))
                .map_err(|e| anyhow!("Stripped WebP failed container verification: {e}"))?;
            if verified.exif().is_some()
                || verified
                    .chunks()
                    .iter()
                    .any(|c| c.id() == *b"EXIF" || c.id() == *b"XMP ")
            {
                bail!("WebP metadata stripping failed verification");
            }
            let mut verify_dec = ImageReader::with_format(Cursor::new(&out), ImageFormat::WebP);
            verify_dec.limits(decode_limits());
            verify_dec
                .decode()
                .context("Stripped WebP failed pixel decode verification")?;
            Ok(out)
        }
        _ => Ok(encoded),
    }
}

fn compute_dominant_tint(img: &DynamicImage) -> Option<String> {
    let small = img.thumbnail(16, 16).to_rgba8();
    let (mut r_sum, mut g_sum, mut b_sum, mut count) = (0u64, 0u64, 0u64, 0u64);
    for px in small.pixels() {
        if px[3] < 32 {
            continue;
        }
        r_sum += px[0] as u64;
        g_sum += px[1] as u64;
        b_sum += px[2] as u64;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    Some(format!(
        "#{:02x}{:02x}{:02x}",
        (r_sum / count) as u8,
        (g_sum / count) as u8,
        (b_sum / count) as u8
    ))
}

fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    limits
}

/// Pure CPU image validation, EXIF orientation normalization, EXIF/XMP stripping,
/// and ICC profile preservation. Intended to run inside `spawn_blocking` while holding
/// a `MediaPipeline` semaphore permit.
fn process_image_sync(raw_bytes: Vec<u8>) -> anyhow::Result<ProcessedImage> {
    if raw_bytes.is_empty() {
        bail!("Image payload is empty");
    }
    if raw_bytes.len() > MAX_UPLOAD_BYTES {
        bail!("Image exceeds maximum allowed size of 10 MiB");
    }

    let (fmt, ext, mime_type) = detect_format(&raw_bytes)?;
    let orientation = read_exif_orientation(&raw_bytes);
    let (icc_profile, has_metadata) = extract_icc_and_has_metadata(fmt, &raw_bytes);

    let mut reader = ImageReader::with_format(Cursor::new(&raw_bytes), fmt);
    reader.limits(decode_limits());
    let (raw_w, raw_h) = reader
        .into_dimensions()
        .context("Failed reading image dimensions")?;
    if raw_w == 0 || raw_h == 0 {
        bail!("Image has invalid zero dimensions");
    }
    if (raw_w as u64) * (raw_h as u64) > MAX_DECODE_PIXELS {
        bail!("Image pixel count exceeds 40M pixel limit");
    }

    // Always decode to verify payload integrity (rejects truncated/corrupt files like corrupt.png)
    let mut decoder = ImageReader::with_format(Cursor::new(&raw_bytes), fmt);
    decoder.limits(decode_limits());
    let decoded = decoder
        .decode()
        .context("Corrupt or unreadable image payload")?;

    let needs_transform = orientation != 1;
    let needs_rewrite = needs_transform || has_metadata;

    let (final_bytes, final_ext, final_mime, final_img) = if !needs_rewrite {
        // Already clean and upright — keep original compressed bytes without quality loss
        (raw_bytes, ext, mime_type, decoded)
    } else {
        let upright = if needs_transform {
            apply_exif_orientation(decoded, orientation)
        } else {
            decoded
        };

        match fmt {
            ImageFormat::Jpeg => {
                let rgb = upright.to_rgb8();
                let mut encoded = Vec::new();
                let mut enc = JpegEncoder::new_with_quality(&mut encoded, 85);
                enc.encode(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    ColorType::Rgb8.into(),
                )
                .context("Failed re-encoding normalized JPEG")?;
                let with_icc = attach_icc_and_strip_metadata(fmt, encoded, icc_profile)?;
                (with_icc, "jpg", "image/jpeg", upright)
            }
            ImageFormat::Png => {
                let rgba = upright.to_rgba8();
                let mut encoded = Vec::new();
                let enc = PngEncoder::new(&mut encoded);
                enc.write_image(
                    rgba.as_raw(),
                    rgba.width(),
                    rgba.height(),
                    ColorType::Rgba8.into(),
                )
                .context("Failed re-encoding normalized PNG")?;
                let with_icc = attach_icc_and_strip_metadata(fmt, encoded, icc_profile)?;
                (with_icc, "png", "image/png", upright)
            }
            ImageFormat::WebP => {
                // Re-encode WebP with metadata stripped as PNG if orientation changed, or strip chunks cleanly
                if needs_transform {
                    let rgba = upright.to_rgba8();
                    let mut encoded = Vec::new();
                    let enc = PngEncoder::new(&mut encoded);
                    enc.write_image(
                        rgba.as_raw(),
                        rgba.width(),
                        rgba.height(),
                        ColorType::Rgba8.into(),
                    )
                    .context("Failed re-encoding rotated WebP as PNG")?;
                    let with_icc =
                        attach_icc_and_strip_metadata(ImageFormat::Png, encoded, icc_profile)?;
                    (with_icc, "png", "image/png", upright)
                } else {
                    let stripped =
                        attach_icc_and_strip_metadata(ImageFormat::WebP, raw_bytes, icc_profile)?;
                    (stripped, "webp", "image/webp", upright)
                }
            }
            ImageFormat::Gif => (raw_bytes, "gif", "image/gif", upright),
            _ => bail!("Unsupported format for rewrite"),
        }
    };

    let width = final_img.width() as i64;
    let height = final_img.height() as i64;
    let dominant_tint = compute_dominant_tint(&final_img);
    let sha256 = hex::encode(Sha256::digest(&final_bytes));

    Ok(ProcessedImage {
        bytes: final_bytes,
        ext: final_ext,
        mime_type: final_mime,
        width,
        height,
        dominant_tint,
        sha256,
    })
}

/// Validates, normalizes (EXIF orientation + ICC preservation + EXIF/XMP stripping),
/// writes atomically to `media_dir`, and upserts `media_assets` in a short SQLite transaction.
///
/// The semaphore permit is acquired BEFORE `spawn_blocking` and moved inside the blocking closure
/// so CPU/memory concurrency is strictly bounded to `MEDIA_MAX_CONCURRENT`.
pub async fn process_and_store_upload(
    pipeline: &MediaPipeline,
    pool: &SqlitePool,
    media_dir: &Path,
    raw_bytes: Vec<u8>,
    alt_default: Option<&str>,
) -> anyhow::Result<StoredMedia> {
    if raw_bytes.is_empty() {
        bail!("Please select an image file to upload.");
    }
    if raw_bytes.len() > MAX_UPLOAD_BYTES {
        bail!("Uploaded file exceeds the 10 MiB limit.");
    }

    let permit = tokio::time::timeout(PROCESS_TIMEOUT, pipeline.semaphore.clone().acquire_owned())
        .await
        .map_err(|_| anyhow!("Image processing queue timed out"))?
        .map_err(|_| anyhow!("Image processing semaphore closed"))?;

    let processed = tokio::time::timeout(
        PROCESS_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            let _held_permit = permit;
            process_image_sync(raw_bytes)
        }),
    )
    .await
    .map_err(|_| anyhow!("Image processing timed out"))?
    .context("Image processing worker panicked")??;

    // Stage bytes atomically to disk BEFORE opening the SQLite write transaction.
    fs::create_dir_all(media_dir)
        .with_context(|| format!("Failed creating media dir {}", media_dir.display()))?;
    let storage_name = format!("{}.{}", processed.sha256, processed.ext);
    let final_path = media_dir.join(&storage_name);
    if !final_path.exists() {
        let tmp_path = media_dir.join(format!(".tmp-{}-{}", Uuid::new_v4(), storage_name));
        fs::write(&tmp_path, &processed.bytes)
            .with_context(|| format!("Failed writing staged media {}", tmp_path.display()))?;
        if let Err(err) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).context("Failed moving staged media into place");
        }
    }

    // Short SQLite write transaction: never holds DB lock while decoding/re-encoding.
    let mut tx = pool.begin().await?;
    let existing: Option<(String, String)> =
        sqlx::query_as("SELECT id, storage_path FROM media_assets WHERE sha256 = ? LIMIT 1")
            .bind(&processed.sha256)
            .fetch_optional(&mut *tx)
            .await?;

    let (id, storage_path) = if let Some((existing_id, existing_path)) = existing {
        (existing_id, existing_path)
    } else {
        let new_id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO media_assets (id, sha256, storage_path, mime_type, width, height, dominant_tint, alt_default, created_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&new_id)
        .bind(&processed.sha256)
        .bind(&storage_name)
        .bind(processed.mime_type)
        .bind(processed.width)
        .bind(processed.height)
        .bind(&processed.dominant_tint)
        .bind(alt_default.map(str::trim).filter(|s| !s.is_empty()))
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        (new_id, storage_name)
    };
    tx.commit().await?;

    Ok(StoredMedia {
        id,
        sha256: processed.sha256,
        storage_path,
        mime_type: processed.mime_type.to_string(),
        width: processed.width,
        height: processed.height,
        dominant_tint: processed.dominant_tint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbImage;
    use img_parts::jpeg::{JpegSegment, markers};

    /// Builds a minimal big-endian TIFF EXIF block containing Orientation = `orientation`.
    fn build_exif_orientation_payload(orientation: u16) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"Exif\0\0");
        // TIFF header: big-endian ("MM"), magic 42, offset to IFD0 = 8
        buf.extend_from_slice(b"MM");
        buf.extend_from_slice(&42u16.to_be_bytes());
        buf.extend_from_slice(&8u32.to_be_bytes());
        // IFD0: 1 entry
        buf.extend_from_slice(&1u16.to_be_bytes());
        // Tag 0x0112 (Orientation), Type 3 (SHORT), Count 1, Value (2 bytes + 2 padding)
        buf.extend_from_slice(&0x0112u16.to_be_bytes());
        buf.extend_from_slice(&3u16.to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(&orientation.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes());
        // Next IFD offset = 0
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf
    }

    fn make_jpeg_with_exif_xmp_icc(w: u32, h: u32, orientation: u16) -> Vec<u8> {
        let mut img = RgbImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([(x * 255 / w.max(1)) as u8, (y * 255 / h.max(1)) as u8, 120]);
        }
        let mut raw_jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut raw_jpeg, 90)
            .encode(img.as_raw(), w, h, ColorType::Rgb8.into())
            .unwrap();

        let mut jpeg = Jpeg::from_bytes(Bytes::from(raw_jpeg)).unwrap();
        // Inject EXIF APP1 (without "Exif\0\0" because img-parts set_exif prepends it? Wait: verify!)
        let mut exif_tiff = build_exif_orientation_payload(orientation);
        // img-parts set_exif takes raw TIFF payload after "Exif\0\0"
        let tiff_only = exif_tiff.split_off(6);
        jpeg.set_exif(Some(Bytes::from(tiff_only)));

        // Inject XMP APP1 segment (private metadata to be stripped)
        let mut xmp_payload = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        xmp_payload.extend_from_slice(b"<x:xmpmeta>GPS-Secret-Location</x:xmpmeta>");
        jpeg.segments_mut().insert(
            1,
            JpegSegment::new_with_contents(markers::APP1, Bytes::from(xmp_payload)),
        );

        // Inject ICC profile (Display-P3 / custom marker to be preserved)
        let icc_payload = b"TEST_ICC_PROFILE_BYTES_1234567890".to_vec();
        jpeg.set_icc_profile(Some(Bytes::from(icc_payload)));

        let mut out = Vec::new();
        jpeg.encoder().write_to(&mut out).unwrap();
        out
    }

    #[test]
    fn portrait_exif_orientation_6_rotates_strips_exif_xmp_and_preserves_icc() {
        // Raw sensor is 60x30 with EXIF Orientation=6 (rotate 90 CW -> upright 30x60)
        let input = make_jpeg_with_exif_xmp_icc(60, 30, 6);
        assert_eq!(read_exif_orientation(&input), 6);

        let processed = process_image_sync(input).expect("process JPEG");
        assert_eq!(processed.mime_type, "image/jpeg");
        assert_eq!(
            processed.width, 30,
            "width should become 30 after 90° CW rotation"
        );
        assert_eq!(
            processed.height, 60,
            "height should become 60 after 90° CW rotation"
        );

        // Output must have EXIF & XMP stripped, ICC preserved
        assert_eq!(read_exif_orientation(&processed.bytes), 1);
        let parsed = Jpeg::from_bytes(Bytes::copy_from_slice(&processed.bytes)).unwrap();
        assert!(parsed.exif().is_none(), "EXIF must be stripped");
        assert!(
            !processed
                .bytes
                .windows(b"GPS-Secret-Location".len())
                .any(|w| w == b"GPS-Secret-Location"),
            "XMP must be stripped"
        );
        let icc = parsed.icc_profile().expect("ICC profile must be preserved");
        assert_eq!(icc.as_ref(), b"TEST_ICC_PROFILE_BYTES_1234567890");
    }

    #[test]
    fn clean_png_without_metadata_passes_without_reencode() {
        let img = RgbImage::from_pixel(24, 16, image::Rgb([40, 80, 120]));
        let mut raw_png = Vec::new();
        PngEncoder::new(&mut raw_png)
            .write_image(img.as_raw(), 24, 16, ColorType::Rgb8.into())
            .unwrap();
        let original_len = raw_png.len();
        let processed = process_image_sync(raw_png).expect("clean PNG");
        assert_eq!(processed.mime_type, "image/png");
        assert_eq!(processed.width, 24);
        assert_eq!(processed.height, 16);
        assert_eq!(processed.bytes.len(), original_len);
    }

    #[test]
    fn upright_webp_strips_xmp_clears_vp8x_flag_preserves_icc_and_decodes() {
        use image::codecs::webp::WebPEncoder;
        use img_parts::riff::{RiffChunk, RiffContent};

        let img = RgbImage::from_pixel(32, 20, image::Rgb([70, 140, 210]));
        let mut raw_webp = Vec::new();
        WebPEncoder::new_lossless(&mut raw_webp)
            .encode(img.as_raw(), 32, 20, ColorType::Rgb8.into())
            .unwrap();

        let mut webp = WebP::from_bytes(Bytes::from(raw_webp)).unwrap();
        let icc_payload = b"WEBP_DISPLAY_P3_ICC_PROFILE".to_vec();
        webp.set_icc_profile(Some(Bytes::from(icc_payload.clone())));
        webp.chunks_mut().push(RiffChunk::new(
            *b"XMP ",
            RiffContent::Data(Bytes::from_static(
                b"<x:xmpmeta>SecretWebpLocation-42</x:xmpmeta>",
            )),
        ));
        // Explicitly set the XMP flag bit (0x04) in VP8X like real cameras/editors do
        if let Some(vp8x) = webp.chunks_mut().iter_mut().find(|c| c.id() == *b"VP8X")
            && let RiffContent::Data(data) = vp8x.content_mut()
        {
            let mut patched = data.to_vec();
            patched[0] |= 0x04;
            *data = Bytes::from(patched);
        }

        let mut input = Vec::new();
        webp.encoder().write_to(&mut input).unwrap();
        assert!(
            input
                .windows(b"SecretWebpLocation-42".len())
                .any(|w| w == b"SecretWebpLocation-42")
        );

        let processed = process_image_sync(input).expect("process WebP with XMP + ICC");
        assert_eq!(processed.mime_type, "image/webp");
        assert_eq!(processed.width, 32);
        assert_eq!(processed.height, 20);
        assert!(
            !processed
                .bytes
                .windows(b"SecretWebpLocation-42".len())
                .any(|w| w == b"SecretWebpLocation-42"),
            "XMP payload must be stripped from WebP output"
        );

        let parsed = WebP::from_bytes(Bytes::copy_from_slice(&processed.bytes)).unwrap();
        assert!(!parsed.has_chunk(*b"XMP "), "XMP chunk must be removed");
        assert!(!parsed.has_chunk(*b"EXIF"), "EXIF chunk must be absent");
        let icc = parsed.icc_profile().expect("ICC profile must be preserved");
        assert_eq!(icc.as_ref(), icc_payload.as_slice());
        if let Some(vp8x) = parsed.chunk_by_id(*b"VP8X")
            && let Some(data) = vp8x.content().data()
        {
            assert_eq!(
                data[0] & 0x04,
                0,
                "VP8X XMP flag bit must be cleared after stripping XMP"
            );
        }

        // Confirm resulting WebP decodes cleanly as an image
        let decoded = ImageReader::with_format(Cursor::new(&processed.bytes), ImageFormat::WebP)
            .decode()
            .expect("stripped WebP must decode cleanly");
        assert_eq!((decoded.width(), decoded.height()), (32, 20));
    }

    #[test]
    fn webp_metadata_strip_error_never_falls_back_to_raw_bytes() {
        let invalid = b"RIFF\x10\x00\x00\x00WEBPbad-chunk".to_vec();
        let err = attach_icc_and_strip_metadata(ImageFormat::WebP, invalid, None)
            .expect_err("invalid WebP container must fail instead of returning raw bytes");
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn corrupt_payload_is_rejected() {
        let corrupt = b"\x89PNG\r\n\x1a\nnot-a-valid-png-body".to_vec();
        let err = process_image_sync(corrupt).expect_err("corrupt image must fail");
        assert!(!err.to_string().is_empty());
    }
}
