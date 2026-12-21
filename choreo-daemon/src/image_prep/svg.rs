//! SVG normalization: rasterize the document — or a requested crop region of it
//! — via `resvg`.

use super::crop::CropRegion;
use super::{Encode, MAX_IMAGE_DIMENSION, PreparedVisionImage, finalize};
use choreo_image::svg::tiny_skia;
use image::DynamicImage;

/// Normalize an SVG by rasterizing it to an RGBA bitmap via `resvg`.
pub(super) fn normalize_svg(
    bytes: &[u8],
    region: Option<CropRegion>,
    encode: Encode,
) -> std::io::Result<PreparedVisionImage> {
    // The region is applied *during* rasterization (see `rasterize_svg`), so the
    // output here is already the crop and needs only the shared downscale/encode.
    let img = rasterize_svg(bytes, region)?;
    finalize(img, "svg", encode)
}

/// Rasterize SVG bytes to an RGBA bitmap.
///
/// With no `region` the whole viewport is drawn at its intrinsic size, capped to
/// [`MAX_IMAGE_DIMENSION`] (`finalize` downscales anything larger with Lanczos3).
/// With a `region`, only that rectangle is drawn — the region is resolved into
/// viewport coordinates, sized to its own extent, and the transform translates
/// its top-left to the pixmap origin — so the crop keeps the vector detail the
/// full-tree render would have downscaled away.
fn rasterize_svg(bytes: &[u8], region: Option<CropRegion>) -> std::io::Result<DynamicImage> {
    let tree = choreo_image::svg::parse(bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;

    // Resolve the fractional region into the viewport's own coordinate space
    // (the space `tree.size()` reports, after the viewBox is applied), or the
    // whole viewport when no crop is requested. Cropping by *rendering only the
    // region* keeps full vector detail: downscaling the whole tree first and
    // cutting afterward would discard the detail the crop is meant to recover.
    let size = tree.size();
    let view_w = size.width();
    let view_h = size.height();
    let (origin_x, origin_y, region_w, region_h) = match region {
        Some(region) => {
            let (x0, y0, x1, y1) = region.normalized_bounds().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "crop region does not overlap the image",
                )
            })?;
            (
                x0 * view_w,
                y0 * view_h,
                (x1 - x0) * view_w,
                (y1 - y0) * view_h,
            )
        }
        None => (0.0, 0.0, view_w, view_h),
    };

    // Cap the *rendered region* (not the whole tree) to MAX_IMAGE_DIMENSION, so
    // a small crop renders at native resolution and only an oversized region is
    // downscaled.
    let longest = region_w.max(region_h);
    // f64→f32: the region extent feeds a raster target capped at
    // MAX_IMAGE_DIMENSION (2000 px), where f32 precision is far beyond pixel
    // granularity.
    #[expect(clippy::cast_precision_loss)]
    let scale = if longest > MAX_IMAGE_DIMENSION as f32 {
        MAX_IMAGE_DIMENSION as f32 / longest
    } else {
        1.0
    };
    // f64→u32 raster dimensions: values are ceil()ed and clamped to >= 1
    // before the cast, and the Pixmap::new allocation below fails if they
    // exceed the rasterizer's limits — identical behavior, just lint-silenced.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let out_w = (region_w * scale).ceil().max(1.0) as u32;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let out_h = (region_h * scale).ceil().max(1.0) as u32;

    // Scale by `scale` and shift the region's top-left corner to the pixmap
    // origin: a viewport point (vx, vy) lands at ((vx - origin_x) * scale,
    // (vy - origin_y) * scale). Content outside the pixmap is clipped.
    let transform = tiny_skia::Transform::from_row(
        scale,
        0.0,
        0.0,
        scale,
        -origin_x * scale,
        -origin_y * scale,
    );
    // The shared renderer allocates the pixmap and hands back straight-alpha
    // RGBA, so this path cannot rasterize with a different alpha convention than
    // the TUI's. A target it refuses is a policy rejection of this geometry.
    let rgba = choreo_image::svg::render(&tree, transform, out_w, out_h)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(DynamicImage::ImageRgba8(rgba))
}

/// Detect SVG by content: skip leading whitespace (and any XML declaration),
/// then look for an `<svg` root tag within the first 512 bytes. `resvg` does
/// full validation on parse; this is only a cheap pre-routing heuristic so
/// SVG never goes through the raster sniff. The search window is bounded and
/// case-insensitive, and a genuine raster never starts with `<`, so real
/// images are never misrouted here.
pub(super) fn is_svg(bytes: &[u8]) -> bool {
    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        // `position` returns a valid index; fallback keeps the original slice.
        .and_then(|i| bytes.get(i..))
        .unwrap_or(bytes);
    if trimmed.first() != Some(&b'<') {
        return false;
    }
    // Bounded window slice; the min() keeps the range in bounds.
    let window = trimmed.get(..trimmed.len().min(512)).unwrap_or(trimmed);
    let lower = window.to_ascii_lowercase();
    // A prefix shorter than the four-byte `<svg` needle yields no windows, and
    // `slice::Windows::any` over an empty iterator is `false` — no early-out
    // needed.
    lower.windows(4).any(|w| w == b"<svg")
}
