//! HEIC/HEIF normalization on the shared pure-Rust `heifer` decoder.

use super::crop::{CropRegion, no_overlap_error};
use super::{Encode, PreparedVisionImage, decode_cancelled_error, finalize, finalize_region};
use choreo_image::{DecodeControl, DecodeError};

/// Normalize a HEIC/HEIF image via the shared pure-Rust `heifer` decoder.
///
/// The full decode applies a pre-decode allocation guard (the container's
/// declared geometry) and then hands the ceiling (pixels and bytes) to
/// `heifer`, which enforces it again against the picture it is about to allocate
/// — so a hostile HEIC cannot drive a huge allocation either way. It applies the
/// container's own orientation transforms and delivers display-ready sRGB:
/// `heifer` converts the container's embedded ICC profile, or its `nclx`
/// description when there is no profile.
///
/// With a `region`, the crop is resolved against the header-only **display**
/// extent (fractions are of the displayed image, and `heifer` region coordinates
/// are post-transform display pixels) and decoded with `heifer`'s region API:
/// tiled grids decode only the intersecting tiles, while non-grid images fall
/// back to a full decode + crop inside `heifer`. If the header-only display probe
/// cannot measure the container, the full decode path runs instead so the
/// [`DecodeError::Heic`] it produces surfaces; an empty resolved region is
/// rejected with the same `"crop region does not overlap the image"` error the
/// post-decode crop produces.
pub(super) fn normalize_heic(
    bytes: &[u8],
    region: Option<CropRegion>,
    encode: Encode,
    control: Option<&DecodeControl>,
) -> std::io::Result<PreparedVisionImage> {
    let Some(region) = region else {
        let img =
            choreo_image::decode_heic_with_control(bytes, control).map_err(decode_error_to_io)?;
        return finalize(img, "heic", encode);
    };

    // Resolve fractional crop edges against the displayed extent. The
    // header-only probe is the region-only helper (no declared-canvas budget
    // gate): a small crop of a large declared canvas is a legitimate request.
    let Ok((display_width, display_height)) =
        choreo_image::heic::probe_heic_display_dimensions(bytes)
    else {
        // The header cannot size the image, so fall back to the full decode
        // path: it decodes the whole picture (so a bad file surfaces the full
        // decode's `DecodeError::Heic` or `OverBudget`) and then crops the
        // decoded pixels.
        let img =
            choreo_image::decode_heic_with_control(bytes, control).map_err(decode_error_to_io)?;
        return finalize_region(img, "heic", Some(region), encode);
    };
    let Some(rect) = region.to_pixels(display_width, display_height) else {
        return Err(no_overlap_error());
    };
    let pixel_region = choreo_image::Region::new(rect.x, rect.y, rect.width, rect.height);
    let img = choreo_image::decode_heic_region_with_control(bytes, pixel_region, control)
        .map_err(decode_error_to_io)?;
    // The region decode already produced the crop, so finalize directly rather
    // than cropping a second time.
    finalize(img, "heic", encode)
}

/// Map a `choreo_image` decode failure onto the daemon's `io::Error` shape.
///
/// A cancelled decode gets the dedicated cancellation error (the `Interrupted`
/// kind with the [`super::DecodeCancelled`] marker) so a tool call site can map
/// it to its own cancellation wording; every other failure keeps the existing
/// `InvalidData` mapping with the decode error as the message source.
fn decode_error_to_io(error: DecodeError) -> std::io::Error {
    match error {
        DecodeError::Cancelled => decode_cancelled_error(),
        other => std::io::Error::new(std::io::ErrorKind::InvalidData, other),
    }
}

/// Detect the HEIC/HEIF `ftyp` container: an ISO-BMFF file whose major or
/// compatible brand is an HEVC/HEIF brand. An explicit AVIF brand (`avif`/`avis`)
/// disqualifies the file so AVIF routes to the (gated) `image` decoder instead
/// — AVIF and HEIC are both HEIF container brands, so the generic `mif1`/`msf1`
/// brands alone are ambiguous and cannot be trusted to pick the HEIC path.
pub(super) fn is_heic(bytes: &[u8]) -> bool {
    // Compose the length guard with the accesses so every index is proven in
    // bounds (clippy::indexing_slicing); `bytes.get(..8)` over the guarded
    // prefix keeps the same `b"ftyp"` comparison.
    let Some(head) = bytes.get(..12) else {
        return false;
    };
    if bytes.get(4..8) != Some(b"ftyp") {
        return false;
    }
    // The first four bytes are the box size (big-endian). 0 = to EOF; 1 =
    // extended size (size in a following 8-byte field) — both mean "scan to
    // the end of what we have" for brand detection.
    // `head` is at least 12 bytes, so the range is in bounds.
    let size = u32::from_be_bytes(
        head.get(..4)
            .and_then(|s| s.try_into().ok())
            .unwrap_or([0u8; 4]),
    );
    let box_end = match size {
        0 | 1 => bytes.len(),
        n => (n as usize).min(bytes.len()),
    };
    let mut has_heif_brand = false;
    let mut off = 8;
    while off + 4 <= box_end {
        // `off + 4 <= box_end <= bytes.len()`, so the range is always in bounds.
        let brand = bytes.get(off..off + 4).unwrap_or_default();
        if matches!(brand, b"avif" | b"avis") {
            return false;
        }
        if matches!(
            brand,
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"heif" | b"heim" | b"heis" | b"mif1" | b"msf1"
        ) {
            has_heif_brand = true;
        }
        off += 4;
    }
    has_heif_brand
}
