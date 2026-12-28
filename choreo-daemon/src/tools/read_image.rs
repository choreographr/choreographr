//! `read_image`: read an image file from disk and feed it back to a
//! vision-capable model.
//!
//! The tool normalizes the image (resize / MIME / re-encode — see
//! `crate::image_prep`), reports a text handle (path, dimensions, MIME, byte
//! size) the model can reason about, and carries an [`ImageReference`] (path +
//! metadata + the normalized bytes) in its `Return` value that the framework
//! hands to the request builder via the `extract_image_ref` hook. The reference
//! now carries the normalized bytes durably (daemon-only), so the request
//! builder attaches them directly instead of re-reading the source file.
//!
//! The reference travels with the per-invocation `ReadImageReturn` (read from
//! `ret` in the hook), not a shared `Mutex` slot: the tool is registered once
//! and shared across sessions, so parking the reference on `&self` would let a
//! concurrent session's invocation overwrite it before this invocation's hook
//! reads it back.
//!
//! An optional `region` (fractions of the image) crops the image server-side
//! before it is normalized, so a caller can inspect a sub-area at native
//! resolution without writing a cropped copy to disk. The crop is applied by
//! `crate::image_prep` (from decoded pixels for raster/HEIC sources, or into the
//! rasterizer for SVG); the reference then carries the cropped bytes.
//!
//! v1 accepts local file paths only. URLs / clipboard paste are future work.

use super::{ToolExecError, truncate_tool_output};
use crate::image_prep::{self, CropRegion};
use choreo_keystore::ServiceCredential;
use choreo_proto::ImageReference;
use choreo_shared::quantity::format_bytes;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tracing::{debug, info, warn};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadImageArgs {
    /// Path to an image file to read (relative to the working directory, or
    /// absolute).
    pub path: String,
    /// Optional sub-rectangle to read instead of the whole image, as fractions
    /// (0.0–1.0) of the image's width and height. Omit to read the whole image.
    /// A crop reaches the model at native resolution (the whole image is
    /// otherwise downscaled to fit 2000px on its longest edge), so this is the
    /// way to inspect fine detail without writing a cropped copy to disk.
    pub region: Option<RegionArg>,
}

/// An optional sub-rectangle to read, given as fractions of the image's
/// displayed extent.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RegionArg {
    /// Left edge as a fraction of the image width (0.0 = left edge).
    pub x: f32,
    /// Top edge as a fraction of the image height (0.0 = top edge).
    pub y: f32,
    /// Region width as a fraction of the image width (must be > 0.0).
    pub width: f32,
    /// Region height as a fraction of the image height (must be > 0.0).
    pub height: f32,
}

impl RegionArg {
    /// Validate the fractions and convert to the crate's crop type.
    ///
    /// The fractions must be finite, `x`/`y` in `[0, 1)`, `width`/`height`
    /// positive, and the region must stay within the unit square. A tiny
    /// tolerance lets `x + width` sum to exactly 1.0 through float rounding.
    fn validate(&self, path: &str) -> Result<CropRegion, ToolExecError> {
        const TOL: f32 = 1e-6;
        let finite = self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite();
        let valid = finite
            && (0.0..1.0).contains(&self.x)
            && (0.0..1.0).contains(&self.y)
            && self.width > 0.0
            && self.height > 0.0
            && self.x + self.width <= 1.0 + TOL
            && self.y + self.height <= 1.0 + TOL;
        if !valid {
            return Err(ToolExecError(format!(
                "invalid region for `{path}`: x and y must be in [0, 1), width and \
                 height must be > 0, and x+width and y+height must not exceed 1 \
                 (got x={}, y={}, width={}, height={})",
                self.x, self.y, self.width, self.height
            )));
        }
        Ok(CropRegion {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        })
    }
}

/// The `read_image` tool's return value: a human-readable text handle plus the
/// parsed image reference, so the framework's `extract_image_ref` hook reads
/// the reference straight off the per-invocation return value (no shared
/// state). `impl Serialize` emits only `text`, so the JSON tool result is a
/// plain string exactly as before.
#[derive(Debug)]
pub struct ReadImageReturn {
    /// The text handle (path, dimensions, MIME, bytes) shown to the model.
    pub text: String,
    /// The image reference (path + metadata) fed back to vision models.
    pub reference: ImageReference,
}

impl Serialize for ReadImageReturn {
    /// Serialize to just the text handle, keeping the JSON wire format a plain
    /// string (identical to the previous `Return = String`).
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl JsonSchema for ReadImageReturn {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ReadImageReturn")
    }

    fn json_schema(_gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({ "type": "string" })
    }
}

pub(crate) struct ReadImage {}

impl ReadImage {
    pub(crate) fn new() -> Self {
        ReadImage {}
    }
}

/// Resolve `path` against the working directory and normalize the file into a
/// vision image. Returns the prepared image plus the resolved path to embed in
/// the reference.
fn resolve_and_normalize(
    args: &ReadImageArgs,
    working_dir: Option<&Path>,
    region: Option<CropRegion>,
    control: Option<&choreo_image::DecodeControl>,
) -> Result<(std::path::PathBuf, image_prep::PreparedVisionImage), ToolExecError> {
    if args.path.trim().is_empty() {
        return Err(ToolExecError(
            "missing required string argument: path".to_string(),
        ));
    }
    let resolved = super::resolve_path(&args.path, working_dir);
    match image_prep::load_and_normalize_with_control(&resolved, region, control) {
        Ok(prep) => {
            debug!(
                path = %resolved.display(),
                "read_image: normalized image file"
            );
            Ok((resolved, prep))
        }
        Err(e) => {
            warn!(path = %resolved.display(), error = %e, "read_image: failed to read image");
            Err(super::decode_control::image_io_error(
                &e,
                "image read cancelled",
                |e| format!("failed to read image: {e}"),
            ))
        }
    }
}

impl super::Tool for ReadImage {
    type Args = ReadImageArgs;
    type Return = ReadImageReturn;
    type Error = ToolExecError;

    fn name(&self) -> &'static str {
        "read_image"
    }
    fn description(&self) -> &'static str {
        "Read an image file from the local workspace and provide it to a vision-capable model as image input. Returns the image's path, dimensions, and MIME type, and feeds the image to the model on the next request."
    }
    fn describe_invocation(&self, args: &Self::Args) -> String {
        match &args.region {
            Some(r) => format!(
                "Reading region (x={}, y={}, {}×{}) of image `{}`.",
                r.x, r.y, r.width, r.height, args.path
            ),
            None => format!("Reading image `{}`.", args.path),
        }
    }

    fn return_string(ret: &Self::Return) -> String {
        ret.text.clone()
    }

    fn execute(
        &self,
        args: Self::Args,
        _x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&Path>,
        ctx: Option<&super::context::ToolContext>,
    ) -> Result<Self::Return, Self::Error> {
        // Validate the crop before touching disk so a bad region fails fast.
        let region = args
            .region
            .as_ref()
            .map(|r| r.validate(&args.path))
            .transpose()?;
        let control = super::decode_control::decode_control_for(ctx);
        let (resolved, prep) = resolve_and_normalize(&args, working_dir, region, control.as_ref())?;
        // Capture the byte length before moving `prep.data` into the reference
        // (the text handle and log below still need it).
        let byte_len = prep.data.len();
        let reference = ImageReference {
            path: resolved.display().to_string(),
            mime_type: prep.mime_type.to_string(),
            width: prep.width,
            height: prep.height,
            // Move the normalized bytes into the reference so the request
            // builder can attach them directly without re-reading the source.
            data: prep.data,
        };
        let text = truncate_tool_output(&format!(
            "read image: {} ({}x{}, {}, {})",
            resolved.display(),
            prep.width,
            prep.height,
            prep.mime_type,
            format_bytes(byte_len as u64, None),
        ));
        info!(
            path = %resolved.display(),
            width = prep.width,
            height = prep.height,
            mime = %prep.mime_type,
            bytes = byte_len,
            "read_image: read image successfully"
        );
        // Carry the reference in the return value for the framework's
        // `extract_image_ref` hook to read from `ret` (no shared-state parking).
        Ok(ReadImageReturn { text, reference })
    }

    fn extract_image_ref(&self, ret: &Self::Return) -> Option<ImageReference> {
        Some(ret.reference.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Tool as _;
    use super::*;
    use std::io::Write;

    fn run(path: &str) -> Result<String, ToolExecError> {
        let tool = ReadImage::new();
        tool.execute(
            ReadImageArgs {
                path: path.to_string(),
                region: None,
            },
            None,
            None,
            None,
        )
        .map(|ret| ret.text)
    }

    fn run_with_region(path: &str, region: RegionArg) -> Result<String, ToolExecError> {
        let tool = ReadImage::new();
        tool.execute(
            ReadImageArgs {
                path: path.to_string(),
                region: Some(region),
            },
            None,
            None,
            None,
        )
        .map(|ret| ret.text)
    }

    fn write_png() -> tempfile::NamedTempFile {
        // A tiny 3×2 opaque PNG via the image crate (used by image_prep tests).
        let buf = image::ImageBuffer::from_fn(3, 2, |x, y| {
            // u8 pixel coordinates (3×2 image): the arithmetic never exceeds u8.
            #[expect(clippy::cast_possible_truncation)]
            image::Rgb([(x * 80) as u8, (y * 90) as u8, 40])
        });
        let mut file = tempfile::NamedTempFile::new().unwrap();
        image::DynamicImage::ImageRgb8(buf)
            .write_to(&mut file, image::ImageFormat::Png)
            .unwrap();
        file
    }

    #[test]
    fn reads_image_and_reports_metadata() {
        let file = write_png();
        let out = run(&file.path().display().to_string()).unwrap();
        assert!(out.contains("read image:"), "{out}");
        assert!(out.contains("3x2"), "{out}");
        // Opaque PNG re-encodes to JPEG.
        assert!(out.contains("image/jpeg"), "{out}");
    }

    #[test]
    fn exposes_image_reference_via_hook() {
        let tool = ReadImage::new();
        let file = write_png();
        let args = ReadImageArgs {
            path: file.path().display().to_string(),
            region: None,
        };
        let ret = tool.execute(args, None, None, None).expect("execute");
        let reference = tool.extract_image_ref(&ret).expect("image ref");
        assert_eq!(reference.mime_type, "image/jpeg");
        assert_eq!(reference.width, 3);
        assert_eq!(reference.height, 2);
        assert_eq!(reference.path, file.path().display().to_string());
        // The reference is read off the return value, so it is present on every
        // call (no slot to drain).
        assert!(tool.extract_image_ref(&ret).is_some());
    }

    #[test]
    fn return_string_is_the_text_handle() {
        let tool = ReadImage::new();
        let file = write_png();
        let args = ReadImageArgs {
            path: file.path().display().to_string(),
            region: None,
        };
        let ret = tool.execute(args, None, None, None).expect("execute");
        assert_eq!(ReadImage::return_string(&ret), ret.text);
    }

    #[test]
    fn serializes_to_plain_string() {
        let ret = ReadImageReturn {
            text: "read image: hello".to_string(),
            reference: ImageReference {
                path: "/tmp/x.png".to_string(),
                mime_type: "image/png".to_string(),
                width: 1,
                height: 1,
                data: Vec::new(),
            },
        };
        let json = serde_json::to_string(&ret).unwrap();
        assert_eq!(json, r#""read image: hello""#);
    }

    #[test]
    fn svg_is_rasterized_and_reencoded_to_png() {
        // An SVG source is rasterized to RGBA (alpha → PNG), not rejected.
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"<svg xmlns='http://www.w3.org/2000/svg' width='10' height='20'><rect width='10' height='20' fill='blue'/></svg>")
            .unwrap();
        let out = run(&file.path().display().to_string()).unwrap();
        assert!(out.contains("10x20"), "{out}");
        assert!(out.contains("image/png"), "{out}");
    }

    #[test]
    fn rejects_missing_path() {
        let err = run("  ").unwrap_err();
        assert!(err.to_string().contains("missing required"));
    }

    #[test]
    fn rejects_non_image_file() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"just text, not an image").unwrap();
        let err = run(&file.path().display().to_string()).unwrap_err();
        assert!(err.to_string().contains("failed to read image"), "{err}");
    }

    #[test]
    fn cancelled_read_image_reports_cancellation() {
        // A pre-cancelled call must fail with the cancellation wording, not a
        // generic decode error: the HEIC decode control is pre-cancelled from
        // the context's cooperative flag.
        let (mut ctx, _tx) = crate::tools::admin::tests::test_context();
        ctx.cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(include_bytes!("fixtures/heic-16x16.heic"))
            .unwrap();
        let tool = ReadImage::new();
        let err = tool
            .execute(
                ReadImageArgs {
                    path: file.path().display().to_string(),
                    region: None,
                },
                None,
                None,
                Some(&ctx),
            )
            .unwrap_err();
        assert_eq!(err.0, "image read cancelled");
    }

    #[test]
    fn region_crops_the_image_to_the_requested_fraction() {
        // 3×2 source; left third by width, top half by height → 1×1 px crop.
        let file = write_png();
        let out = run_with_region(
            &file.path().display().to_string(),
            RegionArg {
                x: 0.0,
                y: 0.0,
                width: 1.0 / 3.0,
                height: 0.5,
            },
        )
        .unwrap();
        assert!(out.contains("1x1"), "{out}");
    }

    #[test]
    fn rejects_region_outside_the_unit_square() {
        let file = write_png();
        let err = run_with_region(
            &file.path().display().to_string(),
            RegionArg {
                x: 0.0,
                y: 0.0,
                width: 1.5,
                height: 1.0,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid region"), "{err}");
    }

    #[test]
    fn rejects_non_finite_region() {
        let file = write_png();
        let err = run_with_region(
            &file.path().display().to_string(),
            RegionArg {
                x: 0.0,
                y: 0.0,
                width: f32::NAN,
                height: 1.0,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid region"), "{err}");
    }
}
