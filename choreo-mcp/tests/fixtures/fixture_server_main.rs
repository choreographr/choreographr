//! Crate root of the `mcp-fixture-server` test fixture binary.
//!
//! The scripted MCP stdio server itself lives in `fixture_server.rs`
//! (`include!`d below), not here: `choreo-daemon`'s own fixture binary must
//! compile the identical server, and `CARGO_BIN_EXE_<name>` is only set for the
//! package that owns a binary, so both packages `include!` one shared source
//! instead of linking a shared crate. That makes the shared file a source
//! fragment rather than a crate root — a crate root is where a `//!` header can
//! live, and one inside an `include!` is not an inner attribute position — so
//! each package gets this thin wrapper to document its own binary.
include!("fixture_server.rs");
