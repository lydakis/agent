//! An image file as `read` sends it to the model: as it is when it is
//! small enough, else scaled down or re-encoded, as Claude Code's Read
//! sends one.
use crate::{Error, Result, codec::Image};
use base64::Engine;
use image::{GenericImageView, ImageFormat, imageops::FilterType};

/// The longest side a picture is sent at: what Anthropic's models see at
/// most, and under the 2000 pixels it allows once a request holds more
/// than 20 pictures.
const LONGEST: u32 = crate::codec::LONGEST_SIDE;
/// The most bytes a picture is sent with as it is, or as a PNG: the
/// context is measured in bytes, so a larger one goes as a JPEG, well
/// under the 5 MB Anthropic takes for one.
const MOST_BYTES: usize = 1024 * 1024;
/// Past this size, a PNG is recompressed losslessly (stripping unused alpha
/// and using best DEFLATE + adaptive filtering) and replaced when that saves
/// meaningful bytes; smaller PNGs stay untouched.
const COMPACT_BYTES: usize = 64 * 1024;
const JPEG_QUALITY: u8 = 85;

/// The most pixels a picture may have to be scaled: decoding one takes
/// four bytes a pixel, and a small file can hold a large picture.
const MOST_PIXELS: u64 = 64 << 20;

/// `read` of the file `load` reads, in a blocking worker and one picture at
/// a time: decoding and scaling are CPU work that would hold up every bot on
/// the daemon's thread, and each one can take hundreds of megabytes while it
/// runs. The file is loaded only in its turn, so a read that waits holds no
/// copy of it, and the worker holds the turn until it is done, even when its
/// caller is interrupted.
pub async fn read_apart(
    load: impl Future<Output = Result<Vec<u8>>>,
) -> Result<Option<(Image, String)>> {
    static ONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let turn = ONE
        .acquire()
        .await
        .map_err(|_| Error::new("invalid_image"))?;
    let bytes = load.await?;
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        read(&bytes)
    })
    .await
    .map_err(|_| Error::new("invalid_image"))?
}

/// The format, media type and name of a picture of one of the four kinds
/// providers take, from its first bytes.
pub fn kind(bytes: &[u8]) -> Option<(ImageFormat, &'static str, &'static str)> {
    Some(match bytes {
        [0x89, b'P', b'N', b'G', ..] => (ImageFormat::Png, "image/png", "PNG"),
        [0xff, 0xd8, 0xff, ..] => (ImageFormat::Jpeg, "image/jpeg", "JPEG"),
        [b'G', b'I', b'F', b'8', ..] => (ImageFormat::Gif, "image/gif", "GIF"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => (ImageFormat::WebP, "image/webp", "WebP"),
        _ => return None,
    })
}

/// Whether every pixel in `image` is fully opaque.
fn is_opaque(image: &image::DynamicImage) -> bool {
    match image {
        image::DynamicImage::ImageRgba8(img) => img.pixels().all(|p| p.0[3] == 255),
        image::DynamicImage::ImageLumaA8(img) => img.pixels().all(|p| p.0[1] == 255),
        image::DynamicImage::ImageRgba16(img) => img.pixels().all(|p| p.0[3] == u16::MAX),
        image::DynamicImage::ImageLumaA16(img) => img.pixels().all(|p| p.0[1] == u16::MAX),
        image::DynamicImage::ImageRgba32F(img) => img.pixels().all(|p| p.0[3] >= 1.0),
        other => !other.color().has_alpha(),
    }
}

/// `image` as 24-bit RGB, compositing any alpha over white so transparent
/// diagrams do not turn black on a JPEG fallback.
fn rgb_over_white(image: &image::DynamicImage) -> image::RgbImage {
    if !image.color().has_alpha() {
        return image.to_rgb8();
    }
    let owned;
    let rgba = match image {
        image::DynamicImage::ImageRgba8(img) => img,
        _ => {
            owned = image.to_rgba8();
            &owned
        }
    };
    let (w, h) = rgba.dimensions();
    let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
    for &[r, g, b, a] in rgba.pixels().map(|p| &p.0) {
        if a == 255 {
            rgb.extend_from_slice(&[r, g, b]);
        } else if a == 0 {
            rgb.extend_from_slice(&[255, 255, 255]);
        } else {
            let alpha = u16::from(a);
            let inv = 255 - alpha;
            let blend = |c: u8| ((u16::from(c) * alpha + 255 * inv + 127) / 255) as u8;
            rgb.extend_from_slice(&[blend(r), blend(g), blend(b)]);
        }
    }
    image::RgbImage::from_raw(w, h, rgb).expect("rgb buffer matches image dimensions")
}

fn encode_jpeg(image: &image::DynamicImage) -> image::ImageResult<Vec<u8>> {
    let mut data = Vec::new();
    image::DynamicImage::ImageRgb8(rgb_over_white(image)).write_with_encoder(
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, JPEG_QUALITY),
    )?;
    Ok(data)
}

/// Encode `image` losslessly as a PNG with best DEFLATE and adaptive
/// filtering, dropping an all-opaque alpha channel without changing bit depth.
fn encode_png(image: &image::DynamicImage, opaque: bool) -> image::ImageResult<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
    let mut data = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut data, CompressionType::Best, PngFilter::Adaptive);
    if opaque {
        match image {
            image::DynamicImage::ImageRgba8(_) => {
                image::DynamicImage::ImageRgb8(image.to_rgb8()).write_with_encoder(encoder)?;
            }
            image::DynamicImage::ImageLumaA8(_) => {
                image::DynamicImage::ImageLuma8(image.to_luma8()).write_with_encoder(encoder)?;
            }
            image::DynamicImage::ImageRgba16(_) => {
                image::DynamicImage::ImageRgb16(image.to_rgb16()).write_with_encoder(encoder)?;
            }
            image::DynamicImage::ImageLumaA16(_) => {
                image::DynamicImage::ImageLuma16(image.to_luma16()).write_with_encoder(encoder)?;
            }
            _ => image.write_with_encoder(encoder)?,
        }
    } else {
        image.write_with_encoder(encoder)?;
    }
    Ok(data)
}

/// The picture an image file holds, with a line for the model on what it
/// is; `None` for a file that is not one of the four kinds providers take.
fn read(bytes: &[u8]) -> Result<Option<(Image, String)>> {
    let Some((format, orig_media_type, kind)) = kind(bytes) else {
        return Ok(None);
    };
    let unreadable = |e: image::ImageError| {
        Error::with(
            "invalid_image",
            format!("a {kind} image that cannot be read: {e}"),
        )
    };
    let (width, height) = image::ImageReader::with_format(std::io::Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(unreadable)?;
    let size = bytes.len();
    let resized = width.max(height) > LONGEST;
    let fits_as_is = !resized
        && match format {
            ImageFormat::Png => size <= COMPACT_BYTES,
            _ => size <= MOST_BYTES,
        };
    let (media_type, data, line) = if fits_as_is {
        (
            orig_media_type,
            bytes.to_vec(),
            format!("a {kind} image, {width}×{height}, {size} bytes; it follows"),
        )
    } else {
        if u64::from(width) * u64::from(height) > MOST_PIXELS {
            return Err(Error::with(
                "image_limit",
                format!(
                    "a {kind} image of {width}×{height} pixels is too large to scale; the most is 64 megapixels"
                ),
            ));
        }
        // A wide pixel format can still take more than four bytes a pixel.
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(4 * MOST_PIXELS);
        let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
        reader.limits(limits);
        let picture = reader.decode().map_err(unreadable)?;
        let opaque = is_opaque(&picture);
        let picture = if resized && opaque && matches!(picture, image::DynamicImage::ImageRgba8(_))
        {
            image::DynamicImage::ImageRgb8(picture.into_rgb8())
        } else {
            picture
        };
        let scaled = match resized {
            true => picture.resize(LONGEST, LONGEST, FilterType::CatmullRom),
            false => picture,
        };
        let (w, h) = scaled.dimensions();
        // A photograph stays a JPEG; anything else is a lossless PNG unless
        // that is still past MOST_BYTES, when a JPEG keeps it under the limit.
        let (media_type, data, changed) = if format == ImageFormat::Jpeg {
            let jpeg = encode_jpeg(&scaled).map_err(unreadable)?;
            if !resized && jpeg.len() >= size {
                (orig_media_type, bytes.to_vec(), false)
            } else {
                ("image/jpeg", jpeg, true)
            }
        } else {
            let best = encode_png(&scaled, opaque).map_err(unreadable)?;
            if !resized && format == ImageFormat::Png {
                let (png, changed) = if size <= MOST_BYTES {
                    if best.len() <= size * 98 / 100 {
                        (best, true)
                    } else {
                        (bytes.to_vec(), false)
                    }
                } else if best.len() < size {
                    (best, true)
                } else {
                    (bytes.to_vec(), false)
                };
                if png.len() <= MOST_BYTES {
                    ("image/png", png, changed)
                } else {
                    (
                        "image/jpeg",
                        encode_jpeg(&scaled).map_err(unreadable)?,
                        true,
                    )
                }
            } else if best.len() <= MOST_BYTES {
                ("image/png", best, true)
            } else {
                (
                    "image/jpeg",
                    encode_jpeg(&scaled).map_err(unreadable)?,
                    true,
                )
            }
        };
        let line = if !changed {
            format!("a {kind} image, {width}×{height}, {size} bytes; it follows")
        } else if (w, h) == (width, height) {
            format!(
                "a {kind} image, {width}×{height}, {size} bytes; it follows as a {} of {} bytes",
                media_type[6..].to_uppercase(),
                data.len()
            )
        } else {
            format!("a {kind} image, {width}×{height}, {size} bytes; it follows scaled to {w}×{h}")
        };
        (media_type, data, line)
    };
    let image = Image {
        media_type: media_type.to_owned(),
        data: base64::engine::general_purpose::STANDARD.encode(data),
    };
    Ok(Some((image, line)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut data = Vec::new();
        image::DynamicImage::new_rgb8(width, height)
            .write_to(&mut std::io::Cursor::new(&mut data), ImageFormat::Png)
            .unwrap();
        data
    }

    fn decoded(image: &Image) -> image::DynamicImage {
        let data = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .unwrap();
        image::load_from_memory(&data).unwrap()
    }

    #[test]
    fn a_picture_that_fits_goes_as_it_is_and_a_large_one_scaled() {
        let small = png(800, 600);
        let (image, line) = read(&small).unwrap().unwrap();
        assert_eq!(image.media_type, "image/png");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&image.data)
                .unwrap(),
            small
        );
        assert!(line.starts_with("a PNG image, 800×600,"), "{line}");
        let (image, line) = read(&png(2880, 1800)).unwrap().unwrap();
        assert_eq!(decoded(&image).dimensions(), (1568, 980));
        assert!(line.ends_with("scaled to 1568×980"), "{line}");
        // A photograph stays a JPEG.
        let mut jpeg = Vec::new();
        image::DynamicImage::new_rgb8(3000, 2000)
            .write_to(&mut std::io::Cursor::new(&mut jpeg), ImageFormat::Jpeg)
            .unwrap();
        let (image, _) = read(&jpeg).unwrap().unwrap();
        assert_eq!(image.media_type, "image/jpeg");
        assert_eq!(decoded(&image).dimensions(), (1568, 1045));
        // One that fits but is heavy goes as a JPEG of the same size.
        let mut seed = 1_u32;
        let noise = image::RgbImage::from_fn(1200, 900, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(seed >> 24) as u8, (seed >> 16) as u8, (seed >> 8) as u8])
        });
        let mut heavy = Vec::new();
        noise
            .write_to(&mut std::io::Cursor::new(&mut heavy), ImageFormat::Png)
            .unwrap();
        assert!(heavy.len() > MOST_BYTES);
        let (image, line) = read(&heavy).unwrap().unwrap();
        assert_eq!(image.media_type, "image/jpeg");
        assert_eq!(decoded(&image).dimensions(), (1200, 900));
        assert!(line.contains("it follows as a JPEG of"), "{line}");
    }

    #[test]
    fn a_picture_too_large_to_scale_is_refused_before_it_is_decoded() {
        // A small PNG that says it is 12000 × 12000: decoded, 432 MB.
        let mut bomb = png(10, 10);
        bomb[16..20].copy_from_slice(&12000u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&12000u32.to_be_bytes());
        let crc = bomb[12..29].iter().fold(!0u32, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
            })
        });
        bomb[29..33].copy_from_slice(&(!crc).to_be_bytes());
        let error = read(&bomb).unwrap_err();
        assert_eq!(error.code, "image_limit");
        assert!(error.to_string().contains("12000×12000"), "{error}");
    }

    #[test]
    fn other_files_are_not_pictures_and_a_broken_one_says_so() {
        assert!(read(b"%PDF-1.7").unwrap().is_none());
        assert!(read(b"text").unwrap().is_none());
        let error = read(b"\x89PNG\r\n\x1a\nbroken").unwrap_err();
        assert_eq!(error.code, "invalid_image");
    }

    fn textured_rgba(width: u32, height: u32, transparent: bool) -> image::RgbaImage {
        let mut seed = 0x9e37_79b9_u32;
        image::RgbaImage::from_fn(width, height, |x, y| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let grain = ((seed >> 24) & 0x0f) as u8;
            let r = ((x * 230 / width.max(1)) as u8).saturating_add(grain);
            let g = ((y * 230 / height.max(1)) as u8).saturating_add(grain / 2);
            let b = ((((x + y) * 230 / (width + height).max(1)) as u8) ^ ((x / 32) as u8))
                .saturating_add(grain / 3);
            let a = if !transparent {
                255
            } else if x < width / 4 {
                0
            } else if x < width / 2 {
                128
            } else {
                255
            };
            image::Rgba([r, g, b, a])
        })
    }

    #[test]
    fn lossless_png_compaction_is_pixel_exact_and_keeps_jpeg_only_past_most_bytes() {
        // Textured opaque RGBA PNG (like a screenshot) in (64 KiB, 1 MiB):
        // stays lossless PNG, drops alpha to 24-bit RGB8, shrinks measurably,
        // and matches every pixel identically.
        let orig_opaque = textured_rgba(900, 600, false);
        let mut opaque_png = Vec::new();
        image::DynamicImage::ImageRgba8(orig_opaque.clone())
            .write_to(&mut std::io::Cursor::new(&mut opaque_png), ImageFormat::Png)
            .unwrap();
        assert!(
            opaque_png.len() > COMPACT_BYTES && opaque_png.len() < MOST_BYTES,
            "expected test PNG in (64 KiB, 1 MiB), got {}",
            opaque_png.len()
        );
        let (image, line) = read(&opaque_png).unwrap().unwrap();
        let out = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .unwrap();
        assert_eq!(image.media_type, "image/png");
        let img = decoded(&image);
        assert_eq!(img.color(), image::ColorType::Rgb8);
        assert_eq!(img.into_rgba8(), orig_opaque);
        assert!(
            out.len() < opaque_png.len() * 85 / 100,
            "expected >15% lossless reduction: {} -> {} bytes",
            opaque_png.len(),
            out.len()
        );
        assert!(line.contains("it follows as a PNG of"), "{line}");

        // Small PNG (<= 64 KiB) stays byte-for-byte untouched.
        let mut small_png = Vec::new();
        image::DynamicImage::ImageRgba8(textured_rgba(120, 90, false))
            .write_to(&mut std::io::Cursor::new(&mut small_png), ImageFormat::Png)
            .unwrap();
        assert!(small_png.len() <= COMPACT_BYTES);
        let (image, _) = read(&small_png).unwrap().unwrap();
        assert_eq!(image.media_type, "image/png");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&image.data)
                .unwrap(),
            small_png
        );

        // Transparent PNG > 64 KiB stays PNG, preserves every pixel + alpha
        // identically, and shrinks via Best + Adaptive.
        let orig_alpha = textured_rgba(500, 400, true);
        let mut alpha_png = Vec::new();
        image::DynamicImage::ImageRgba8(orig_alpha.clone())
            .write_to(&mut std::io::Cursor::new(&mut alpha_png), ImageFormat::Png)
            .unwrap();
        assert!(
            alpha_png.len() > COMPACT_BYTES && alpha_png.len() < MOST_BYTES,
            "expected transparent PNG in (64 KiB, 1 MiB), got {}",
            alpha_png.len()
        );
        let (image, _) = read(&alpha_png).unwrap().unwrap();
        let out = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .unwrap();
        assert_eq!(image.media_type, "image/png");
        assert!(
            out.len() < alpha_png.len(),
            "expected lossless reduction: {} -> {} bytes",
            alpha_png.len(),
            out.len()
        );
        let img = decoded(&image);
        assert_eq!(img.color(), image::ColorType::Rgba8);
        assert_eq!(img.into_rgba8(), orig_alpha);

        // Transparent PNG still > 1 MiB falls back to JPEG composited over white (not black).
        let mut seed = 7_u32;
        let huge_alpha = image::RgbaImage::from_fn(750, 550, |x, _| {
            if x < 60 {
                return image::Rgba([0, 0, 0, 0]);
            }
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgba([
                (seed >> 24) as u8,
                (seed >> 16) as u8,
                (seed >> 8) as u8,
                255,
            ])
        });
        let mut huge_alpha_png = Vec::new();
        image::DynamicImage::ImageRgba8(huge_alpha)
            .write_to(
                &mut std::io::Cursor::new(&mut huge_alpha_png),
                ImageFormat::Png,
            )
            .unwrap();
        assert!(huge_alpha_png.len() > MOST_BYTES);
        let (image, _) = read(&huge_alpha_png).unwrap().unwrap();
        assert_eq!(image.media_type, "image/jpeg");
        let fallback = decoded(&image).into_rgb8();
        let corner = fallback.get_pixel(20, 20).0;
        assert!(
            corner[0] >= 245 && corner[1] >= 245 && corner[2] >= 245,
            "transparent region should composite over white, got {corner:?}"
        );

        // Lossless WebP <= 1 MiB stays untouched WebP (never lossily converted to JPEG).
        let mut opaque_webp = Vec::new();
        image::DynamicImage::ImageRgba8(textured_rgba(900, 600, false))
            .write_to(
                &mut std::io::Cursor::new(&mut opaque_webp),
                ImageFormat::WebP,
            )
            .unwrap();
        assert!(opaque_webp.len() > COMPACT_BYTES && opaque_webp.len() <= MOST_BYTES);
        let (image, _) = read(&opaque_webp).unwrap().unwrap();
        let out = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .unwrap();
        assert_eq!(image.media_type, "image/webp");
        assert_eq!(out, opaque_webp);
    }
}
