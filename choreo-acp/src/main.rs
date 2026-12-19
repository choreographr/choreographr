//! Thin binary entry point for the `choreo-acp` agent-client-protocol bridge.
//!
//! All of the bridge's logic lives in the `choreo-acp` library crate; this
//! wrapper exists so that `cargo install choreo-acp` produces a `choreo-acp`
//! executable. The real entry point is [`choreo_acp::main`], which returns
//! `Result<(), anyhow::Error>` — the same type as `anyhow::Result<()>`.

#[cfg(feature = "mimalloc")]
use mimalloc::MiMalloc;

/// Opt-in process-wide allocator: mimalloc's per-thread heaps, selected by the
/// crate's `mimalloc` feature. It is off by default, so default builds and the
/// release binaries use the system allocator and need no C compiler. Declared
/// in the binary, not the library crate, so crates.io consumers of the library
/// stay allocator-agnostic.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL_ALLOC: MiMalloc = MiMalloc;

fn main() -> anyhow::Result<()> {
    choreo_acp::main()
}
