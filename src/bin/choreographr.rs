//! Thin binary entry point for the `choreographr` daemon.
//!
//! All of the daemon's logic lives in the `choreo-daemon` library crate; this
//! wrapper exists so that `cargo install choreographr` / `cargo binstall
//! choreographr` produce a `choreographr` executable. The real entry point is
//! [`choreo_daemon::main`].

#[cfg(feature = "mimalloc")]
use mimalloc::MiMalloc;

/// Opt-in process-wide allocator: mimalloc's per-thread heaps, selected by the
/// crate's `mimalloc` feature. It is off by default, so default builds and the
/// release binaries use the system allocator and need no C compiler. Declared
/// in the root binaries, not the library crates, so crates.io consumers of the
/// libraries stay allocator-agnostic.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL_ALLOC: MiMalloc = MiMalloc;

fn main() -> anyhow::Result<()> {
    choreo_daemon::main()
}
