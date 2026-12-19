//! Compiles the Slint view (`ui/app.slint`) into the generated Rust module that
//! `slint::include_modules!()` in `src/ui.rs` includes.
//!
//! Returning the compile result from `main` prints the diagnostics and exits
//! non-zero on failure without an `unwrap`/`expect` crash surface (the
//! workspace denies those lints in build scripts too).

fn main() -> Result<(), slint_build::CompileError> {
    slint_build::compile("ui/app.slint")
}
