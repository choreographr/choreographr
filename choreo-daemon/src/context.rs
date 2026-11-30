//! Context and skill discovery for a session working directory.
//!
//! Walks the ambient instruction files a session should see (a config-dir
//! `AGENTS.md`, an optional `~/.claude/CLAUDE.md`, `~/.agents/AGENTS.md`, and
//! the project tree from the git root down to the working directory), bundles
//! them with a content fingerprint so a re-read can be skipped when nothing
//! changed, and discovers Agent Skills with project-local precedence over the
//! global scope. Skills ride the prompt as metadata only (`name` +
//! `description`); a skill's body is read only when the model actually loads it
//! (see [`load_skill_body_from`]), so the listed context stays small. The
//! request builder renders the assembled context and the base system prompt
//! into the messages it sends.

use crate::tools::ToolGroup;
use choreo_proto::ContextConfig;
use itertools::Itertools;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// One discovered context file, with the metadata the fingerprint and the
/// assembled prompt need.
#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    /// Absolute path the file was read from; also the sort key the fingerprint
    /// is computed over, so discovery order cannot perturb it.
    pub path: PathBuf,
    /// Modification time at discovery. The fingerprint hashes this (not the
    /// content), so a bare `touch` alone invalidates a stale bundle.
    pub mtime: SystemTime,
    /// Trimmed file contents. Never empty: an empty file is skipped at load
    /// time rather than yielding a contentless entry.
    pub content: String,
}

/// The context discovered for one working directory, plus a fingerprint the
/// daemon compares across requests to decide whether a re-read is needed.
pub struct ContextBundle {
    /// Discovered files in injection order: global files first, then the
    /// project tree from the outermost ancestor down to the working directory.
    pub files: Vec<DiscoveredFile>,
    /// Cheap change-detection key over the file set (see
    /// [`compute_fingerprint`]); an unchanged value means an unchanged context.
    pub fingerprint: u64,
}

/// The `SKILL.md` YAML frontmatter every skill must carry: `name` is the
/// identity discovery dedups and [`load_skill_body_from`] resolves by, and
/// `description` is what the base prompt lists.
#[derive(Debug, Clone, Deserialize)]
struct SkillFrontmatter {
    name: String,
    description: String,
}

/// Metadata for one discovered skill, parsed from its `SKILL.md` YAML
/// frontmatter. The name is the identity [`load_skill_body_from`] resolves by
/// and the key discovery dedups on (a project skill shadows a same-named
/// global one).
#[derive(Debug, Clone)]
pub struct SkillMeta {
    /// The skill's frontmatter `name`.
    pub name: String,
    /// The skill's frontmatter `description`, listed in the base prompt.
    pub description: String,
    /// Path to the skill's `SKILL.md`; read lazily for the body only when the
    /// skill is actually loaded.
    pub path: PathBuf,
}

/// A skill whose body has been loaded into the session, re-injected into the
/// system prompt on every subsequent turn so its instructions stay visible
/// after the tool result scrolls out of the context window.
#[derive(Debug, Clone)]
pub struct LoadedSkill {
    /// The skill's name (the `name` on its wrapping `<skill>` tag).
    pub name: String,
    /// The skill body, with its YAML frontmatter stripped.
    pub body: String,
}

/// Discover context files for a working directory and bundle them with a
/// content fingerprint.
///
/// # Errors
///
/// Returns Err if reading any context file or directory walk fails with an
/// I/O error other than a missing file (missing files are skipped).
pub fn discover_context(working_dir: &Path, config: &ContextConfig) -> io::Result<ContextBundle> {
    let mut files = Vec::new();
    load_global_files(&mut files, config);
    load_project_files(working_dir, &mut files, config);
    let fingerprint = compute_fingerprint(&files);
    Ok(ContextBundle { files, fingerprint })
}

// Global files load in a fixed precedence order — the config-dir `AGENTS.md`,
// then the optional `~/.claude/CLAUDE.md`, then the shared `~/.agents` scope —
// each contributing only when it exists and is non-empty. Neither loader can
// fail (file loads degrade to skips), so they return () rather than a
// transparent Ok(()) a caller would have to `?`.
fn load_global_files(files: &mut Vec<DiscoveredFile>, config: &ContextConfig) {
    if let Ok(config_dir) = choreo_shared::paths::config_dir() {
        let path = config_dir.join("AGENTS.md");
        if let Some(df) = try_load_file(&path) {
            files.push(df);
        }
    }

    if !config.disable_claude_code_prompt
        && let Some(home) = dirs::home_dir()
    {
        let path = home.join(".claude").join("CLAUDE.md");
        if let Some(df) = try_load_file(&path) {
            files.push(df);
        }
    }

    if let Some(home) = dirs::home_dir() {
        let path = home.join(".agents").join("AGENTS.md");
        if let Some(df) = try_load_file(&path) {
            files.push(df);
        }
    }
}

/// Walk from the working directory up to the repository root (or the filesystem
/// root when there is no `.git`), taking at most one context file per directory
/// — the first name in `config.context_file_names` that exists there. Files are
/// pushed innermost-first during the walk, so the reverse before appending
/// renders the outermost ancestor first and the working directory last, letting
/// the nearest instructions override the more distant ones.
fn load_project_files(working_dir: &Path, files: &mut Vec<DiscoveredFile>, config: &ContextConfig) {
    let git_root = find_git_root(working_dir);
    let boundary = git_root.as_deref().unwrap_or_else(|| Path::new("/"));

    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut current = Some(working_dir.to_path_buf());

    while let Some(dir) = current {
        for name in &config.context_file_names {
            let path = dir.join(name);
            if let Some(df) = try_load_file(&path)
                && seen.insert(df.path.clone())
            {
                found.push(df);
                break;
            }
        }

        if dir == boundary {
            break;
        }
        current = dir.parent().map(std::path::Path::to_path_buf);
    }

    found.reverse();
    files.append(&mut found);
}

pub(crate) fn find_git_root(working_dir: &Path) -> Option<PathBuf> {
    let mut current = Some(working_dir.to_path_buf());
    while let Some(ref dir) = current {
        let git_path = dir.join(".git");
        if git_path.exists() {
            return Some(dir.clone());
        }
        let parent = dir.parent().map(std::path::Path::to_path_buf);
        if parent == current {
            break;
        }
        current = parent;
    }
    None
}

fn try_load_file(path: &Path) -> Option<DiscoveredFile> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return None;
    }
    let mtime = metadata.modified().ok()?;
    let content = fs::read_to_string(path).ok()?;
    let content = content.trim().to_string();
    if content.is_empty() {
        return None;
    }
    Some(DiscoveredFile {
        path: path.to_path_buf(),
        mtime,
        content,
    })
}

/// Fold a file set into a cheap change-detection key.
///
/// Hashes each path with its modification time (not its content), sorted by
/// path so discovery order cannot perturb the result; only the first 8 bytes
/// of the SHA-256 digest are kept as the `u64`. [`recheck_context`] compares
/// this value across requests to decide whether the bundle must be rebuilt.
#[must_use]
pub fn compute_fingerprint(files: &[DiscoveredFile]) -> u64 {
    let mut hasher = Sha256::new();
    let mut entries: Vec<(&Path, SystemTime)> =
        files.iter().map(|f| (f.path.as_path(), f.mtime)).collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    for (path, mtime) in &entries {
        hasher.update(path.as_os_str().as_encoded_bytes());
        if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
            hasher.update(dur.as_secs().to_le_bytes());
            hasher.update(dur.subsec_nanos().to_le_bytes());
        }
    }

    let hash = hasher.finalize();
    // Fixed-size 32-byte sha256 digest; the range is always in bounds so the
    // fallback is unreachable.
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(hash.get(..8).unwrap_or(&[0u8; 8]));
    u64::from_le_bytes(bytes)
}

/// Render the bundle's files into the `<agent_instructions>` format injected
/// into the system prompt. Returns an empty string for an empty bundle, so a
/// caller can concatenate it unconditionally.
#[must_use]
pub fn assemble_context(bundle: &ContextBundle) -> String {
    if bundle.files.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    for file in &bundle.files {
        let path_display = file.path.display();
        let _ = write!(
            out,
            "<agent_instructions path=\"{path_display}\">\n{}\n</agent_instructions>\n",
            file.content
        );
    }
    out
}

/// Build the stable base system prompt from the user's `system.md` (or the
/// compiled-in default), then append the tool-group listing and any available
/// or already-loaded skills. Pure string assembly — the caller decides when to
/// rebuild it.
pub fn build_base_prompt(
    skills: &[SkillMeta],
    groups: &[ToolGroup],
    loaded_skills: &[LoadedSkill],
) -> String {
    let user_prompt = load_user_system_prompt();
    let mut base = user_prompt.unwrap_or_else(default_system_prompt);

    // Tool group listing (always shown)
    base.push_str("\n\n## Tool groups\n");
    base.push_str("Tools are organized into groups. Only **core**, **git**, and **shell** are active by default. Use the `load_tools` tool to activate additional groups and `unload_tools` to deactivate them.\n\n");
    for g in groups {
        let _ = writeln!(base, "- **{}**: {}", g.name, g.description);
    }

    if !skills.is_empty() {
        base.push_str("\n## Available skills\n");
        base.push_str("Use the `load_skill` tool to load a skill's full instructions when a task matches its description:\n\n");
        for skill in skills {
            let _ = writeln!(base, "- **{}**: {}", skill.name, skill.description);
        }
    }

    if !loaded_skills.is_empty() {
        base.push_str(
            "\n## Loaded skills\nThe following skills have been loaded and are active:\n\n",
        );
        for ls in loaded_skills {
            let _ = write!(
                base,
                "<skill name=\"{name}\">\n{body}\n</skill>\n\n",
                name = ls.name,
                body = ls.body
            );
        }
    }
    base
}

/// Read the user's `system.md` override from the config dir
/// (`~/.config/choreographr/system.md`), or `None` when it is absent or empty
/// so the caller falls back to [`default_system_prompt`].
fn load_user_system_prompt() -> Option<String> {
    let path = choreo_shared::paths::config_dir().ok()?.join("system.md");
    let content = fs::read_to_string(&path).ok()?;
    let content = content.trim().to_string();
    if content.is_empty() {
        None
    } else {
        Some(content)
    }
}

/// The compiled-in fallback base prompt (`choreo-daemon/system.md`), embedded
/// so a session always has a non-empty base even without a user override.
fn default_system_prompt() -> String {
    include_str!("../system.md").to_string()
}

/// The two filesystem scopes skill discovery reads. Named (rather than two
/// positional `Option<&Path>`s) so `global_home` and `working_dir` cannot be
/// swapped by mistake — they are both optional paths of the same type.
#[derive(Debug, Clone, Copy, Default)]
pub struct SkillScopes<'a> {
    /// Base of the always-on global scope: `<global_home>/.agents/skills`.
    pub global_home: Option<&'a Path>,
    /// Session working directory scoping the project-local walk (most-local wins).
    pub working_dir: Option<&'a Path>,
}

/// Discover skills from the global scope and an optional project scope.
///
/// `scopes.global_home` is the base of the always-on global scope —
/// `<global_home>/.agents/skills` is scanned unconditionally. Production
/// passes `dirs::home_dir()` (see [`discover_skills_ambient`]); it is a
/// parameter so tests can inject a temp directory instead of reading the
/// developer's real home, which makes global discovery deterministic.
///
/// `scopes.working_dir` scopes the project-local walk; when `None` only the
/// global scope is read (a dir-less session still gets global skills).
///
/// Precedence: the PROJECT walk is scanned first and the global scope LAST, so
/// a project-local skill **shadows** a same-named global skill (dedup is by
/// frontmatter `name`, the identity `load_skill` resolves by). Within the
/// project walk the most-local directory is scanned first, so a skill beats a
/// same-named one higher up the tree.
#[must_use]
pub fn discover_skills(scopes: SkillScopes<'_>) -> Vec<SkillMeta> {
    let mut skills = Vec::new();
    // Dedup by frontmatter name: the first occurrence wins. Because the
    // project walk below runs before the global scope, this gives project
    // skills precedence over global ones of the same name.
    let mut seen_names = HashSet::new();

    // Project-local skills first (most-local wins), scoped up to the git-root
    // (or filesystem) boundary. Needs a working directory; a dir-less session
    // simply has no project scope.
    if let Some(working_dir) = scopes.working_dir {
        let git_root = find_git_root(working_dir);
        let boundary = git_root.as_deref().unwrap_or_else(|| Path::new("/"));
        let mut current = Some(working_dir.to_path_buf());
        while let Some(dir) = current {
            scan_skills_dir(
                &dir.join(".agents").join("skills"),
                &mut skills,
                &mut seen_names,
            );
            if dir == boundary {
                break;
            }
            current = dir.parent().map(Path::to_path_buf);
        }
    }

    // Global scope LAST: the lowest-precedence fallback, so a global skill only
    // lands here when no project skill shares its name. Independent of the
    // working directory, so a dir-less session still discovers global skills.
    if let Some(global_home) = scopes.global_home {
        scan_skills_dir(
            &global_home.join(".agents").join("skills"),
            &mut skills,
            &mut seen_names,
        );
    }

    skills
}

/// [`discover_skills`] with the real home directory (`dirs::home_dir()`) as the
/// global scope. Production call sites use this; tests call [`discover_skills`]
/// directly to inject a temp home so global discovery is deterministic.
#[must_use]
pub fn discover_skills_ambient(working_dir: Option<&Path>) -> Vec<SkillMeta> {
    discover_skills(SkillScopes {
        global_home: dirs::home_dir().as_deref(),
        working_dir,
    })
}

fn scan_skills_dir(dir: &Path, skills: &mut Vec<SkillMeta>, seen_names: &mut HashSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    // Collect the candidate skill directories and sort them by path before
    // parsing: `fs::read_dir` iteration order is unspecified, so two skill
    // dirs within the SAME scope declaring the same frontmatter `name` would
    // otherwise have an arbitrary winner. Sorting makes the within-scope
    // shadowing deterministic (the lexicographically-first path wins).
    let dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|path| path.is_dir())
        .sorted()
        .collect();

    for path in dirs {
        let skill_md = path.join("SKILL.md");
        // Dedup on the frontmatter name: a project skill shadows a same-named
        // global skill because the project walk runs first.
        if let Some(meta) = parse_skill_metadata(&skill_md)
            && seen_names.insert(meta.name.clone())
        {
            skills.push(meta);
        }
    }
}

fn parse_skill_metadata(path: &Path) -> Option<SkillMeta> {
    let content = fs::read_to_string(path).ok()?;
    let frontmatter = extract_yaml_frontmatter(&content)?;
    let fm: SkillFrontmatter = yaml_serde::from_str(&frontmatter).ok()?;
    Some(SkillMeta {
        name: fm.name,
        description: fm.description,
        path: path.to_path_buf(),
    })
}

fn extract_yaml_frontmatter(content: &str) -> Option<String> {
    let content = content.trim_start();
    if !content.starts_with("---") {
        return None;
    }
    // One optional newline after the `---` fence is consumed; `trim_prefix`
    // returns the input unchanged on a miss, and the `starts_with` guard above
    // already established the fence is present.
    let rest = content.trim_prefix("---").trim_prefix('\n');
    let end = rest.find("\n---")?;
    // `end` comes from `find`, so it is a char boundary; fallback preserves behavior.
    Some(rest.get(..end).unwrap_or("").trim().to_string())
}

/// Read a skill's body from an already-resolved [`SkillMeta`] list.
///
/// Callers that hold a discovered/cached skill set — notably
/// `persist_loaded_skill` reusing `SessionState::discovered_skills` — use this
/// to avoid re-walking the filesystem.
#[must_use]
pub fn load_skill_body_from(skills: &[SkillMeta], name: &str) -> Option<String> {
    let meta = skills.iter().find(|s| s.name == name)?;
    let content = fs::read_to_string(&meta.path).ok()?;
    extract_skill_body(&content)
}

/// Discover then read a skill's body. Convenience for callers without a cached
/// skill set (the `load_skill` tool); the persistence path uses
/// [`load_skill_body_from`] with the session's cached skills instead.
#[must_use]
pub fn load_skill_body(name: &str, working_dir: Option<&Path>) -> Option<String> {
    let skills = discover_skills_ambient(working_dir);
    load_skill_body_from(&skills, name)
}

fn extract_skill_body(content: &str) -> Option<String> {
    let content = content.trim_start();
    if !content.starts_with("---") {
        return None;
    }
    // One optional newline after the `---` fence is consumed; `trim_prefix`
    // returns the input unchanged on a miss, and the `starts_with` guard above
    // already established the fence is present.
    let rest = content.trim_prefix("---").trim_prefix('\n');
    let end = rest.find("\n---")?;
    // `end` comes from `find`, so `end + 4` is a char boundary; fallback preserves behavior.
    let body = rest.get(end + 4..).unwrap_or("").trim().to_string();
    if body.is_empty() { None } else { Some(body) }
}

/// Re-discover context files and compare against the previous fingerprint.
///
/// # Errors
///
/// Returns Err under the same conditions as [`discover_context`] (I/O
/// failure while loading context files).
pub fn recheck_context(
    working_dir: &Path,
    config: &ContextConfig,
    old_fingerprint: u64,
) -> io::Result<Option<ContextBundle>> {
    let bundle = discover_context(working_dir, config)?;
    if bundle.fingerprint == old_fingerprint {
        Ok(None)
    } else {
        Ok(Some(bundle))
    }
}

/// Build a hint block from the `AGENTS.md`/`CLAUDE.md` files found in the
/// target path's ancestor directories, up to but excluding the session working
/// directory.
///
/// Called when a file-touching tool runs, so a nested instruction file is
/// surfaced even though only the top-level context was assembled at request
/// start. The returned text does NOT join the tool result: the caller queues it
/// in `pending_hints`, and the next loop iteration's `build_system_content`
/// renders it under `## New context from project subdirectories`. `known_paths`
/// lists files already surfaced, so each hint is delivered once; the returned
/// paths are the newly-added ones for the caller to fold into that list. Paths
/// are kept raw (not canonicalized) so they round-trip consistently through that
/// tracking, while the containment check itself compares in canonical space so
/// a `/var` symlink cannot wrongly end the walk. Returns `None` when no new
/// hints are found.
#[must_use]
pub fn subdirectory_hints(
    tool_name: &str,
    arguments_json: &str,
    working_dir: Option<&Path>,
    known_paths: &[PathBuf],
) -> Option<(String, Vec<PathBuf>)> {
    let target_path = extract_tool_path(tool_name, arguments_json)?;
    // Resolve the tool's target path against the session working directory.
    // No in-process confinement check here — confinement is meant to be an
    // OS-level sandbox (Landlock / Seatbelt), which is not in force yet (see
    // README → Future Functionality → Sandboxing); resolution simply determines
    // where the hint walk should start.
    let resolved = crate::tools::resolve_path(&target_path, working_dir);
    let parent = resolved.parent()?;
    let working_dir_canonical =
        working_dir.map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
    let working_dir_canonical = working_dir_canonical
        .canonicalize()
        .unwrap_or_else(|_| working_dir_canonical.clone());

    let mut hints = Vec::new();
    let mut new_paths = Vec::new();
    let mut current = Some(parent.to_path_buf());
    while let Some(dir) = current {
        // Perform the containment check in canonical space: the tool's
        // resolved path may carry a raw `/var` prefix while the working dir is
        // symlink-resolved, and on macOS `/var` → `/private/var`. Comparing
        // raw paths here would wrongly break out of the loop before reaching
        // any hints. We canonicalize only for the comparison — the returned
        // paths stay raw so they round-trip consistently through the caller's
        // `known_hint_paths` tracking.
        let dir_canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if !dir_canonical.starts_with(&working_dir_canonical)
            || dir_canonical == working_dir_canonical
        {
            break;
        }

        for name in &["AGENTS.md", "CLAUDE.md"] {
            let path = dir.join(name);
            if known_paths.iter().any(|kp| kp == &path) {
                continue;
            }
            if let Some(content) = read_hint_file(&path) {
                hints.push((path.clone(), content));
                new_paths.push(path);
                break;
            }
        }

        current = dir.parent().map(std::path::Path::to_path_buf);
    }

    if hints.is_empty() {
        return None;
    }

    let mut out = String::from("Context from subdirectory:\n\n");
    for (path, content) in hints.iter().rev() {
        let _ = write!(
            out,
            "<agent_instructions path=\"{}\">\n{}\n</agent_instructions>\n",
            path.display(),
            content
        );
    }
    Some((out, new_paths))
}

fn extract_tool_path(tool_name: &str, arguments_json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(arguments_json).ok()?;
    match tool_name {
        "read_file" | "write_file" | "edit_file" => v
            .get("path")?
            .as_str()
            .map(std::string::ToString::to_string),
        "list_files" => v
            .get("path")
            .or_else(|| v.get("directory"))
            .and_then(|p| p.as_str())
            .map(std::string::ToString::to_string),
        "grep" => v
            .get("path")
            .and_then(|p| p.as_str())
            .map(std::string::ToString::to_string),
        "find" => v
            .get("path")
            .and_then(|p| p.as_str())
            .map(std::string::ToString::to_string),
        _ => None,
    }
}

fn read_hint_file(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    let content = content.trim().to_string();
    if content.is_empty() {
        None
    } else {
        Some(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_file(dir: &Path, name: &str, content: &str) {
        let path = dir.join(name);
        fs::create_dir_all(dir).unwrap();
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
    }

    #[test]
    fn test_extract_yaml_frontmatter() {
        let content = "---\nname: test-skill\ndescription: A test skill\n---\n\n# Body";
        let fm = extract_yaml_frontmatter(content).unwrap();
        assert!(fm.contains("name: test-skill"));
        assert!(fm.contains("description: A test skill"));
    }

    #[test]
    fn test_extract_skill_body() {
        let content =
            "---\nname: test\ndescription: desc\n---\n\nThis is the body.\nMultiple lines.";
        let body = extract_skill_body(content).unwrap();
        assert_eq!(body, "This is the body.\nMultiple lines.");
    }

    #[test]
    fn test_extract_tool_path() {
        let path = extract_tool_path("read_file", r#"{"path": "src/main.rs"}"#).unwrap();
        assert_eq!(path, "src/main.rs");

        let path = extract_tool_path("list_files", r#"{"directory": "/tmp"}"#).unwrap();
        assert_eq!(path, "/tmp");

        assert!(extract_tool_path("git_status", r"{}").is_none());
    }

    #[test]
    fn test_fingerprint_deterministic() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "AGENTS.md", "Test content");

        let bundle1 = discover_context(tmp.path(), &ContextConfig::default()).unwrap();
        let bundle2 = discover_context(tmp.path(), &ContextConfig::default()).unwrap();

        assert_eq!(bundle1.fingerprint, bundle2.fingerprint);
    }

    #[test]
    fn test_discover_context_from_tempdir() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "AGENTS.md", "Project rules");

        let bundle = discover_context(tmp.path(), &ContextConfig::default()).unwrap();
        assert!(!bundle.files.is_empty());
        assert!(
            bundle
                .files
                .iter()
                .any(|f| f.content.contains("Project rules"))
        );
    }

    #[test]
    fn test_recheck_unchanged() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "AGENTS.md", "unchanging");

        let config = ContextConfig::default();
        let bundle = discover_context(tmp.path(), &config).unwrap();
        let result = recheck_context(tmp.path(), &config, bundle.fingerprint).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_recheck_changed() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "AGENTS.md", "version 1");

        // Pin the mtime into the past so the rewrite below is guaranteed to
        // move it: `recheck_context` compares mtimes, and a same-second
        // rewrite is not a reliable change.
        std::fs::File::open(tmp.path().join("AGENTS.md"))
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();

        let config = ContextConfig::default();
        let bundle = discover_context(tmp.path(), &config).unwrap();
        let fp = bundle.fingerprint;

        write_file(tmp.path(), "AGENTS.md", "version 2");

        let result = recheck_context(tmp.path(), &config, fp).unwrap();
        assert!(result.is_some());
        assert_ne!(result.unwrap().fingerprint, fp);
    }

    #[test]
    fn test_assemble_context_format() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "AGENTS.md", "test content");

        let bundle = discover_context(tmp.path(), &ContextConfig::default()).unwrap();
        let assembled = assemble_context(&bundle);

        assert!(assembled.contains("<agent_instructions"));
        assert!(assembled.contains("test content"));
        assert!(assembled.contains("</agent_instructions>"));
    }

    #[test]
    fn test_subdirectory_hints() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("subdir");
        fs::create_dir_all(&sub).unwrap();
        write_file(&sub, "AGENTS.md", "subdir hints");
        write_file(&sub, "file.txt", "hello");

        let file_path = sub.join("file.txt");
        let args = serde_json::json!({"path": file_path.to_str().unwrap()}).to_string();
        let hints = subdirectory_hints("read_file", &args, Some(tmp.path()), &[]);

        assert!(hints.is_some());
        let (hint_text, new_paths) = hints.unwrap();
        assert!(hint_text.contains("subdir hints"));
        assert!(new_paths.contains(&sub.join("AGENTS.md")));
    }

    #[test]
    fn test_subdirectory_hints_skips_known() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("subdir");
        fs::create_dir_all(&sub).unwrap();
        let agents_path = sub.join("AGENTS.md");
        write_file(&sub, "AGENTS.md", "already known");
        write_file(&sub, "file.txt", "hello");

        let file_path = sub.join("file.txt");
        let args = serde_json::json!({"path": file_path.to_str().unwrap()}).to_string();
        let hints = subdirectory_hints("read_file", &args, Some(tmp.path()), &[agents_path]);
        assert!(hints.is_none());
    }

    #[test]
    fn test_subdirectory_hints_tracks_multiple_new_paths() {
        let tmp = TempDir::new().unwrap();
        let sub0 = tmp.path().join("sub0");
        let sub1 = sub0.join("sub1");
        fs::create_dir_all(&sub1).unwrap();
        write_file(&sub0, "AGENTS.md", "outer hints");
        write_file(&sub1, "AGENTS.md", "inner hints");
        write_file(&sub1, "file.txt", "hello");

        let file_path = sub1.join("file.txt");
        let args = serde_json::json!({"path": file_path.to_str().unwrap()}).to_string();
        let hints = subdirectory_hints("read_file", &args, Some(tmp.path()), &[]);

        assert!(hints.is_some());
        let (hint_text, new_paths) = hints.unwrap();
        assert!(hint_text.contains("outer hints"));
        assert!(hint_text.contains("inner hints"));
        assert_eq!(new_paths.len(), 2);
    }

    #[test]
    fn test_skill_discovery() {
        let tmp = TempDir::new().unwrap();
        let skills_dir = tmp.path().join(".agents").join("skills").join("test-skill");
        fs::create_dir_all(&skills_dir).unwrap();
        write_file(
            &skills_dir,
            "SKILL.md",
            "---\nname: test-skill\ndescription: A test skill for testing\n---\n\n# Instructions",
        );

        let skills = discover_skills(SkillScopes {
            global_home: None,
            working_dir: Some(tmp.path()),
        });
        assert!(skills.iter().any(|s| s.name == "test-skill"));
        assert!(
            skills
                .iter()
                .any(|s| s.description == "A test skill for testing")
        );
    }

    #[test]
    fn discover_skills_global_only_without_working_dir() {
        // A dir-less session has no project scope but still discovers the
        // global scope. Injecting a temp home makes this deterministic — no
        // dependence on the developer's ambient ~/.agents/skills.
        let home = TempDir::new().unwrap();
        let skill_dir = home
            .path()
            .join(".agents")
            .join("skills")
            .join("global-skill");
        write_file(
            &skill_dir,
            "SKILL.md",
            "---\nname: global-skill\ndescription: A global skill\n---\n\n# Body",
        );

        let skills = discover_skills(SkillScopes {
            global_home: Some(home.path()),
            working_dir: None,
        });
        assert!(
            skills.iter().any(|s| s.name == "global-skill"),
            "a dir-less session must still discover global skills"
        );
    }

    #[test]
    fn discover_skills_project_shadows_global_same_name() {
        // A project-local skill must win over a same-named global skill AND the
        // duplicate must be deduped (one entry, not two).
        let home = TempDir::new().unwrap();
        let global_dir = home.path().join(".agents").join("skills").join("shared");
        write_file(
            &global_dir,
            "SKILL.md",
            "---\nname: shared\ndescription: global description\n---\n\n# global body",
        );

        let project = TempDir::new().unwrap();
        let project_dir = project.path().join(".agents").join("skills").join("shared");
        write_file(
            &project_dir,
            "SKILL.md",
            "---\nname: shared\ndescription: project description\n---\n\n# project body",
        );

        let skills = discover_skills(SkillScopes {
            global_home: Some(home.path()),
            working_dir: Some(project.path()),
        });
        let shared: Vec<_> = skills.iter().filter(|s| s.name == "shared").collect();
        assert_eq!(shared.len(), 1, "same-named skills must be deduped by name");
        assert_eq!(
            shared[0].description, "project description",
            "the project-local skill must shadow the global one"
        );
        assert!(shared[0].path.starts_with(project.path()));
    }

    #[test]
    fn test_build_base_prompt_includes_skills() {
        let skills = vec![SkillMeta {
            name: "test-skill".to_string(),
            description: "A test skill".to_string(),
            path: PathBuf::from("/fake/SKILL.md"),
        }];

        let prompt = build_base_prompt(&skills, &[], &[]);
        assert!(prompt.contains("test-skill"));
        assert!(prompt.contains("A test skill"));
        assert!(prompt.contains("load_skill"));
    }

    #[test]
    fn test_build_base_prompt_includes_loaded_skills() {
        let loaded = vec![LoadedSkill {
            name: "loaded-skill".to_string(),
            body: "Loaded skill body content.".to_string(),
        }];

        let prompt = build_base_prompt(&[], &[], &loaded);
        assert!(prompt.contains("Loaded skills"));
        assert!(prompt.contains("loaded-skill"));
        assert!(prompt.contains("Loaded skill body content."));
        assert!(prompt.contains("<skill name=\"loaded-skill\">"));
    }

    #[test]
    fn test_load_skill_body() {
        let tmp = TempDir::new().unwrap();
        let skills_dir = tmp.path().join(".agents").join("skills").join("test-skill");
        fs::create_dir_all(&skills_dir).unwrap();
        write_file(
            &skills_dir,
            "SKILL.md",
            "---\nname: test-skill\ndescription: A test skill\n---\n\nThis is the skill body content.",
        );

        let body = load_skill_body("test-skill", Some(tmp.path())).unwrap();
        assert!(body.contains("skill body content"));
    }

    #[test]
    fn load_skill_body_from_reads_a_resolved_meta() {
        // The cached-skill path used by `persist_loaded_skill`: resolve once,
        // then read the body without re-walking the filesystem.
        let tmp = TempDir::new().unwrap();
        let skills_dir = tmp.path().join(".agents").join("skills").join("test-skill");
        write_file(
            &skills_dir,
            "SKILL.md",
            "---\nname: test-skill\ndescription: A test skill\n---\n\nThis is the skill body content.",
        );

        let skills = discover_skills(SkillScopes {
            global_home: None,
            working_dir: Some(tmp.path()),
        });
        let body = load_skill_body_from(&skills, "test-skill").unwrap();
        assert!(body.contains("skill body content"));
        assert!(load_skill_body_from(&skills, "absent").is_none());
    }
}
