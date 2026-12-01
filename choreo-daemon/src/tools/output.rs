//! The values a tool call hands back: the framework-level [`ToolOutput`] the
//! request path delivers, the [`ToolOutputFormat`] that decides how a typed
//! return is rendered into it, and the [`PreparedImage`] a vision-producing tool
//! carries on its own return value.
//!
//! Nothing here executes anything. These types are what crosses the
//! tool/dispatch boundary, so the traits that produce them live in `tool` and
//! the collection that dispatches them in `registry`.

use choreo_proto::ImageReference;

/// How a tool's return value is rendered into [`ToolOutput::content`]: `Text`
/// for the human/LLM-facing path (via [`Tool::return_string`](crate::tools::Tool::return_string))
/// and `Json` for Programmatic Tool Calling (the return serialized with
/// `serde_json`).
#[derive(Debug, Clone, Copy)]
pub enum ToolOutputFormat {
    /// Human-readable rendering, produced by
    /// [`Tool::return_string`](crate::tools::Tool::return_string).
    Text,
    /// JSON encoding of the typed return, for Programmatic Tool Calling.
    Json,
}

/// The framework-level outcome of one tool invocation: the content handed back
/// to the model, whether it is an error, the description of what the tool did,
/// and any structured or vision side data.
#[derive(Debug, Clone, Default)]
pub struct ToolOutput {
    /// The result text (or error message) delivered to the model. For a `Text`
    /// tool this is [`Tool::return_string`](crate::tools::Tool::return_string)'s
    /// output; for a `Json` tool it is the serialized return value.
    pub content: String,
    /// Whether this outcome is a failure — set from the tool's `Err` path, a
    /// timeout, or a panic in the tool thread.
    pub is_error: bool,
    /// The human-readable sentence produced by
    /// [`Tool::describe_invocation`](crate::tools::Tool::describe_invocation)
    /// before execution, rendered as the tool result's header. Empty when no
    /// description could be produced.
    pub invocation_description: String,
    /// A vision image reference this tool produced (e.g. `read_image`), fed
    /// back to a vision-capable model on the next request. Carried as a
    /// reference, not bytes — see
    /// [`Tool::extract_image_ref`](crate::tools::Tool::extract_image_ref).
    pub image_ref: Option<ImageReference>,
    /// The tool's structured return value, captured after a successful
    /// execution (`serde_json::to_value(ret)`). `None` for error/timeout
    /// outputs and for returns that fail to serialize.  The request worker
    /// reads this to mirror session-config mutations (e.g. the canonical
    /// path from `set_working_dir`) onto its config copy without
    /// re-executing or re-resolving the tool's logic.
    pub result_json: Option<serde_json::Value>,
}

/// A decoded, validated image ready for the client pipeline: its bytes, MIME
/// type, probed dimensions, and optional alt text.
///
/// Produced by the shared `prepare_image_from_bytes` pipeline (`display_image`,
/// `generate_image`, and `retrieve_webpage` screenshots) and carried on the
/// tool's typed return value, so no shared state is involved.
#[derive(Debug, Clone)]
pub struct PreparedImage {
    pub(crate) mime_type: String,
    pub(crate) data: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) alt: Option<String>,
}

impl PreparedImage {
    /// Public read accessors: integration tests (tests/ are a separate
    /// crate) and clients inspecting a [`ToolOutput`]'s image cannot see the
    /// `pub(crate)` fields, but must be able to assert on the prepared bytes.
    /// Read-only on purpose — construction stays crate-internal so the
    /// prepare pipeline (`prepare_image_from_bytes`) remains the only entry.
    #[must_use]
    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }
    /// The encoded image bytes.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }
    /// The image's `(width, height)` in pixels, probed from the encoded bytes.
    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    /// The caller-supplied alt text, when present and non-empty.
    #[must_use]
    pub fn alt_text(&self) -> Option<&str> {
        self.alt.as_deref()
    }
}
