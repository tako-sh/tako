//! AVIF decoding through Heifer and encoding through ravif.

use super::{Layout, Raster, TransformLimits, color, enforce_dimension_limits};
use crate::ImageError;
use rgb::FromSlice;

pub(super) fn is_source(source: &[u8]) -> bool {
    let Some(Ok(header)) = heifer_isobmff::BoxIter::new(source).next() else {
        return false;
    };
    if header.header.box_type.0 != *b"ftyp" || header.content.len() < 8 {
        return false;
    }
    let is_avif = |brand: &[u8]| matches!(brand, b"avif" | b"avis");
    is_avif(&header.content[..4]) || header.content[8..].chunks_exact(4).any(is_avif)
}

/// AVIF output effort. rav1e speed 6 keeps still encodes bounded on one core.
const AVIF_ENCODER_SPEED: u8 = 6;

pub(super) fn encode(raster: &Raster, quality: u8) -> Result<Vec<u8>, ImageError> {
    let encoder = ravif::Encoder::new()
        .with_quality(f32::from(quality))
        .with_alpha_quality(f32::from(quality))
        .with_speed(AVIF_ENCODER_SPEED)
        .with_num_threads(Some(1));
    let width = raster.width as usize;
    let height = raster.height as usize;
    let encoded = match raster.layout {
        Layout::Rgba => encoder.encode_rgba(imgref::Img::new(raster.data.as_rgba(), width, height)),
        Layout::Rgb => encoder.encode_rgb(imgref::Img::new(raster.data.as_rgb(), width, height)),
    }
    .map_err(|_| ImageError::TransformFailed)?;
    Ok(encoded.avif_file)
}

/// Decodes the primary still or first animation frame. heifer applies the
/// container's crop, rotation and mirror; embedded ICC stays in Tako's
/// post-resize color path. Untagged and CICP stills use heifer's sRGB path.
pub(super) fn decode(
    source: &[u8],
    limits: &TransformLimits,
) -> Result<(Raster, Option<moxcms::ColorProfile>), ImageError> {
    let info = heifer::read_info(source).map_err(decode_error)?;
    enforce_dimension_limits(info.width, info.height, 1, limits)?;
    let options = heifer::Options::new()
        .with_max_threads(1)
        .with_max_pixels(limits.max_decoded_pixels)
        .with_max_memory_bytes(limits.max_decoded_pixels.saturating_mul(24))
        .with_fallback_to_coded_color(true);

    if info.has_sequence && (!info.has_primary_image || info.major_brand.0 == *b"avis") {
        let tracks =
            heifer_isobmff::track::parse_tracks(source).map_err(|_| ImageError::TransformFailed)?;
        let main = tracks
            .iter()
            .find(|track| {
                matches!(&track.handler.0, b"pict" | b"vide")
                    && !track
                        .references
                        .iter()
                        .any(|(kind, _)| matches!(&kind.0, b"thmb" | b"auxl"))
            })
            .ok_or(ImageError::TransformFailed)?;
        if main.coding.0 != *b"av01" {
            return Err(ImageError::UnsupportedFormat);
        }
        enforce_dimension_limits(main.width, main.height, 1, limits)?;
        let image = heifer::decode_sequence_frame_with_options(source, 0, &options)
            .map_err(decode_error)?;
        enforce_dimension_limits(image.width, image.height, 1, limits)?;
        let raster = if image.has_alpha {
            Raster::new(image.width, image.height, Layout::Rgba, image.to_rgba8())
        } else {
            Raster::new(image.width, image.height, Layout::Rgb, image.to_rgb8())
        }?;
        return Ok((raster, None));
    }

    let file = heifer::HeifFile::parse(source).map_err(|_| ImageError::TransformFailed)?;
    if let Some((width, height)) = file
        .image_size(file.primary_id)
        .map_err(|_| ImageError::TransformFailed)?
    {
        enforce_dimension_limits(width, height, 1, limits)?;
    }
    let icc = file.icc_profile(file.primary_id).ok().flatten();
    let image = match icc {
        Some(_) => heifer::decode_rgba8(source, &options),
        None => heifer::decode_srgb_rgba8(source, &options),
    }
    .map_err(decode_error)?;
    enforce_dimension_limits(image.width, image.height, 1, limits)?;
    let raster = if image.has_alpha {
        Raster::new(image.width, image.height, Layout::Rgba, image.data)
    } else {
        Raster::new(image.width, image.height, Layout::Rgb, image.into_rgb8())
    }?;
    Ok((raster, icc.and_then(color::profile_from_icc)))
}

fn decode_error(error: heifer::Error) -> ImageError {
    match error {
        heifer::Error::Invalid("image exceeds size limit") => ImageError::ImageTooLarge,
        _ => ImageError::TransformFailed,
    }
}
