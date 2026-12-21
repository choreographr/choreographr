//! Image crop geometry: resolve a fractional [`CropRegion`] onto pixels and
//! crop a decoded image to the resolved rectangle.

use image::{DynamicImage, GenericImageView};

/// A sub-rectangle of an image, given as fractions of its displayed extent.
///
/// Fractions (rather than pixels) keep a crop request independent of the source
/// file's resolution — a Retina screenshot is twice its CSS size — and of the
/// normalization downscale, so the same `region` selects the same visual area
/// whatever the file's pixel dimensions. The caller validates the fractions;
/// [`CropRegion::to_pixels`] still clamps defensively.
#[derive(Debug, Clone, Copy)]
pub struct CropRegion {
    /// Left edge as a fraction of the displayed width (0.0 = left).
    pub x: f32,
    /// Top edge as a fraction of the displayed height (0.0 = top).
    pub y: f32,
    /// Region width as a fraction of the displayed width.
    pub width: f32,
    /// Region height as a fraction of the displayed height.
    pub height: f32,
}

/// A pixel rectangle resolved from a [`CropRegion`] against a concrete image
/// size, in the decoded image's coordinate space (after EXIF orientation is
/// baked).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelCrop {
    /// Left edge in decoded-image pixels.
    pub x: u32,
    /// Top edge in decoded-image pixels.
    pub y: u32,
    /// Crop width in pixels (non-zero — an empty crop is rejected).
    pub width: u32,
    /// Crop height in pixels (non-zero — an empty crop is rejected).
    pub height: u32,
}

impl CropRegion {
    /// The region clamped to the unit square as `(x0, y0, x1, y1)`, or `None`
    /// when it is empty (zero area) after clamping.
    ///
    /// The single source of the "empty region is rejected" rule: both the
    /// pixel-crop path ([`CropRegion::to_pixels`]) and the SVG rasterizer
    /// (`super::svg::rasterize_svg`, which needs the fractional edges directly)
    /// resolve the edges here, so the two can never disagree about what counts
    /// as empty.
    pub(super) fn normalized_bounds(self) -> Option<(f32, f32, f32, f32)> {
        let x0 = self.x.clamp(0.0, 1.0);
        let y0 = self.y.clamp(0.0, 1.0);
        let x1 = (self.x + self.width).clamp(0.0, 1.0);
        let y1 = (self.y + self.height).clamp(0.0, 1.0);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some((x0, y0, x1, y1))
    }

    /// Resolve the fractional region against an image of `width` × `height`
    /// pixels, clamped to the image bounds.
    ///
    /// Returns `None` when the region is empty (zero area after rounding) or
    /// lies entirely outside the image, so callers reject it rather than crop
    /// to nothing.
    #[must_use]
    pub fn to_pixels(self, width: u32, height: u32) -> Option<PixelCrop> {
        let (x0, y0, x1, y1) = self.normalized_bounds()?;
        // Round each edge to the nearest pixel; `scaled_edge` clamps to
        // `[0, extent]`, so the resulting rectangle is always in bounds.
        let left = scaled_edge(f64::from(x0), width);
        let top = scaled_edge(f64::from(y0), height);
        let right = scaled_edge(f64::from(x1), width);
        let bottom = scaled_edge(f64::from(y1), height);
        let crop_width = right.saturating_sub(left);
        let crop_height = bottom.saturating_sub(top);
        if crop_width == 0 || crop_height == 0 {
            return None;
        }
        Some(PixelCrop {
            x: left,
            y: top,
            width: crop_width,
            height: crop_height,
        })
    }
}

/// Map a `[0, 1]` fraction to a pixel edge along an `extent`-pixel axis,
/// rounding to the nearest pixel and clamping to `[0, extent]`.
// The clamped value is within `[0, extent]` (≤ u32::MAX), so the cast is exact
// and never negative — the lints cannot fire here by construction.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn scaled_edge(fraction: f64, extent: u32) -> u32 {
    (fraction * f64::from(extent))
        .round()
        .clamp(0.0, f64::from(extent)) as u32
}

/// The empty-region rejection shared by the pixel-crop paths: a region that
/// resolves to no pixels of the image is an error, never a silent whole-image
/// pass-through.
pub(super) fn no_overlap_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "crop region does not overlap the image",
    )
}

/// Crop a decoded image to `region`, returning the sub-image.
///
/// Returns `Err` when the region resolves to no pixels of this image, so a
/// caller never silently receives the whole image for an empty region.
pub(super) fn crop_decoded(
    img: &DynamicImage,
    region: CropRegion,
) -> std::io::Result<DynamicImage> {
    let (width, height) = img.dimensions();
    let Some(rect) = region.to_pixels(width, height) else {
        return Err(no_overlap_error());
    };
    Ok(img.crop_imm(rect.x, rect.y, rect.width, rect.height))
}
