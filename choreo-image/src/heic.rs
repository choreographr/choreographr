//! The HEIC/HEIF path on the pure-Rust `heifer` codec: full and region decodes
//! and the header-only geometry probes.
//!
//! `heifer` owns the container parsing, the HEVC decode and the container's own
//! orientation transforms (rotate/mirror/crop), so nothing here re-applies an Exif
//! `Orientation` tag from the retained Exif box — doing so would rotate the
//! picture a second time.
//!
//! # Colour
//!
//! [`decode_heic`] (and every variant here) decodes through `heifer`'s sRGB entry
//! point, which converts from the container's embedded ICC profile when it has
//! one and otherwise from its `nclx` colour description (tone-mapping PQ/HLG HDR
//! to SDR). That is why the buffer this module returns is already sRGB and is
//! deliberately **not** passed through `crate::colour`: a second conversion would
//! double-apply the source space. A file whose colour `heifer` cannot convert
//! (a non-RGB input profile, or a transfer characteristic it does not map) still
//! decodes — the coded samples are kept and logged, because a colour tag must
//! never fail an otherwise good photograph.
//!
//! # Regions
//!
//! [`decode_heic_region`] / [`decode_heic_region_with_control`] decode only a
//! [`Region`] in **post-transform display coordinates** (the coordinate space
//! [`probe_heic_display_dimensions`] reports). `heifer` owns the per-request
//! bound: for a tiled `grid` item it decodes only the tiles intersecting the
//! region and checks the requested ROI against `max_pixels` / the memory cap,
//! while a non-grid or alpha-attached image falls back to a full decode + crop
//! inside `heifer` (which enforces the full-image limits there). The region
//! path deliberately does **not** run the declared-canvas pre-check: a tiny
//! region of a container whose declared canvas is large is exactly what a
//! region decode is for, and `heifer`'s per-request limits are the bound.
//!
//! # Cancellation
//!
//! The `*_with_control` variants take an optional [`DecodeControl`]. `heifer`
//! checks it at tile/sequence boundaries and invokes its progress callback per
//! completed tile/sequence unit, so cancellation is best-effort at that
//! granularity (a single large non-grid decode checks at its start). A cancelled
//! decode maps to [`DecodeError::Cancelled`]; every other failure keeps its own
//! variant.
//!
//! # Budgets
//!
//! The pixel budget is enforced twice, on purpose:
//!
//! - A declared-geometry pre-check rejects a hostile *measurable* geometry from
//!   the container header, before any decoding work starts. [`probe_heic_dimensions`]
//!   applies it for a size-only caller (the daemon's `display_image` probe) and
//!   must therefore fail on any container whose extent it cannot establish;
//!   [`decode_heic`]'s own pre-check is narrower — it fires only on a measurable
//!   over-budget geometry and otherwise defers to the decoder, so a container the
//!   probe cannot size but `heifer` can assemble is still decoded (the limit
//!   below bounds it).
//! - `heifer` enforces the same ceiling itself, at the allocation site, against
//!   the picture it is about to produce — including a `grid` item's tile
//!   amplification. Every decode also sets [`MAX_HEIC_MEMORY_BYTES`] as a
//!   byte-level cap, so the derived-image buffers are bounded by bytes as well
//!   as pixels. That is the bound that holds when a container's declaration and
//!   its coded picture disagree, which is exactly why the pre-check is defence in
//!   depth rather than the load-bearing guard.

use crate::{DecodeError, MAX_DECODE_PIXELS, MAX_HEIC_MEMORY_BYTES};
use image::{DynamicImage, RgbImage, RgbaImage};
use tracing::warn;

pub use heifer::{DecodeControl, Region};

/// Decode a HEIC/HEIF image to sRGB [`DynamicImage`].
///
/// The decode runs under the decompression-bomb guard: the container's
/// *measurable* declared geometry is checked first (see `check_declared_budget`),
/// and the decoder enforces [`MAX_DECODE_PIXELS`] and [`MAX_HEIC_MEMORY_BYTES`]
/// itself against the picture it is about to allocate — so a hostile file is
/// rejected from its header and a maliciously-amplified grid cannot allocate past
/// the budget either. A container whose geometry cannot be measured is still
/// decoded: `heifer`'s own limit holds the allocation, so a file the size-only
/// [`probe_heic_dimensions`] would refuse as unmeasurable is not lost here.
///
/// The returned image is `Rgb8` when the container carries no alpha plane and
/// `Rgba8` when it does. Preserving that distinction matters downstream: the
/// vision path picks PNG over JPEG from the colour type, so an always-RGBA
/// buffer would re-encode every ordinary photo as PNG.
///
/// # Errors
///
/// Returns [`DecodeError::OverBudget`] when the declared geometry exceeds the
/// decompression-bomb guard, [`DecodeError::Heic`] when the container or the
/// HEVC bitstream does not decode, and [`DecodeError::Cancelled`] when a
/// [`DecodeControl`] was cancelled.
pub fn decode_heic(data: &[u8]) -> Result<DynamicImage, DecodeError> {
    decode_heic_with_control(data, None)
}

/// [`decode_heic`] with an optional [`DecodeControl`] for cancellation and
/// progress reporting.
///
/// The control is checked at `heifer`'s tile/sequence boundaries (see the module
/// docs), and a cancelled decode returns [`DecodeError::Cancelled`].
///
/// # Errors
///
/// Same as [`decode_heic`], plus [`DecodeError::Cancelled`].
pub fn decode_heic_with_control(
    data: &[u8],
    control: Option<&DecodeControl>,
) -> Result<DynamicImage, DecodeError> {
    // Defence in depth: reject a hostile *measurable* declared geometry from the
    // header, before the decoder does any work. `heifer` enforces the same budget
    // at the allocation site; this pre-check just fails faster, with a clearer
    // message. An unmeasurable geometry is not a rejection — see the helper.
    check_declared_budget(data)?;
    decode_with_limits(
        data,
        None,
        MAX_DECODE_PIXELS,
        MAX_HEIC_MEMORY_BYTES,
        control,
    )
}

/// Decode a rectangular [`Region`] of a HEIC/HEIF image to sRGB [`DynamicImage`].
///
/// `region` is in **post-transform display coordinates** (the space
/// [`probe_heic_display_dimensions`] reports), matching `heifer`'s `Region`
/// contract. The output contract matches [`decode_heic`]: sRGB, `Rgb8` when the
/// container has no alpha plane, `Rgba8` when it does.
///
/// Unlike [`decode_heic`], this does **not** run the declared-canvas pre-check:
/// a small region of a large declared canvas is a legitimate request, and
/// `heifer` applies its per-request `max_pixels` / memory bound. For a tiled
/// `grid` item it decodes only the tiles intersecting the region; a non-grid or
/// alpha-attached image falls back to a full decode + crop inside `heifer`,
/// which applies the full-image limits.
///
/// A region with a zero width or height is rejected — callers resolve non-empty
/// pixel regions via their own crop helper, but this public API must not panic.
///
/// # Errors
///
/// Returns [`DecodeError::Heic`] when the container does not decode or the
/// requested region is oversized, and [`DecodeError::Cancelled`] when a
/// [`DecodeControl`] was cancelled.
pub fn decode_heic_region(data: &[u8], region: Region) -> Result<DynamicImage, DecodeError> {
    decode_heic_region_with_control(data, region, None)
}

/// [`decode_heic_region`] with an optional [`DecodeControl`] for cancellation
/// and progress reporting.
///
/// # Errors
///
/// Same as [`decode_heic_region`].
pub fn decode_heic_region_with_control(
    data: &[u8],
    region: Region,
    control: Option<&DecodeControl>,
) -> Result<DynamicImage, DecodeError> {
    // `heifer`'s grid region path returns an empty 0x0 image for a zero-size
    // ROI and its non-grid crop yields an empty buffer; reject it here so a
    // zero-sized request is a clean error rather than a surprise buffer.
    if region.width == 0 || region.height == 0 {
        return Err(DecodeError::Heic(heifer::Error::Invalid(
            "requested region has a zero width or height",
        )));
    }
    decode_with_limits(
        data,
        Some(region),
        MAX_DECODE_PIXELS,
        MAX_HEIC_MEMORY_BYTES,
        control,
    )
}

/// Reject a *measurable* declared geometry that is over the decode budget,
/// without failing on a container the header cannot measure.
///
/// [`probe_heic_dimensions`] treats "cannot measure" as an error because a
/// size-only caller needs a real size. The decode does not: a container whose
/// primary item declares no extent of its own (an `iovl`/`iden` derived image
/// without an `ispe`) is one `heifer` can still assemble, and its own `max_pixels`
/// bound holds the allocation at the decoder's allocation site. So this pre-check
/// fires only on a measurable over-budget geometry and otherwise returns `Ok`,
/// letting the decoder (and its limit) take over.
fn check_declared_budget(data: &[u8]) -> Result<(), DecodeError> {
    // A container that does not parse has no declared geometry to check and is
    // about to fail in the decoder anyway, so an unmeasurable extent is not a
    // rejection here — the decoder's own pixel limit is the backstop.
    let Ok(file) = heifer_isobmff::HeifFile::parse(data) else {
        return Ok(());
    };
    match declared_canvas(&file, file.primary_id) {
        Ok(canvas) => crate::check_pixel_budget(canvas.0, canvas.1),
        Err(_) => Ok(()),
    }
}

/// [`decode_heic`]'s pixel decode with only the pixel budget supplied by the
/// caller (the byte cap stays at [`MAX_HEIC_MEMORY_BYTES`]): the in-decoder
/// pixel limit can be exercised by a test with a small value without also
/// tripping the byte cap.
#[cfg(test)]
fn decode_heic_with_budget(data: &[u8], max_pixels: u64) -> Result<DynamicImage, DecodeError> {
    decode_with_limits(data, None, max_pixels, MAX_HEIC_MEMORY_BYTES, None)
}

/// The pixel decode shared by the full and region entry points, with the limits
/// supplied by the caller.
///
/// The limits are parameters rather than constants so a test can exercise the
/// decoder's own `max_pixels` / `max_memory_bytes` rejection with a small value;
/// the public entry points pass [`MAX_DECODE_PIXELS`] and
/// [`MAX_HEIC_MEMORY_BYTES`]. The declared-geometry pre-check lives in the full
/// decode's caller.
fn decode_with_limits(
    data: &[u8],
    region: Option<Region>,
    max_pixels: u64,
    max_memory_bytes: u64,
    control: Option<&DecodeControl>,
) -> Result<DynamicImage, DecodeError> {
    // Built through the constructor + setters rather than a struct literal:
    // `heifer::Options` is `#[non_exhaustive]` and has grown a third field
    // (`fallback_to_coded_color`), which this path leaves at its strict default
    // because the fallback is handled explicitly below.
    let options = heifer::Options::new()
        .with_max_pixels(max_pixels)
        // heifer's byte budget is the hard bound on output + derived-image
        // buffers; for 8-bit samples it derives a pixel cap of
        // `max_memory_bytes / 12`, so `MAX_HEIC_MEMORY_BYTES` keeps the
        // `MAX_DECODE_PIXELS` allowance while bounding the byte total.
        .with_max_memory_bytes(max_memory_bytes)
        // `0` lets `heifer` use the machine's cores for a `grid` item's tiles,
        // which is what makes a phone photo's tiled decode bearable.
        .with_max_threads(0);
    // The sRGB entry point: the embedded ICC profile when the container has one,
    // otherwise the `nclx` description (or the HEVC VUI's primaries/transfer).
    // Using the plain decode here would hand back samples still in the source
    // space — a Display-P3 or BT.2020 photo read as sRGB, visibly desaturated.
    let decoded = match (region, control) {
        (None, None) => heifer::decode_srgb_rgba8(data, &options),
        (None, Some(control)) => heifer::decode_srgb_rgba8_with_control(data, &options, control),
        (Some(region), None) => heifer::decode_region_srgb_rgba8(data, region, &options),
        (Some(region), Some(control)) => {
            heifer::decode_region_srgb_rgba8_with_control(data, region, &options, control)
        }
    };
    let decoded = match decoded {
        Ok(decoded) => decoded,
        // `Unsupported` is broader than colour: `heifer` also reports an
        // unsupported item type, an uncompressed item, or an undersized alpha
        // plane this way. A colour space it cannot convert must not fail the
        // photo, so retry the plain decode (which skips the colour conversion)
        // and keep the coded samples; a genuinely unsupported file fails again
        // there with the same reason, so the retry is wasted only on that rare
        // path and never on the common one.
        Err(heifer::Error::Unsupported(reason)) => {
            warn!(
                %reason,
                "heifer declined the file (unconvertible colour or an unsupported feature); \
                 retrying without colour management"
            );
            let fallback = match (region, control) {
                (None, None) => heifer::decode_rgba8(data, &options),
                (None, Some(control)) => heifer::decode_rgba8_with_control(data, &options, control),
                (Some(region), None) => heifer::decode_region_rgba8(data, region, &options),
                (Some(region), Some(control)) => {
                    heifer::decode_region_rgba8_with_control(data, region, &options, control)
                }
            };
            fallback.map_err(map_heifer_error)?
        }
        Err(error) => return Err(map_heifer_error(error)),
    };
    let (width, height, has_alpha) = (decoded.width, decoded.height, decoded.has_alpha);
    // `into_rgb8` drops the (fully opaque) alpha plane in place, so an alpha-less
    // photo costs no second buffer to narrow.
    let img = if has_alpha {
        RgbaImage::from_raw(width, height, decoded.data).map(DynamicImage::ImageRgba8)
    } else {
        RgbImage::from_raw(width, height, decoded.into_rgb8()).map(DynamicImage::ImageRgb8)
    };
    img.ok_or(DecodeError::BufferSize { width, height })
}

/// Map a `heifer` decode failure onto the crate's decode error.
///
/// `Cancelled` gets its own variant so a caller can distinguish an aborted
/// decode from a malformed file; every other failure stays
/// [`DecodeError::Heic`] with its original display text.
fn map_heifer_error(error: heifer::Error) -> DecodeError {
    match error {
        heifer::Error::Cancelled => DecodeError::Cancelled,
        other => DecodeError::Heic(other),
    }
}

/// Report a HEIC/HEIF image's dimensions as the decode will produce them,
/// without decoding pixels.
///
/// This is **header-only** — it parses the container's box structure (no HEVC
/// decode, no pixel allocation), so it costs microseconds rather than the tens
/// to hundreds of milliseconds a full decode takes. A caller that needs only the
/// geometry (a size probe before displaying, a layout calculation) uses this
/// instead of paying for a decode.
///
/// The returned size is the one a decode will produce: `heifer`'s own header
/// reader resolves the primary item (a coded image, a `grid`'s assembled tiles,
/// an `iovl` composition or an `iden` reference) and applies that item's `clap`,
/// `irot` and `imir` transforms, so this crate carries no second implementation
/// of the container's transform arithmetic and no copy of it to drift from.
/// Because it trusts those declarations rather than inspecting the coded
/// picture, the probe is **conservative** — a file declaring an oversized extent
/// is rejected even if the coded picture would turn out to be small.
///
/// # Errors
///
/// Returns [`DecodeError::HeicGeometry`] when the container does not parse or has
/// no size for its primary item, and [`DecodeError::OverBudget`] when the
/// measurable extent exceeds [`MAX_DECODE_PIXELS`] — the probe never reports a
/// size over the decode budget. (The decode itself tolerates an unmeasurable
/// geometry; see [`decode_heic`].)
pub fn probe_heic_dimensions(data: &[u8]) -> Result<(u32, u32), DecodeError> {
    let file = parse_container(data)?;
    let display = display_dimensions(&file)?;
    // The budget keys on the extent the *decoder* allocates, which is the
    // container's own canvas rather than the cropped picture it hands back: an
    // `ispe` of 60000x60000 that a `clap` crops to 16x16 still makes the decoder
    // allocate 3.6e9 pixels. A derived image declares no separate canvas, so its
    // displayed extent is the only measurable one and is what the budget gets
    // checked against.
    let canvas = declared_canvas(&file, file.primary_id).unwrap_or(display);
    crate::check_pixel_budget(canvas.0, canvas.1)?;
    Ok(display)
}

/// Report a HEIC/HEIF image's **display** dimensions (post-transform, in pixels)
/// without decoding pixels and **without the declared-canvas budget check**.
///
/// This exists for region decoding: a fractional crop must be resolved against
/// the displayed extent (the coordinate space of [`Region`]) before calling
/// [`decode_heic_region`], and a legitimate small crop of a large-declared-canvas
/// container must not be refused by the full-image probe's budget gate.
///
/// **Only region decodes should call this.** Full-image and size-only callers
/// must keep using [`probe_heic_dimensions`], whose budget-rejecting contract
/// (never report a size over [`MAX_DECODE_PIXELS`]) must not change — this
/// helper deliberately has no budget check and would let an over-budget
/// declared extent through.
///
/// # Errors
///
/// Returns [`DecodeError::HeicGeometry`] when the container does not parse or has
/// no size for its primary item.
pub fn probe_heic_display_dimensions(data: &[u8]) -> Result<(u32, u32), DecodeError> {
    let file = parse_container(data)?;
    display_dimensions(&file)
}

/// Parse the container, mapping a parse failure to [`DecodeError::HeicGeometry`].
fn parse_container(data: &[u8]) -> Result<heifer_isobmff::HeifFile<'_>, DecodeError> {
    heifer_isobmff::HeifFile::parse(data)
        .map_err(|e| DecodeError::HeicGeometry(format!("the container does not parse: {e}")))
}

/// The primary item's display extent from `heifer`'s header reader, after its
/// `clap`/`irot`/`imir` transforms. Header-only, no budget check.
fn display_dimensions(file: &heifer_isobmff::HeifFile<'_>) -> Result<(u32, u32), DecodeError> {
    // The displayed extent comes from `heifer`, not from a replay of its
    // arithmetic. `item_info` is header-only and resolves every primary-item
    // shape the decoder handles, so it also sizes a derived image (`iovl`,
    // `iden`) whose extent lives in its payload or its source rather than in an
    // `ispe` of its own.
    let info = heifer::item_info(file, file.primary_id).map_err(|e| {
        DecodeError::HeicGeometry(format!("it declares no size for its primary image: {e}"))
    })?;
    Ok((info.width, info.height))
}

/// The container-declared allocation extent of a HEIC's primary item.
///
/// This is the size the pixel budget is checked against, because it is the
/// extent the decoder works at before the container's crop shrinks the picture:
/// a `grid` item's canvas (the assembled tiles), otherwise the item's `ispe`.
/// A container that declares neither is an error rather than a guessed size, and
/// the caller decides whether that is fatal (see [`probe_heic_dimensions`]) or a
/// reason to defer to the decoder's own limit (see [`check_declared_budget`]).
fn declared_canvas(
    file: &heifer_isobmff::HeifFile<'_>,
    id: heifer_isobmff::ItemId,
) -> Result<(u32, u32), DecodeError> {
    // `grid` errors when the item is not a grid at all, which is the signal to
    // fall back to the plain image extent rather than a hard failure.
    let canvas = if let Ok(grid) = file.grid(id) {
        (grid.output_width, grid.output_height)
    } else {
        match file.image_size(id) {
            Ok(Some(size)) => size,
            Ok(None) => {
                return Err(DecodeError::HeicGeometry(
                    "it declares no size for its primary image".to_string(),
                ));
            }
            Err(error) => {
                return Err(DecodeError::HeicGeometry(format!(
                    "its image size cannot be read: {error}"
                )));
            }
        }
    };
    if canvas.0 == 0 || canvas.1 == 0 {
        return Err(DecodeError::HeicGeometry(
            "it declares a zero-sized image".to_string(),
        ));
    }
    Ok(canvas)
}

#[cfg(test)]
mod tests;
