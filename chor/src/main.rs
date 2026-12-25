//! Thin binary entry point for the `chor` terminal UI.
//!
//! All of the TUI's logic lives in the `chor` library crate; this
//! wrapper exists so that `cargo install chor` / `cargo binstall
//! chor` produce a `chor` executable. The real entry point is
//! [`chor::main`].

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
    chor::main()
}
