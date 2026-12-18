//! Decode supported prompt images and write fresh PNG or JPEG bytes without the source metadata.

use std::io::Cursor;
use std::path::Path;

use image::DynamicImage;
use image::ImageDecoder;
use image::ImageEncoder;
use image::ImageFormat;
use image::ImageReader;
use image::RgbImage;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::CompressionType;
use image::codecs::png::FilterType;
use image::codecs::png::PngEncoder;
use image::imageops;
use moxcms::ColorProfile;

use crate::EncodedImage;
use crate::ImageProcessingError;
use crate::MAX_SANITIZED_IMAGE_BYTES;
use crate::PromptImageMode;
use crate::resize_for_prompt;

// Original detail allows 10,000 patches of 32 × 32 pixels each.
const MAX_DECODED_PIXELS: u64 = 10_240_000;
/// Maximum raw byte size for non-original prompt images so the serialized
/// `data:...;base64,...` JSON envelope stays within 500 KB.
pub const MAX_BOUNDED_PROMPT_IMAGE_BYTES: usize = 350_000;
const BOUNDED_JPEG_QUALITIES: [u8; 3] = [85, 65, 45];
const BOUNDED_SCALE_NUMERATOR: u32 = 3;
const BOUNDED_SCALE_DENOMINATOR: u32 = 4;
const MIN_BOUNDED_LONG_EDGE: u32 = 640;

pub(super) fn should_bound_encoded_bytes(mode: PromptImageMode) -> bool {
    !matches!(
        mode,
        PromptImageMode::Original | PromptImageMode::ORIGINAL_DETAIL
    )
}

pub(super) fn sanitize(
    path: &Path,
    bytes: &[u8],
    mode: PromptImageMode,
) -> Result<EncodedImage, ImageProcessingError> {
    if bytes.len() > MAX_SANITIZED_IMAGE_BYTES {
        return Err(ImageProcessingError::ImageTooLarge {
            representation: "input",
            size: bytes.len(),
            max: MAX_SANITIZED_IMAGE_BYTES,
        });
    }

    let decode_error = |source| ImageProcessingError::decode_error(path, source);
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| decode_error(error.into()))?;
    let (format, output_format) = match reader.format() {
        Some(format @ (ImageFormat::Png | ImageFormat::Gif)) => (format, ImageFormat::Png),
        Some(format @ (ImageFormat::Jpeg | ImageFormat::WebP)) => (format, ImageFormat::Jpeg),
        format => {
            return Err(ImageProcessingError::UnsupportedImageFormat {
                mime: format
                    .as_ref()
                    .map_or("unknown", ImageFormat::to_mime_type)
                    .to_string(),
            });
        }
    };

    let (mut img, orientation, icc_profile) = std::panic::catch_unwind(|| {
        let mut decoder = reader.into_decoder().map_err(decode_error)?;
        let (width, height) = decoder.dimensions();
        let pixels = u64::from(width) * u64::from(height);
        if pixels > MAX_DECODED_PIXELS {
            return Err(ImageProcessingError::ImageTooManyPixels {
                pixels,
                max: MAX_DECODED_PIXELS,
            });
        }
        let icc_profile = decoder.icc_profile().ok().flatten();
        // Read EXIF orientation only for JPEG.
        let orientation = if format == ImageFormat::Jpeg {
            decoder.orientation().ok()
        } else {
            None
        };
        let img = DynamicImage::from_decoder(decoder).map_err(decode_error)?;
        Ok((img, orientation, icc_profile))
    })
    .map_err(|_| {
        decode_error(image::ImageError::Decoding(
            image::error::DecodingError::new(
                format.into(),
                "image decoder rejected malformed data",
            ),
        ))
    })??;

    if let Some(orientation) = orientation {
        img.apply_orientation(orientation);
    }
    let (source_width, source_height) = (img.width(), img.height());
    if format == ImageFormat::WebP {
        // Drop WebP alpha before resizing because the JPEG output has no alpha channel.
        img = img.into_rgb8().into();
    }

    if let Some(resized) = resize_for_prompt(&img, mode) {
        img = resized;
    }

    if let Some(icc_profile) = icc_profile
        && let Some(new_img) = convert_color_profile(&img, &icc_profile)
    {
        img = new_img;
    }

    let mut output = Vec::new();
    let mut final_format = output_format;
    let encoded = if output_format == ImageFormat::Png {
        img.write_with_encoder(PngEncoder::new_with_quality(
            &mut output,
            CompressionType::Fast,
            FilterType::Adaptive,
        ))
    } else {
        img.write_with_encoder(JpegEncoder::new_with_quality(
            &mut output,
            /*quality*/ 90,
        ))
    };
    encoded.map_err(|source| ImageProcessingError::Encode {
        format: output_format,
        source,
    })?;

    let (mut final_width, mut final_height) = (img.width(), img.height());
    if should_bound_encoded_bytes(mode) && output.len() > MAX_BOUNDED_PROMPT_IMAGE_BYTES {
        let (bounded_bytes, bounded_width, bounded_height) =
            encode_bounded_jpeg(&img, MAX_BOUNDED_PROMPT_IMAGE_BYTES)?;
        if bounded_bytes.len() < output.len() {
            output = bounded_bytes;
            final_format = ImageFormat::Jpeg;
            final_width = bounded_width;
            final_height = bounded_height;
        }
    }

    if output.len() > MAX_SANITIZED_IMAGE_BYTES {
        return Err(ImageProcessingError::ImageTooLarge {
            representation: "sanitized output",
            size: output.len(),
            max: MAX_SANITIZED_IMAGE_BYTES,
        });
    }

    Ok(EncodedImage {
        bytes: output.into(),
        mime: final_format.to_mime_type().to_string(),
        source_width,
        source_height,
        width: final_width,
        height: final_height,
        sanitized_color: Some(img.color()),
    })
}

pub(super) fn encode_bounded_jpeg(
    img: &DynamicImage,
    max_bytes: usize,
) -> Result<(Vec<u8>, u32, u32), ImageProcessingError> {
    let base_rgb = flatten_alpha_to_rgb8(img);
    let (base_width, base_height) = base_rgb.dimensions();
    let base_long_edge = base_width.max(base_height);
    let mut current_width = base_width;
    let mut current_height = base_height;
    let mut smallest: Option<(Vec<u8>, u32, u32)> = None;

    loop {
        let resized_rgb = if (current_width, current_height) == (base_width, base_height) {
            None
        } else {
            Some(imageops::resize(
                &base_rgb,
                current_width,
                current_height,
                imageops::FilterType::Triangle,
            ))
        };
        let rgb = resized_rgb.as_ref().unwrap_or(&base_rgb);

        for quality in BOUNDED_JPEG_QUALITIES {
            let encoded = encode_jpeg_rgb(rgb, quality)?;
            if encoded.len() <= max_bytes {
                return Ok((encoded, current_width, current_height));
            }
            if smallest
                .as_ref()
                .is_none_or(|(best, _, _)| encoded.len() < best.len())
            {
                smallest = Some((encoded, current_width, current_height));
            }
        }

        let long_edge = current_width.max(current_height);
        if long_edge <= MIN_BOUNDED_LONG_EDGE {
            break;
        }
        let next_long_edge = ((u64::from(long_edge) * u64::from(BOUNDED_SCALE_NUMERATOR))
            / u64::from(BOUNDED_SCALE_DENOMINATOR))
        .max(u64::from(MIN_BOUNDED_LONG_EDGE)) as u32;
        if next_long_edge >= long_edge {
            break;
        }
        let scale = f64::from(next_long_edge) / f64::from(base_long_edge);
        current_width = ((f64::from(base_width) * scale).round() as u32).max(1);
        current_height = ((f64::from(base_height) * scale).round() as u32).max(1);
    }

    match smallest {
        Some(best) => Ok(best),
        None => unreachable!("BOUNDED_JPEG_QUALITIES is non-empty"),
    }
}

fn flatten_alpha_to_rgb8(img: &DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut rgb = RgbImage::new(width, height);
    for (src, dst) in rgba.pixels().zip(rgb.pixels_mut()) {
        let [r, g, b, a] = src.0;
        let alpha = u32::from(a);
        let inv_alpha = 255 - alpha;
        dst.0 = [
            ((u32::from(r) * alpha + 255 * inv_alpha + 127) / 255) as u8,
            ((u32::from(g) * alpha + 255 * inv_alpha + 127) / 255) as u8,
            ((u32::from(b) * alpha + 255 * inv_alpha + 127) / 255) as u8,
        ];
    }
    rgb
}

fn encode_jpeg_rgb(rgb: &RgbImage, quality: u8) -> Result<Vec<u8>, ImageProcessingError> {
    let mut output = Vec::new();
    JpegEncoder::new_with_quality(&mut output, quality)
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ColorType::Rgb8.into(),
        )
        .map_err(|source| ImageProcessingError::Encode {
            format: ImageFormat::Jpeg,
            source,
        })?;
    Ok(output)
}

pub(super) fn convert_color_profile(
    img: &DynamicImage,
    icc_profile: &[u8],
) -> Option<DynamicImage> {
    // Convert color profiles only for 8-bit RGB and RGBA images.
    let layout = match img.color() {
        image::ColorType::Rgba8 => moxcms::Layout::Rgba,
        image::ColorType::Rgb8 => moxcms::Layout::Rgb,
        _ => return None,
    };

    let parsed_icc_profile = ColorProfile::new_from_slice(icc_profile).ok()?;
    let dest_profile = ColorProfile::new_srgb();

    let transform_opts = moxcms::TransformOptions {
        // Use floating point for more precise color conversion.
        prefer_fixed_point: false,
        ..Default::default()
    };

    let transform = parsed_icc_profile
        .create_transform_8bit(layout, &dest_profile, layout, transform_opts)
        .ok()?;

    let mut output = vec![0; img.as_bytes().len()];
    transform.transform(img.as_bytes(), &mut output).ok()?;
    let (width, height) = (img.width(), img.height());
    if layout == moxcms::Layout::Rgba {
        image::RgbaImage::from_raw(width, height, output).map(DynamicImage::ImageRgba8)
    } else {
        image::RgbImage::from_raw(width, height, output).map(DynamicImage::ImageRgb8)
    }
}
