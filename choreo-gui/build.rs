//! Compiles the Slint view (`ui/app.slint`) into the generated Rust module that
//! `slint::include_modules!()` in `src/ui.rs` includes.
//!
//! The widget style is chosen per target so each platform gets its own native
//! idiom: Cupertino on macOS/iOS, Material on Android, Fluent on Windows and
//! Linux. The bare style names are used (not the `-light`/`-dark` variants) so
//! the style keeps following the OS dark/light setting; the custom chrome in
//! `app.slint` reads the `Palette` global for the same reason.
//!
//! Returning the compile result from `main` prints the diagnostics and exits
//! non-zero on failure without an `unwrap`/`expect` crash surface (the
//! workspace denies those lints in build scripts too).

use slint_build::CompilerConfiguration;

fn main() -> Result<(), slint_build::CompileError> {
    // `CARGO_CFG_TARGET_OS` is set for build scripts, so the style follows the
    // crate's TARGET (the Android/iOS builds cross-compile) rather than the
    // host's. The fallback covers desktop and any other Unix: Fluent.
    let style = match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos" | "ios") => "cupertino",
        Ok("android") => "material",
        _ => "fluent",
    };
    let config = CompilerConfiguration::new().with_style(style.to_string());
    slint_build::compile_with_config("ui/app.slint", config)
}
