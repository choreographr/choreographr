//! Unit tests for the HEIC decode and its header-only geometry probe.

use super::*;
use heifer_isobmff::HeifFile;
use heifer_isobmff::boxes::Property;
use image::{ColorType, GenericImageView};

/// A 16×16 HEIC with no embedded colour profile and no alpha plane.
const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/heic-16x16.heic");
/// The same 16×16 picture tagged with an embedded `AdobeRGB` ICC profile.
const FIXTURE_ICC: &[u8] = include_bytes!("../../tests/fixtures/heic-16x16-icc.heic");
/// A 65×41 4:2:0 picture, stored one pixel larger on each side and cropped back
/// down by a `clap`.
///
/// An odd extent in 4:2:0 rounds up to the chroma grid on encode, so the
/// container declares a 66×42 `ispe` and shrinks it with a clean aperture — the
/// transform the probe has to apply.
const FIXTURE_CROPPED: &[u8] = include_bytes!("../../tests/fixtures/heic-65x41-clap.heic");
/// A 520×100 4:2:0 picture: one 512-pixel tile plus a sliver, so it is stored as
/// a 2×1 `grid` and assembled on decode — the other transform path the probe
/// has to measure.
const FIXTURE_TILED: &[u8] = include_bytes!("../../tests/fixtures/heic-520x100-grid.heic");

/// Encode a mixed-colour ramp as a HEIC, through `heifer`'s own encoder.
///
/// The encoder is the only way to obtain a container carrying the `nclx` colour
/// description the colour tests patch in place, and going through the real
/// encoder means those tests check the colour path against a container a real
/// file could carry. The two geometry fixtures are checked in rather than
/// encoded here because a single HEVC encode of a tiled picture costs more than
/// every other test in this crate combined (see the `heifer` profile override in
/// the root `Cargo.toml`), and a fixed container also stops the geometry test
/// from tracking `heifer`'s own tile-size and rounding heuristics.
fn encode(width: u32, height: u32, format: heifer::EncodeFormat) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            // A saturated, non-neutral ramp: a colour transform must move it.
            #[expect(clippy::cast_possible_truncation)]
            rgba.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 200, 255]);
        }
    }
    // `EncodeOptions` is `#[non_exhaustive]`, so build it through the
    // constructor + setter rather than a struct literal.
    let options = heifer::EncodeOptions::new()
        // Every core, so a `grid`'s tiles are encoded in parallel. Each tile is
        // coded independently, so this changes the wall time and not the bytes.
        .with_max_threads(0)
        .with_format(format);
    heifer::encode_rgba8(width, height, &rgba, &options).expect("encode a heic")
}

/// Rewrite the container's `nclx` colour description in place.
///
/// The `colr` box holds `nclx`, then the primaries and transfer characteristics
/// as big-endian `u16`s, then the matrix and range. Patching the two code points
/// is how a Display-P3/BT.2020 (or an HDR) camera file is simulated without
/// shipping a second multi-megabyte fixture.
fn patch_nclx(heic: &[u8], primaries: u16, transfer: u16) -> Vec<u8> {
    let mut bytes = heic.to_vec();
    let idx = bytes
        .windows(4)
        .position(|w| w == b"nclx")
        .expect("the encoder writes an nclx colour description");
    bytes[idx + 4..idx + 6].copy_from_slice(&primaries.to_be_bytes());
    bytes[idx + 6..idx + 8].copy_from_slice(&transfer.to_be_bytes());
    bytes
}

/// Rewrite the first `ispe` extent's width and height in place, producing a
/// container that *declares* a bomb-sized image.
///
/// The box layout is: `ispe` type at `idx` (a 4-byte size precedes it), then
/// the full-box `version/flags` at `idx + 4`, and the two big-endian `u32`
/// extents at `idx + 8` and `idx + 12`.
fn patch_ispe_extent(heic: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut bytes = heic.to_vec();
    let idx = bytes
        .windows(4)
        .position(|w| w == b"ispe")
        .expect("the fixture carries an ispe box");
    bytes[idx + 8..idx + 12].copy_from_slice(&width.to_be_bytes());
    bytes[idx + 12..idx + 16].copy_from_slice(&height.to_be_bytes());
    bytes
}

/// The first pixel of a decoded image, as 8-bit RGB.
fn first_pixel(img: &DynamicImage) -> [u8; 3] {
    let px = img.to_rgba8().get_pixel(0, 0).0;
    [px[0], px[1], px[2]]
}

#[test]
fn decode_heic_rejects_non_heif_bytes() {
    // Non-HEIF bytes cannot be measured, so the decode's header pre-check defers
    // (see `check_declared_budget`) rather than failing itself — the container
    // decode is what rejects them.
    let error = decode_heic(&[1, 2, 3]).unwrap_err();
    assert!(
        matches!(error, DecodeError::Heic(_)),
        "non-HEIF bytes should fail in the container decode, got: {error}"
    );
}

#[test]
fn decode_pre_check_defers_on_unmeasurable_geometry() {
    // The decode pre-check must only reject a *measurable* over-budget geometry;
    // an unmeasurable container is handed to the decoder, whose own `max_pixels`
    // bound holds the allocation. Bytes that are not a container cannot be
    // measured, so the pre-check is `Ok` and the decode fails as a container
    // error, not a geometry rejection.
    assert!(check_declared_budget(&[1, 2, 3]).is_ok());
    assert!(matches!(
        decode_heic(&[1, 2, 3]).unwrap_err(),
        DecodeError::Heic(_)
    ));
}

#[test]
fn decode_heic_decodes_the_plain_fixture() {
    let img = decode_heic(FIXTURE).expect("the 16x16 fixture should decode");
    assert_eq!(img.dimensions(), (16, 16));
    // A container with no alpha plane must come back as RGB, not RGBA with an
    // opaque alpha channel: the vision path chooses PNG over JPEG from the
    // colour type, so an always-RGBA buffer would re-encode every photo as PNG.
    assert_eq!(img.color(), ColorType::Rgb8);
}

#[test]
fn decode_heic_colour_manages_an_icc_tagged_fixture() {
    // An ICC-tagged HEIC decodes, and `heifer` applies the profile during the
    // decode. The assertion stops at "the profile is usable by a CMM": the
    // converted pixel values depend on the CMM's numerics, which is not
    // something this crate should pin.
    let img = decode_heic(FIXTURE_ICC).expect("the icc fixture should decode");
    assert_eq!(img.dimensions(), (16, 16));

    let metadata = heifer::read_metadata(FIXTURE_ICC).expect("metadata should parse");
    let icc = metadata
        .icc_profile
        .expect("the fixture carries an embedded ICC profile");
    assert!(
        moxcms::ColorProfile::new_from_slice(&icc).is_ok(),
        "the embedded profile must be usable by a colour engine"
    );
}

#[test]
fn decode_heic_applies_the_nclx_colour_description() {
    // A container that signals its colour through `nclx` (as Android and many
    // cameras do) must be converted to sRGB by the decode. `heifer`'s plain
    // entry point would hand back the coded samples, so comparing against it is
    // what pins the sRGB entry point being used.
    let heic = patch_nclx(
        &encode(32, 32, heifer::EncodeFormat::Lossless),
        9,  // BT.2020 primaries: wider than sRGB, so the numbers must move
        13, // sRGB transfer
    );
    let options = heifer::Options::default();
    let coded = heifer::decode_rgba8(&heic, &options).expect("decode the coded samples");
    let coded_pixel = [coded.data[0], coded.data[1], coded.data[2]];

    let ours = decode_heic(&heic).expect("the nclx-tagged heic should decode");
    let pixel = first_pixel(&ours);
    assert_ne!(
        pixel, coded_pixel,
        "BT.2020 samples re-read as sRGB is exactly the bug this pins"
    );
    assert_eq!(
        pixel,
        first_pixel(&DynamicImage::ImageRgba8(
            RgbaImage::from_raw(
                coded.width,
                coded.height,
                heifer::decode_srgb_rgba8(&heic, &options)
                    .expect("decode to sRGB")
                    .data,
            )
            .expect("the sRGB buffer matches its declared size"),
        )),
        "the decode must return the colour-managed samples"
    );
}

#[test]
fn decode_heic_keeps_the_coded_samples_when_the_colour_space_is_unsupported() {
    // Transfer 17 (SMPTE ST 428-1) is one `heifer` does not convert. That must
    // not fail the photo — the coded samples come back, exactly as an untagged
    // source is handled.
    let heic = patch_nclx(
        &encode(32, 32, heifer::EncodeFormat::Lossless),
        9,
        17, // SMPTE ST 428-1 (DCDM)
    );
    assert!(
        heifer::decode_srgb_rgba8(&heic, &heifer::Options::default()).is_err(),
        "the fixture must actually exercise the unsupported-colour path"
    );

    let ours = decode_heic(&heic).expect("an unconvertible colour space must not fail the decode");
    let coded =
        heifer::decode_rgba8(&heic, &heifer::Options::default()).expect("decode the coded samples");
    assert_eq!(
        first_pixel(&ours),
        [coded.data[0], coded.data[1], coded.data[2]]
    );
}

#[test]
fn decode_heic_tone_maps_a_pq_hdr_colour_description() {
    // PQ (`nclx` transfer 16) is HDR: `heifer` now tone-maps it to SDR for its
    // sRGB entry point instead of refusing the conversion. The sRGB entry point
    // must therefore succeed and its converted samples are what our decode
    // returns.
    let heic = patch_nclx(
        &encode(32, 32, heifer::EncodeFormat::Lossless),
        9,
        16, // PQ / SMPTE ST 2084
    );
    let converted = heifer::decode_srgb_rgba8(&heic, &heifer::Options::default())
        .expect("heifer tone-maps PQ to sRGB");
    let ours = decode_heic(&heic).expect("a PQ-tagged heic should decode");
    assert_eq!(
        first_pixel(&ours),
        [converted.data[0], converted.data[1], converted.data[2]]
    );
}

#[test]
fn probe_heic_dimensions_reports_the_declared_size() {
    assert_eq!(
        probe_heic_dimensions(FIXTURE).expect("probe the plain fixture"),
        (16, 16)
    );
    assert_eq!(
        probe_heic_dimensions(FIXTURE_ICC).expect("probe the icc fixture"),
        (16, 16)
    );
    assert!(probe_heic_dimensions(b"not a heif file").is_err());
}

#[test]
fn declared_geometry_bomb_is_rejected_by_both_probe_and_decode() {
    // Patching the declared `ispe` extent turns an in-budget picture into one
    // that *claims* 60_000 x 60_000 pixels (3.6e9, far over the budget) while
    // its coded picture stays tiny. Both entry points must reject it: the probe
    // (so a size caller never sees a bomb dimension) and the decode (before the
    // decoder does any work). The guard keys on the *declared allocation*
    // extent, which the container's crop does not shrink — this fixture's crop
    // stays 16x16, so a guard that looked at the cropped size would let the
    // over-budget extent through.
    let bomb = patch_ispe_extent(FIXTURE, 60_000, 60_000);
    for error in [
        probe_heic_dimensions(&bomb).unwrap_err(),
        decode_heic(&bomb).unwrap_err(),
    ] {
        assert!(
            matches!(&error, DecodeError::OverBudget { .. }),
            "expected the over-budget error, got: {error}"
        );
    }
}

#[test]
fn decode_heic_enforces_the_decoders_own_pixel_limit() {
    // The declared geometry (16x16) fits any sane budget, so this reaches
    // `heifer` and is rejected by *its* `max_pixels` bound against the picture
    // it would allocate — proving the in-decoder limit is actually wired, not
    // just our header pre-check.
    match decode_heic_with_budget(FIXTURE, 100).unwrap_err() {
        DecodeError::Heic(heifer::Error::Invalid(_) | heifer::Error::Hevc(_)) => {}
        other => panic!("expected the decoder's size-limit rejection, got: {other}"),
    }
}

#[test]
fn decode_heic_enforces_the_decoders_own_byte_cap() {
    // The fixture is only 16x16 (256 px), well within the pixel budget, so a
    // deliberately small byte cap must trip `heifer`'s derived pixel limit:
    // for 8-bit samples it allows `max_memory_bytes / 12` pixels, so 120 bytes
    // admits 10 pixels and rejects the 256-pixel fixture with its limit error.
    let error = decode_with_limits(FIXTURE, None, MAX_DECODE_PIXELS, 120, None).unwrap_err();
    assert!(
        matches!(
            error,
            DecodeError::Heic(heifer::Error::Invalid(_) | heifer::Error::Hevc(_))
        ),
        "expected the decoder's byte-limit rejection, got: {error}"
    );
}

#[test]
fn decode_heic_region_matches_full_decode_crop() {
    // A tiled fixture decodes only its intersecting tiles via the region path;
    // the result must be pixel-for-pixel the crop of the full decode.
    let full = decode_heic(FIXTURE_TILED).expect("the tiled fixture decodes");
    let region = Region::new(10, 20, 120, 40);
    let cropped = decode_heic_region(FIXTURE_TILED, region).expect("the region decodes");
    assert_eq!(cropped.dimensions(), (120, 40));
    assert_eq!(cropped.color(), full.color());
    let expected = full.crop_imm(region.x, region.y, region.width, region.height);
    assert_eq!(cropped.to_rgba8(), expected.to_rgba8());

    // A non-grid picture goes through heifer's full-decode-then-crop fallback;
    // the result must still match the full decode cropped to the same region.
    let region = Region::new(4, 4, 8, 8);
    let full = decode_heic(FIXTURE).expect("the plain fixture decodes");
    let cropped = decode_heic_region(FIXTURE, region).expect("the plain region decodes");
    assert_eq!(cropped.dimensions(), (8, 8));
    assert_eq!(cropped.color(), full.color());
    let expected = full.crop_imm(region.x, region.y, region.width, region.height);
    assert_eq!(cropped.to_rgba8(), expected.to_rgba8());
}

#[test]
fn decode_heic_region_rejects_a_zero_sized_region() {
    // Callers resolve non-empty regions from fractional crops, but the public
    // API must reject a zero-width or zero-height request rather than panic or
    // hand back an unexpected empty buffer.
    for region in [Region::new(0, 0, 0, 4), Region::new(0, 0, 4, 0)] {
        let error = decode_heic_region(FIXTURE, region).unwrap_err();
        assert!(
            matches!(error, DecodeError::Heic(heifer::Error::Invalid(_))),
            "expected a zero-region rejection, got: {error}"
        );
    }
}

#[test]
fn decode_heic_with_control_reports_cancellation() {
    let control = DecodeControl::new();
    control.cancel();
    assert!(
        matches!(
            decode_heic_with_control(FIXTURE, Some(&control)).unwrap_err(),
            DecodeError::Cancelled
        ),
        "a pre-cancelled full decode must report Cancelled"
    );
    assert!(
        matches!(
            decode_heic_region_with_control(FIXTURE_TILED, Region::new(0, 0, 8, 8), Some(&control))
                .unwrap_err(),
            DecodeError::Cancelled
        ),
        "a pre-cancelled region decode must report Cancelled"
    );
}

#[test]
fn probe_heic_display_dimensions_has_no_budget_gate() {
    // The region-caller helper reports the display extent for the ordinary
    // fixtures and deliberately skips the declared-canvas budget check that
    // `probe_heic_dimensions` applies.
    assert_eq!(probe_heic_display_dimensions(FIXTURE).unwrap(), (16, 16));
    assert_eq!(
        probe_heic_display_dimensions(FIXTURE_CROPPED).unwrap(),
        (65, 41)
    );
    assert_eq!(
        probe_heic_display_dimensions(FIXTURE_TILED).unwrap(),
        (520, 100)
    );

    let bomb = patch_ispe_extent(FIXTURE, 60_000, 60_000);
    assert!(
        matches!(
            probe_heic_dimensions(&bomb).unwrap_err(),
            DecodeError::OverBudget { .. }
        ),
        "the full-image probe must keep rejecting an over-budget declared extent"
    );
    assert!(
        probe_heic_display_dimensions(&bomb).is_ok(),
        "the region-only display helper must not apply the full-canvas budget gate"
    );
}

#[test]
fn probe_dimensions_agree_with_the_decode() {
    // The probe reports `heifer`'s own header-read extent, so it must predict
    // exactly what that same decoder produces for a cropped and a tiled picture.
    // Because both numbers come from upstream, a drift in its crop arithmetic can
    // no longer make the probe and the decode disagree — what this pins is that
    // the probe really is reading the transform pipeline (`clap`, and the `grid`
    // canvas) rather than a raw `ispe`.
    //
    // Each fixture is checked to carry the box structure it exists for, by
    // parsing it rather than by scanning for the four-character box name: a raw
    // byte scan can hit those bytes inside a compressed payload, which would
    // leave this test passing for a fixture whose transform had gone away.
    let cropped = HeifFile::parse(FIXTURE_CROPPED).expect("the cropped fixture parses");
    let mut cropped_properties = cropped
        .item_properties(cropped.primary_id)
        .expect("the cropped fixture's primary item is well formed");
    assert!(
        cropped_properties.any(|property| matches!(property, Property::CleanAperture { .. })),
        "the cropped fixture must carry the `clap` transform the probe has to apply"
    );
    let tiled = HeifFile::parse(FIXTURE_TILED).expect("the tiled fixture parses");
    assert!(
        tiled.grid(tiled.primary_id).is_ok(),
        "the tiled fixture must be stored as a `grid`"
    );

    for (label, heic, expected) in [
        ("cropped", FIXTURE_CROPPED, (65, 41)),
        ("tiled", FIXTURE_TILED, (520, 100)),
    ] {
        let probe = probe_heic_dimensions(heic).unwrap_or_else(|e| panic!("{label}: probe: {e}"));
        let decode = decode_heic(heic).unwrap_or_else(|e| panic!("{label}: decode: {e}"));
        assert_eq!(probe, expected, "{label}: the probe must report the extent");
        assert_eq!(
            decode.dimensions(),
            expected,
            "{label}: the decoder must produce the extent the probe reported"
        );
    }
}
