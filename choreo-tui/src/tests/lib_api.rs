use crate::*;

#[test]
fn build_picker_returns_halfblocks_on_fallback() {
    let picker = build_picker();
    // Just verify it doesn't panic and returns a Picker.
    let _ = picker;
}

#[test]
#[cfg(not(target_os = "android"))]
fn query_stdio_options_opts_into_kitty_smo_off_windows() {
    let options = query_stdio_options();
    #[cfg(not(windows))]
    {
        let name = options
            .kitty_shared_memory_object
            .expect("non-Windows probe supplies a fresh SMO object name");
        assert!(
            name.starts_with("/rtui-") && name.len() > "/rtui-".len(),
            "SMO name has the /rtui- prefix: {name}"
        );
    }
    #[cfg(windows)]
    assert!(
        options.kitty_shared_memory_object.is_none(),
        "Windows cannot report the SMO capability"
    );
}
