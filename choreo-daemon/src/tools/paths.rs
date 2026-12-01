//! The tool-facing path and size helpers.
//!
//! Every path-taking tool needs the same steps, and each has exactly one
//! implementation here: turning a model-supplied path into a real one
//! ([`expand_tilde`] then [`resolve_path`]), giving the result the label tool
//! output prints ([`display_path_label`], [`symlink_target_label`]), and
//! rendering a byte count for a human ([`human_size`]). [`sha256_hex`] belongs
//! with them as the same kind of shared primitive — the content identity the
//! read/edit tools compare and the wire layer derives a call id from.
//!
//! None of it touches the `Tool` trait or the registry, which the parent module
//! (`super`) owns.

use super::sanitize::sanitize_name;
use humfmt::{BytesOptions, bytes_with};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Expand a leading tilde (`~` or `~/...`) to the user's home directory.
///
/// Handles `~` alone (maps to home dir), `~/path` (prepends home dir),
/// and plain paths (returned unchanged).  Does **not** handle `~user`
/// forms — those are passed through unmodified.
///
/// Home is prepended verbatim rather than joined onto, so a remainder that
/// itself starts with a separator (`~//work`) stays inside the home directory
/// instead of becoming an absolute path that displaces it.
///
/// This is the one expansion the daemon uses — a tool's `path` argument and an
/// MCP server's configured `cwd` resolve the same way.
pub(crate) fn expand_tilde(path: &str) -> String {
    if path == "~" || path.starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            let home_str = home.to_string_lossy();
            if path == "~" {
                home_str.into_owned()
            } else {
                // path starts with "~/" — replace the tilde with the home dir.
                // Index 1 is a char boundary ('~' is ASCII); fallback keeps "~".
                format!("{home_str}{}", path.get(1..).unwrap_or(path))
            }
        } else {
            // No home directory known (unusual on Linux/macOS, but possible
            // in containerised or embedded environments).  Pass through.
            tracing::warn!(
                "expand_tilde: no home directory found, leaving '{}' unchanged",
                path
            );
            path.to_string()
        }
    } else {
        path.to_string()
    }
}

pub(crate) fn resolve_path(
    path: &str,
    working_dir: Option<&std::path::Path>,
) -> std::path::PathBuf {
    // Expand leading tilde so callers can write `~/project` instead of the
    // full absolute path.  Only `~` and `~/...` are expanded; `~user` is
    // passed through unchanged.
    let expanded = expand_tilde(path);
    let p = std::path::Path::new(&expanded);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if let Some(working_dir) = working_dir {
        // Path::join(".") appends a literal `.` component, polluting paths
        // with `/.` separators that confuse glob matchers and walkers.
        if path == "." || path == "./" {
            working_dir.to_path_buf()
        } else {
            working_dir.join(p)
        }
    } else {
        p.to_path_buf()
    }
}

/// Display label for a resolved path: the path relative to `root` when it
/// lives inside it, else the path as written. Shared by the file-read/search
/// tools so a path printed by one (`read_file`'s header, `grep`'s
/// `path:line:content`) is accepted verbatim by another (`edit_file`,
/// `line_count`) — the caller passes its session `working_dir` as `root`.
pub(crate) fn display_path_label(path: &std::path::Path, root: Option<&std::path::Path>) -> String {
    if let Some(root) = root
        && let Ok(rel) = path.strip_prefix(root)
        && !rel.as_os_str().is_empty()
    {
        return rel.to_string_lossy().into_owned();
    }
    path.to_string_lossy().into_owned()
}

pub(crate) fn sha256_hex(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    hex::encode(digest)
}

/// Formatting for byte sizes: binary (IEC) units with a separating space
/// (`"1.5 KiB"`). humfmt trims trailing fractional zeros by default, so
/// `1.0 KiB` renders as `1 KiB` and columns stay compact — exact `u128`
/// integer arithmetic throughout.
const BYTE_OPTIONS: BytesOptions = BytesOptions::new().binary().space(true);

/// Human-readable byte size: `"512 B"`, `"1.5 KiB"`, `"100 MiB"`. Delegates
/// to humfmt's byte formatter (binary units, separating space, trimmed
/// fractional zeros) so the exact integer math lives in a maintained crate.
pub(crate) fn human_size(bytes: u64) -> String {
    bytes_with(bytes, BYTE_OPTIONS).to_string()
}

/// Render a symlink's target for `name -> target` display, appending `/`
/// when the target resolves to a directory so dir-links are visually
/// distinct from file-links. Degrades to `<unreadable target>` instead of
/// failing the whole listing or tool call.
///
/// The returned label is sanitized: a target containing a control character
/// (a newline is legal in POSIX file names) would otherwise split the
/// line-oriented output, defeating the one-line-per-entry invariant that
/// `sanitize_name` enforces for the entry names themselves.
pub(crate) fn symlink_target_label(path: &Path) -> String {
    let target = match std::fs::read_link(path) {
        Ok(target) => target.to_string_lossy().into_owned(),
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "failed to resolve symlink target"
            );
            return "<unreadable target>".to_string();
        }
    };
    // std::fs::metadata follows the link; on failure (e.g. dangling link) we
    // keep the bare target rather than failing the whole listing.
    let label = match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => format!("{target}/"),
        _ => target,
    };
    sanitize_name(&label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_tilde_plain_path_unchanged() {
        assert_eq!(expand_tilde("/absolute/path"), "/absolute/path");
        assert_eq!(expand_tilde("relative/path"), "relative/path");
        assert_eq!(expand_tilde("./dots"), "./dots");
        assert_eq!(expand_tilde(""), "");
    }

    #[test]
    fn expand_tilde_expands_to_home_dir() {
        let expanded = expand_tilde("~");
        let home = dirs::home_dir().expect("home dir should exist in test env");
        assert_eq!(expanded, home.to_string_lossy());
    }

    #[test]
    fn expand_tilde_expands_with_slash() {
        let expanded = expand_tilde("~/choreographr");
        let home = dirs::home_dir().expect("home dir should exist in test env");
        let expected = format!("{}/choreographr", home.to_string_lossy());
        assert_eq!(expanded, expected);
    }

    #[test]
    fn expand_tilde_expands_nested() {
        let expanded = expand_tilde("~/projects/foo/bar");
        let home = dirs::home_dir().expect("home dir should exist in test env");
        let expected = format!("{}/projects/foo/bar", home.to_string_lossy());
        assert_eq!(expanded, expected);
    }

    #[test]
    fn expand_tilde_user_form_left_alone() {
        // ~user is intentionally not expanded.
        assert_eq!(expand_tilde("~other/project"), "~other/project");
        assert_eq!(expand_tilde("~other"), "~other");
    }

    #[test]
    fn expand_tilde_mid_path_left_alone() {
        // A tilde anywhere but the start is an ordinary path character, so both
        // an absolute and a relative path keep it verbatim.
        assert_eq!(expand_tilde("/path/~foo"), "/path/~foo");
        assert_eq!(expand_tilde("rel/~/path"), "rel/~/path");
    }

    #[test]
    fn expand_tilde_keeps_an_absolute_remainder_inside_home() {
        // `~//work` leaves the second `/` in place, so the remainder can never
        // be an absolute path that displaces the home directory: joining it
        // onto home (`home.join("//work")`) would resolve to `/work`, outside
        // home. The expansion prepends home to the remainder verbatim, which is
        // what a shell does.
        let expanded = expand_tilde("~//work");
        let home = dirs::home_dir().expect("home dir should exist in test env");
        assert_eq!(expanded, format!("{}//work", home.to_string_lossy()));
        assert!(
            Path::new(&expanded).starts_with(&home),
            "{expanded} must stay inside {}",
            home.display()
        );
    }

    #[test]
    fn human_size_formats() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1 KiB");
        assert_eq!(human_size(1500), "1.5 KiB");
        assert_eq!(human_size(1024 * 1024), "1 MiB");
        assert_eq!(human_size(5 * 1024 * 1024), "5 MiB");
        assert_eq!(human_size(100 * 1024 * 1024), "100 MiB");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_label_sanitizes_control_chars() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::TempDir::new().expect("temp dir");
        // A symlink whose *target* name contains a literal newline (legal on
        // POSIX) must render escaped so line-oriented output stays intact.
        let target_name = "evil\ntarget.txt";
        std::fs::write(dir.path().join(target_name), "hi").expect("write target");
        symlink(target_name, dir.path().join("link")).expect("symlink");
        let label = symlink_target_label(&dir.path().join("link"));
        assert_eq!(label, "evil\\ntarget.txt");
    }
}
