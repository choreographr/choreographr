//! Vision image normalization: turn a raw image file on disk into a
//! well-formed image the provider serializers can send.
//!
//! The `read_image` tool calls this to normalize the source once: the returned
//! metadata (MIME + dimensions) fills its text handle, and the normalized bytes
//! ride the durable `ImageReference` the framework stores on the turn's tool
//! result and persists in `session_attachments`. The request builder then
//! attaches those stored bytes directly rather than re-reading the source file,
//! so the handle text reports the same dimensions the model actually sees and
//! the source can vanish without breaking the session.
//!
//! Supported sources, all normalized to provider-allowlisted PNG (alpha) or
//! JPEG (opaque):
//!   - every raster format the `image` crate decodes (JPEG, PNG, GIF, WebP,
//!     BMP, TIFF, TGA, DDS, ICO, PNM, HDR/Radiance, `OpenEXR`, Farbfeld, QOI);
//!   - AVIF — only when the gated `avif` feature is enabled (`image/avif-native`,
//!     dav1d). Recognized but rejected otherwise.
//!   - HEIC/HEIF — decoded via the pure-Rust `heifer` decoder (built in);
//!   - SVG — rasterized via `resvg`.
//!
//! EXIF orientation baking: raster formats (JPEG, WebP, and PNG's `eXIf`
//! chunk) are rotated/flipped in place to the orientation the header declares,
//! so phone/camera photos reach the model upright. HEIC carries its own
//! orientation and `heifer` applies the container's transforms during the
//! decode; SVG has no orientation.
//!
//! Colour management: every source reaches the model as sRGB, so a
//! `Display-P3` or `AdobeRGB` photo is not read as if its numbers were sRGB
//! (which reads desaturated). The two decode paths own their conversion
//! separately, matching how their decoders expose colour: rasters through
//! [`choreo_image::decode_raster_oriented`], which converts the embedded ICC
//! profile with the pure-Rust `moxcms` engine, and HEIC through
//! [`choreo_image::decode_heic`], whose `heifer` decode converts the container's
//! embedded profile — or, when it carries none, its `nclx` colour description —
//! itself. SVG is rasterized through `resvg`, which is sRGB.
//!
//! Fixed constants (the vision plan chose fixed limits over configurable
//! ones): images are downscaled to fit within [`MAX_IMAGE_DIMENSION`] px on
//! the longest edge, decoded under a decompression-bomb guard (the shared
//! [`choreo_image::decode_raster_oriented`] uses [`image::Limits`];
//! [`choreo_image::decode_heic`] gates hostile declared geometry pre-decode),
//! and re-encoded to PNG (when the image has alpha) or JPEG (opaque) so the
//! wire bytes are always in a provider-allowlisted format.
//!
//! Optional crop: both [`load_and_normalize`] and [`normalize_bytes`] accept a
//! [`CropRegion`] expressed as fractions of the displayed extent. Raster sources
//! are cropped from the decoded pixels (after EXIF orientation is baked), HEIC
//! sources resolve the fractions against the header-only display extent and use
//! `heifer`'s region decode so a tiled image decodes only the intersecting
//! tiles, and SVG sources pass the region into the rasterizer so only that
//! rectangle of the vector tree is drawn — so a crop keeps full source detail
//! instead of downscaling the whole image first. With no region the pipeline is
//! byte-for-byte unchanged, and the crop lands *before* `finalize`, so a
//! region smaller than [`MAX_IMAGE_DIMENSION`] bypasses the downscale entirely.
//!
//! Cancellation: the `*_with_control` variants accept a
//! [`choreo_image::DecodeControl`] threaded to the HEIC decoders, where `heifer`
//! checks it at tile/sequence boundaries. A cancelled HEIC decode is surfaced as
//! a [`std::io::ErrorKind::Interrupted`] error carrying the `DecodeCancelled`
//! marker (checked with `is_decode_cancelled`) so a tool can map it to its own
//! cancellation wording; every other decode failure keeps its existing
//! `InvalidData` mapping.
//!
//! Inpainting masks: [`load_and_normalize_mask`] runs the same pipeline but
//! forces the output to PNG (never JPEG). A mask's transparent region is the
//! region the provider regenerates, and JPEG cannot carry alpha, so a mask is
//! always re-encoded losslessly even when its source is opaque.
//!
//! The format-specific normalizers live in the child modules: `crop` owns the
//! fractional-to-pixel geometry, and `raster`, `heic`, and `svg` each own one
//! source family. This module owns the public entry points and the shared
//! finalize/encode step they all converge on.

use std::io::{Cursor, Read};
use std::path::Path;

use choreo_image::DecodeControl;
use image::{DynamicImage, GenericImageView, ImageFormat};
use tracing::{debug, warn};

mod crop;
mod heic;
mod raster;
mod svg;

#[cfg(test)]
mod tests;

pub use crop::{CropRegion, PixelCrop};

/// Longest-edge cap after normalization (px). A 2000px longest edge comfortably
/// fits every provider's per-image limits.
pub const MAX_IMAGE_DIMENSION: u32 = 2000;
/// Hard cap on the source file size we are willing to read (MiB). Larger
/// inputs are rejected before any decode attempt.
pub const MAX_SOURCE_BYTES: usize = 20 * 1024 * 1024;
/// JPEG re-encode quality for opaque images.
const JPEG_QUALITY: u8 = 85;

/// A normalized, ready-to-send image.
#[derive(Debug)]
pub struct PreparedVisionImage {
    /// The re-encoded image bytes in the provider-allowlisted format below.
    pub data: Vec<u8>,
    /// `image/png` (alpha) or `image/jpeg` (opaque) after re-encode.
    pub mime_type: &'static str,
    /// Width in pixels after downscale/crop — the same value the `read_image`
    /// tool reports in its handle and the model actually sees.
    pub width: u32,
    /// Height in pixels after downscale/crop.
    pub height: u32,
}

/// Read `path`, normalize it, and return the prepared image.
///
/// Fails (never panics) on: an oversized/unreadable file, an unsupported or
/// undecodable image format, or a decompression-bomb allocation. The caller
/// surfaces the error as a tool error or a placeholder text, never a crash.
///
/// # Errors
///
/// Returns Err if the file cannot be read (missing, unreadable, or over
/// [`MAX_SOURCE_BYTES`]) or normalization fails (see [`normalize_bytes`]).
pub fn load_and_normalize(
    path: &Path,
    region: Option<CropRegion>,
) -> std::io::Result<PreparedVisionImage> {
    load_and_normalize_with(path, region, Encode::Auto, None)
}

/// [`load_and_normalize`] with an optional [`DecodeControl`] for cancellation
/// and progress reporting, threaded to the HEIC decode.
///
/// A cancelled HEIC decode returns the cancellation error (see
/// `decode_cancelled_error`).
///
/// # Errors
///
/// Same as [`load_and_normalize`], plus a cancellation error on cancellation.
pub fn load_and_normalize_with_control(
    path: &Path,
    region: Option<CropRegion>,
    control: Option<&DecodeControl>,
) -> std::io::Result<PreparedVisionImage> {
    load_and_normalize_with(path, region, Encode::Auto, control)
}

/// Read `path` as an inpainting **mask** and normalize it, forcing a PNG
/// re-encode.
///
/// Identical to [`load_and_normalize`] in every other respect (bounded read,
/// decompression-bomb guard, EXIF baking, downscale), but the output is
/// *always* `image/png` — never JPEG — because the mask's transparent region
/// is the region the provider regenerates and JPEG cannot carry alpha. A mask
/// whose source happens to be opaque still stays PNG (its alpha channel is
/// intact, merely fully opaque), so the "transparent = editable region"
/// convention survives the round trip whatever the source format.
///
/// # Errors
///
/// Returns Err if the file cannot be read (missing, unreadable, or over
/// [`MAX_SOURCE_BYTES`]) or normalization fails (see [`normalize_bytes`]).
pub fn load_and_normalize_mask(path: &Path) -> std::io::Result<PreparedVisionImage> {
    load_and_normalize_with(path, None, Encode::Png, None)
}

/// [`load_and_normalize_mask`] with an optional [`DecodeControl`] for
/// cancellation and progress reporting, threaded to the HEIC decode.
///
/// # Errors
///
/// Same as [`load_and_normalize_mask`], plus a cancellation error on
/// cancellation.
pub fn load_and_normalize_mask_with_control(
    path: &Path,
    control: Option<&DecodeControl>,
) -> std::io::Result<PreparedVisionImage> {
    load_and_normalize_with(path, None, Encode::Png, control)
}

/// The shared body of the `load_and_normalize*` helpers and
/// `load_and_normalize_mask*`: read under the size bound, then normalize with
/// the chosen re-encode policy and optional decode control.
fn load_and_normalize_with(
    path: &Path,
    region: Option<CropRegion>,
    encode: Encode,
    control: Option<&DecodeControl>,
) -> std::io::Result<PreparedVisionImage> {
    let bytes = read_bounded(path)?;
    normalize_bytes_with(&bytes, region, encode, control)
}

/// Read a file with a hard [`MAX_SOURCE_BYTES`] bound, guarding against a
/// growing/FIFO source by reading cap+1 and detecting the overflow.
fn read_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(MAX_SOURCE_BYTES.min(1 << 20));
    // Read at most cap+1 bytes; `take` on a `Read` returns early once the
    // limit is reached, so an over-limit file is detected by the length check
    // below rather than being buffered whole.
    let mut capped = file.take((MAX_SOURCE_BYTES + 1) as u64);
    capped.read_to_end(&mut buf)?;
    if buf.len() > MAX_SOURCE_BYTES {
        warn!(
            len = buf.len(),
            max = MAX_SOURCE_BYTES,
            "image exceeds the maximum source size",
        );
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "image exceeds the maximum source size of {}",
                choreo_shared::quantity::format_bytes(MAX_SOURCE_BYTES as u64, None)
            ),
        ));
    }
    Ok(buf)
}

/// Normalize raw image bytes: sniff the format, decode under limits, resize
/// to [`MAX_IMAGE_DIMENSION`], and re-encode to PNG (alpha) or JPEG (opaque).
///
/// # Errors
///
/// Returns Err on an unsupported or undecodable image format, a
/// decompression-bomb allocation, or a re-encode failure.
pub fn normalize_bytes(
    bytes: &[u8],
    region: Option<CropRegion>,
) -> std::io::Result<PreparedVisionImage> {
    normalize_bytes_with(bytes, region, Encode::Auto, None)
}

/// [`normalize_bytes`] with an optional [`DecodeControl`] for cancellation and
/// progress reporting, threaded to the HEIC decode.
///
/// A cancelled HEIC decode returns the cancellation error (see
/// `decode_cancelled_error`); all other decode errors keep their existing
/// `InvalidData` mapping.
///
/// # Errors
///
/// Same as [`normalize_bytes`], plus a cancellation error on cancellation.
pub fn normalize_bytes_with_control(
    bytes: &[u8],
    region: Option<CropRegion>,
    control: Option<&DecodeControl>,
) -> std::io::Result<PreparedVisionImage> {
    normalize_bytes_with(bytes, region, Encode::Auto, control)
}

/// How a normalized image is re-encoded at the end of the pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encode {
    /// PNG when the image carries an alpha channel, JPEG when it is opaque —
    /// the provider-allowlisted default for vision and edit inputs.
    Auto,
    /// Always PNG, whatever the source's alpha state. Used for edit masks: the
    /// transparent region is the edit target, and JPEG has no alpha channel,
    /// so a JPEG-encoded mask would silently lose the very region the inpaint
    /// convention depends on.
    Png,
}

/// Sniff the format and dispatch to the matching normalizer, threading the
/// re-encode policy and decode control down to [`finalize`] / the HEIC decode.
fn normalize_bytes_with(
    bytes: &[u8],
    region: Option<CropRegion>,
    encode: Encode,
    control: Option<&DecodeControl>,
) -> std::io::Result<PreparedVisionImage> {
    if heic::is_heic(bytes) {
        heic::normalize_heic(bytes, region, encode, control)
    } else if svg::is_svg(bytes) {
        svg::normalize_svg(bytes, region, encode)
    } else {
        raster::normalize_raster(bytes, region, encode)
    }
}

/// Marker payload attached to the `io::Error` a cancelled HEIC decode surfaces
/// as, so a caller can tell cancellation apart from a genuine interrupted
/// syscall that happens to share the `Interrupted` kind.
#[derive(Debug)]
struct DecodeCancelled;

impl std::fmt::Display for DecodeCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("image decode cancelled")
    }
}

impl std::error::Error for DecodeCancelled {}

/// The `io::Error` a cancelled HEIC decode surfaces as.
///
/// The kind is [`std::io::ErrorKind::Interrupted`] so a cancellation reads
/// naturally as an interruption, and the payload is the [`DecodeCancelled`]
/// marker so [`is_decode_cancelled`] can distinguish it from any other
/// `Interrupted` error.
pub(crate) fn decode_cancelled_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, DecodeCancelled)
}

/// Whether `error` is the cancellation error produced by
/// [`decode_cancelled_error`].
///
/// Only a `DecodeError::Cancelled` from the HEIC decode maps to that error, so a
/// caller that matches it treats the decode as cancelled and every other error
/// as a real failure.
#[must_use]
pub(crate) fn is_decode_cancelled(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Interrupted
        && error
            .get_ref()
            .is_some_and(<dyn std::error::Error + Send + Sync + 'static>::is::<DecodeCancelled>)
}

/// Crop (when a region is given) and then resize/re-encode. Shared by the raster
/// and HEIC paths, which both start from a full-size decoded image.
fn finalize_region(
    img: DynamicImage,
    source_label: &str,
    region: Option<CropRegion>,
    encode: Encode,
) -> std::io::Result<PreparedVisionImage> {
    let img = match region {
        Some(region) => crop::crop_decoded(&img, region)?,
        None => img,
    };
    finalize(img, source_label, encode)
}

/// Resize to [`MAX_IMAGE_DIMENSION`] and re-encode to PNG (alpha) or JPEG
/// (opaque). Shared by every source so the wire bytes are consistent.
fn finalize(
    img: DynamicImage,
    source_label: &str,
    encode: Encode,
) -> std::io::Result<PreparedVisionImage> {
    let (source_width, source_height) = img.dimensions();

    // Resize the longest edge down to MAX_IMAGE_DIMENSION, preserving aspect.
    let resized = if source_width > MAX_IMAGE_DIMENSION || source_height > MAX_IMAGE_DIMENSION {
        img.resize(
            MAX_IMAGE_DIMENSION,
            MAX_IMAGE_DIMENSION,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        img
    };

    // `Encode::Png` (masks) forces PNG regardless of alpha: the transparent
    // region is the edit target and JPEG would drop it. `Encode::Auto` picks
    // PNG only when the image actually carries alpha, read through the
    // `ColorType` predicate because that is what `DynamicImage::color` exposes.
    let (data, mime_type) = if encode == Encode::Png || resized.color().has_alpha() {
        (encode_png(&resized)?, "image/png")
    } else {
        (encode_jpeg(&resized)?, "image/jpeg")
    };
    debug!(
        source = source_label,
        source_width,
        source_height,
        mime = mime_type,
        output_bytes = data.len(),
        "normalized image",
    );
    let (width, height) = resized.dimensions();

    Ok(PreparedVisionImage {
        data,
        mime_type,
        width,
        height,
    })
}

/// Re-encode a `DynamicImage` as PNG (lossless — used when the image has an
/// alpha channel so transparency survives).
fn encode_png(img: &DynamicImage) -> std::io::Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)
        .map_err(|e| io_err(&e))?;
    Ok(out.into_inner())
}

/// Re-encode an opaque `DynamicImage` as JPEG at [`JPEG_QUALITY`] (smaller
/// than PNG for photographic content).
fn encode_jpeg(img: &DynamicImage) -> std::io::Result<Vec<u8>> {
    use image::ExtendedColorType;
    use image::codecs::jpeg::JpegEncoder;
    let rgb = img.to_rgb8();
    let mut out = Cursor::new(Vec::new());
    let mut encoder = JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
    encoder
        .encode(&rgb, rgb.width(), rgb.height(), ExtendedColorType::Rgb8)
        .map_err(|e| io_err(&e))?;
    Ok(out.into_inner())
}

fn io_err(e: &image::ImageError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
}
