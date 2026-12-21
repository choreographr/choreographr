//! Unit tests for the image normalization pipeline.

use super::heic::is_heic;
use super::svg::is_svg;
use super::*;
use image::{ImageBuffer, Rgb, Rgba};

/// A 520x100 tiled HEIC (`grid` item): the region decode path decodes only
/// the tiles intersecting the requested rectangle.
const HEIC_TILED: &[u8] =
    include_bytes!("../../../choreo-image/tests/fixtures/heic-520x100-grid.heic");
/// A plain 16x16 HEIC (no grid, no alpha).
const HEIC_SMALL: &[u8] = include_bytes!("../tools/fixtures/heic-16x16.heic");

/// A tiny opaque image (3×2) to exercise the JPEG re-encode path.
fn opaque_rgb() -> DynamicImage {
    let buf: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(3, 2, |x, y| {
        // u8 pixel coordinates (3×2 image): the arithmetic never exceeds u8.
        #[expect(clippy::cast_possible_truncation)]
        Rgb([(x * 80) as u8, (y * 90) as u8, 40])
    });
    DynamicImage::ImageRgb8(buf)
}

fn as_png(img: &DynamicImage) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).unwrap();
    out.into_inner()
}

#[test]
fn opaque_image_reencodes_to_jpeg() {
    let bytes = as_png(&opaque_rgb());
    let out = normalize_bytes(&bytes, None).unwrap();
    assert_eq!(out.mime_type, "image/jpeg");
    assert_eq!(out.width, 3);
    assert_eq!(out.height, 2);
    // Re-encodes to a decodable JPEG.
    let decoded = image::load_from_memory(&out.data).unwrap();
    assert_eq!(decoded.dimensions(), (3, 2));
}

#[test]
fn transparent_image_reencodes_to_png() {
    let buf: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(4, 4, |x, y| {
        // u8 pixel coordinates (4×4 image): the arithmetic never exceeds u8.
        #[expect(clippy::cast_possible_truncation)]
        Rgba([x as u8, y as u8, 0, if x % 2 == 0 { 0 } else { 255 }])
    });
    let img = DynamicImage::ImageRgba8(buf);
    let bytes = as_png(&img);
    let out = normalize_bytes(&bytes, None).unwrap();
    assert_eq!(out.mime_type, "image/png");
    assert_eq!(out.width, 4);
    assert_eq!(out.height, 4);
}

#[test]
fn mask_normalization_always_yields_png() {
    let dir = tempfile::tempdir().unwrap();

    // An OPAQUE source would normalize to JPEG under the default policy;
    // the mask path must force PNG so a mask is never JPEG-encoded (JPEG
    // has no alpha channel, so a JPEG'd mask loses the edit region).
    let opaque = dir.path().join("opaque.png");
    std::fs::write(&opaque, as_png(&opaque_rgb())).unwrap();
    let out = load_and_normalize_mask(&opaque).unwrap();
    assert_eq!(out.mime_type, "image/png");
    assert_eq!((out.width, out.height), (3, 2));
    assert_eq!(image::guess_format(&out.data).unwrap(), ImageFormat::Png);

    // A source that already carries alpha stays PNG with its alpha channel
    // intact — the "transparent = editable region" convention survives.
    let buf: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(4, 4, |x, y| {
        #[expect(clippy::cast_possible_truncation)]
        Rgba([x as u8, y as u8, 0, if x % 2 == 0 { 0 } else { 255 }])
    });
    let alpha = dir.path().join("alpha.png");
    std::fs::write(&alpha, as_png(&DynamicImage::ImageRgba8(buf))).unwrap();
    let out = load_and_normalize_mask(&alpha).unwrap();
    assert_eq!(out.mime_type, "image/png");
    assert!(
        image::load_from_memory(&out.data)
            .unwrap()
            .color()
            .has_alpha()
    );
}

#[test]
fn fractional_crop_selects_the_sub_rectangle() {
    // 3×2 source; middle third by width, top half by height → 1×1 px.
    let bytes = as_png(&opaque_rgb());
    let region = CropRegion {
        x: 1.0 / 3.0,
        y: 0.0,
        width: 1.0 / 3.0,
        height: 0.5,
    };
    let out = normalize_bytes(&bytes, Some(region)).unwrap();
    assert_eq!((out.width, out.height), (1, 1));
    assert_eq!(out.mime_type, "image/jpeg");
}

#[test]
fn empty_crop_region_is_rejected() {
    // A zero-width region resolves to no pixels — reject it rather than
    // silently returning the whole image.
    let bytes = as_png(&opaque_rgb());
    let region = CropRegion {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 1.0,
    };
    let err = normalize_bytes(&bytes, Some(region)).unwrap_err();
    assert!(err.to_string().contains("does not overlap"), "{err}");
}

#[test]
fn full_region_matches_no_region() {
    // A full-image region must be a no-op: same dimensions as no crop.
    let bytes = as_png(&opaque_rgb());
    let region = CropRegion {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };
    let cropped = normalize_bytes(&bytes, Some(region)).unwrap();
    assert_eq!((cropped.width, cropped.height), (3, 2));
}

#[test]
fn svg_crop_renders_only_the_region() {
    // A 100×100 SVG cropped to the top-left quarter renders 50×25 at native
    // resolution: the region is drawn, not the whole tree downscaled.
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                <rect width='100' height='100' fill='blue'/></svg>";
    let region = CropRegion {
        x: 0.0,
        y: 0.0,
        width: 0.5,
        height: 0.25,
    };
    let out = normalize_bytes(svg, Some(region)).unwrap();
    assert_eq!((out.width, out.height), (50, 25));
}

#[test]
fn svg_crop_translates_to_the_requested_region() {
    // A left-black / right-white split SVG: cropping the right half must
    // show the white fill, proving the transform shifts the region to the
    // origin rather than merely resizing the output.
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'>\
                <rect width='50' height='100' fill='black'/>\
                <rect x='50' width='50' height='100' fill='white'/></svg>";
    let region = CropRegion {
        x: 0.5,
        y: 0.0,
        width: 0.5,
        height: 1.0,
    };
    let out = normalize_bytes(svg, Some(region)).unwrap();
    assert_eq!((out.width, out.height), (50, 100));
    let decoded = image::load_from_memory(&out.data).unwrap().to_rgb8();
    let pixel = decoded.get_pixel(25, 50).0;
    assert!(
        pixel[0] > 200 && pixel[1] > 200 && pixel[2] > 200,
        "expected the white right-hand fill, got {pixel:?}"
    );
}

#[test]
fn oversized_image_is_downscaled() {
    // A 2002×1001 image (longest edge 2002 > the 2000 cap, exact 2:1
    // aspect) is downscaled to fit. Kept barely over the cap deliberately:
    // the unoptimized dev profile makes the Lanczos3 resample and BMP
    // decode the cost here, and the test only needs *some* longest edge
    // over the cap plus a clean 2:1 ratio (so the 2000×1000 output is
    // exact) — a huge source adds seconds of resampling for no extra
    // coverage.
    //
    // Encoded as UNCOMPRESSED BMP with an opaque (RGB, no-alpha) buffer:
    // the behavior under test is the *downscale*, and a PNG round-trip of a
    // multi-megapixel image costs seconds of deflate/inflate in the
    // unoptimized dev profile for zero added coverage (the transparent-PNG
    // re-encode path has its own tiny test below). Opaque input also keeps
    // the output on the JPEG re-encode path (no alpha), which is cheap.
    let buf: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(2002, 1001, |x, y| {
        // u8 pixel coordinates: x wraps by design across the 2002-px width,
        // y (0..1001) is truncated mod 256 — the pattern is cosmetic.
        #[expect(clippy::cast_possible_truncation)]
        Rgb([x as u8, y as u8, 100])
    });
    let img = DynamicImage::ImageRgb8(buf);
    let mut bytes = Cursor::new(Vec::new());
    img.write_to(&mut bytes, ImageFormat::Bmp).unwrap();
    let out = normalize_bytes(&bytes.into_inner(), None).unwrap();
    assert!(out.width <= MAX_IMAGE_DIMENSION);
    assert!(out.height <= MAX_IMAGE_DIMENSION);
    // Aspect ratio preserved (2000×1000), opaque input → JPEG output.
    assert_eq!(out.width, 2000);
    assert_eq!(out.height, 1000);
    assert_eq!(out.mime_type, "image/jpeg");
}

#[cfg(not(feature = "avif"))]
#[test]
fn gated_avif_is_rejected_when_feature_disabled() {
    // An AVIF `ftyp` header is recognized by magic regardless, but is only
    // accepted when the gated `avif` feature is enabled.
    let err = normalize_bytes(b"\0\0\0\x18ftypavif", None).unwrap_err();
    assert!(
        err.to_string().contains("unsupported image format"),
        "{err}"
    );
}

#[test]
fn bmp_is_now_supported() {
    // BMP is a guessable raster format and is in the supported set.
    // (This is a decode that will fail on truncation, not an unsupported
    // format — assert it is *not* the unsupported-format rejection.)
    let err = normalize_bytes(b"BM\0\0\0\0\0\0\0\0", None).unwrap_err();
    assert!(
        !err.to_string().contains("unsupported image format"),
        "{err}"
    );
}

#[test]
fn heic_region_decode_matches_full_decode_and_crop() {
    // Pick a region that crosses the tiled fixture's 512-px tile boundary
    // (x 468..520, y 10..40), so the grid region path exercises decoding
    // intersecting tiles rather than a single tile or the full image.
    let region = CropRegion {
        x: 0.9,
        y: 0.1,
        width: 0.1,
        height: 0.3,
    };
    let full = choreo_image::decode_heic(HEIC_TILED).expect("the tiled heic decodes");
    let rect = region
        .to_pixels(full.width(), full.height())
        .expect("the region resolves");
    let expected = finalize(
        full.crop_imm(rect.x, rect.y, rect.width, rect.height),
        "heic",
        Encode::Auto,
    )
    .expect("finalize the cropped full decode");
    let actual = normalize_bytes(HEIC_TILED, Some(region)).expect("the region normalizes");
    assert_eq!((actual.width, actual.height), (rect.width, rect.height));
    assert_eq!(
        (actual.width, actual.height),
        (expected.width, expected.height)
    );
    assert_eq!(
        actual.data, expected.data,
        "the region decode must produce the same pixels as full decode + crop"
    );

    // The non-grid fixture takes heifer's full-decode-then-crop fallback;
    // its region still matches the full decode cropped to the same pixels.
    let region = CropRegion {
        x: 0.25,
        y: 0.25,
        width: 0.5,
        height: 0.5,
    };
    let full = choreo_image::decode_heic(HEIC_SMALL).expect("the small heic decodes");
    let rect = region
        .to_pixels(full.width(), full.height())
        .expect("the region resolves");
    let expected = finalize(
        full.crop_imm(rect.x, rect.y, rect.width, rect.height),
        "heic",
        Encode::Auto,
    )
    .expect("finalize the cropped full decode");
    let actual = normalize_bytes(HEIC_SMALL, Some(region)).expect("the region normalizes");
    assert_eq!((actual.width, actual.height), (8, 8));
    assert_eq!(actual.data, expected.data);
}

#[test]
fn heic_empty_or_outside_region_is_rejected_unchanged() {
    let cases = [
        // Zero height: empty after clamping.
        CropRegion {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 0.0,
        },
        // Left edge at 1.0: entirely outside the image.
        CropRegion {
            x: 1.0,
            y: 0.0,
            width: 0.5,
            height: 0.5,
        },
    ];
    for region in cases {
        let err = normalize_bytes(HEIC_TILED, Some(region)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "crop region does not overlap the image");
    }
}

#[test]
fn cancelled_heic_decode_maps_to_interrupted() {
    let control = DecodeControl::new();
    control.cancel();
    let region = CropRegion {
        x: 0.0,
        y: 0.0,
        width: 0.5,
        height: 0.5,
    };
    for requested in [None, Some(region)] {
        let err = normalize_bytes_with_control(HEIC_TILED, requested, Some(&control))
            .expect_err("a cancelled decode must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(
            is_decode_cancelled(&err),
            "the cancellation carries the DecodeCancelled marker"
        );
    }

    // The path-reading helpers thread the same control to the decoder.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tiled.heic");
    std::fs::write(&path, HEIC_TILED).unwrap();
    let err = load_and_normalize_with_control(&path, None, Some(&control)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    assert!(is_decode_cancelled(&err));
    let err = load_and_normalize_mask_with_control(&path, Some(&control)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    assert!(is_decode_cancelled(&err));
}

#[test]
fn empty_bytes_are_rejected() {
    assert!(normalize_bytes(&[], None).is_err());
}

#[test]
fn heic_is_detected_by_ftyp_brand() {
    assert!(is_heic(b"\0\0\0\x18ftypheic\x00\x00\x00\x00heicmif1"));
    assert!(is_heic(b"\0\0\0\x18ftypheix\x00\x00\x00\x00mif1heix"));
    // AVIF must NOT be routed to the HEIC decoder.
    assert!(!is_heic(b"\0\0\0\x18ftypavif\x00\x00\x00\x00avifmif1"));
    assert!(!is_heic(b"not a box at all"));
}

#[test]
fn svg_is_detected_by_content() {
    assert!(is_svg(b"<svg xmlns='http://www.w3.org/2000/svg'></svg>"));
    assert!(is_svg(b"  \n<?xml version='1.0'?><svg></svg>"));
    assert!(!is_svg(b"\x89PNG\r\n\x1a\n"));
    assert!(!is_svg(b"plain text"));
    // A `<`-prefixed prefix shorter than the four-byte `<svg` needle has
    // zero candidate windows and must not match.
    assert!(!is_svg(b"<"));
    assert!(!is_svg(b"<sv"));
}
