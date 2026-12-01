//! The Git tool group.
//!
//! Apart from `git_push`, every tool here is an in-process `gix` call: it opens
//! the repository, reads or writes the index, and formats the result — no child
//! process, so the dispatcher's generic budget is all the bound it needs.
//! `git_push` is the one invocation that has to be the real `git` binary (it
//! talks to a remote, and the transport is not something `gix` gives us), so it
//! is also the one that runs through [`run_git_command`]: the shared spawn
//! primitive, a ten-minute [`GIT_TIMEOUT`], and the call's cancel signal.

use gix::{
    ObjectId,
    bstr::BString,
    prelude::ObjectIdExt,
    progress::Discard,
    status::{Item as StatusItem, UntrackedFiles},
    worktree::IndexPersistedOrInMemory,
};
use std::{
    fmt::Write as _,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use super::ToolError;
use super::cancel::CancelSignal;
use super::child::{KillPolicy, OutputMode, SpawnSpec, Stop, clamp_to_remaining, run_child};
use super::context::ToolContext;
use super::shell_util::RecordFraming;
use zlob::{ZlobFlags, ZlobPattern};

mod commit;
mod diff;
mod log;
mod push;
mod show;
mod stage;
mod status;

pub(crate) use commit::GitCommit;
pub use commit::{GitCommitArgs, execute_git_commit_tool};
pub(crate) use diff::{GitDiff, append_fenced_diff};
pub use diff::{GitDiffArgs, execute_git_diff_tool};
pub(crate) use log::GitLog;
pub use log::{GitLogArgs, execute_git_log_tool};
pub(crate) use push::GitPush;
pub use push::{GitPushArgs, execute_git_push_tool};
pub(crate) use show::GitShow;
pub use show::{GitShowArgs, execute_git_show_tool};
pub(crate) use stage::GitAdd;
pub use stage::{GitAddArgs, execute_git_add_tool};
pub(crate) use status::GitStatus;
pub use status::{GitRepoArgs, execute_git_status_tool};

pub(crate) fn open_repo(
    repo_path: Option<&str>,
    working_dir: Option<&std::path::Path>,
) -> Result<gix::Repository, ToolError> {
    let path = repo_path.unwrap_or(".").trim();
    let path = if path.is_empty() { "." } else { path };
    let resolved = super::resolve_path(path, working_dir);
    gix::discover(&resolved).map_err(|error| {
        ToolError::Other(format!(
            "failed to open git repository from {}: {error}",
            resolved.display()
        ))
    })
}

pub(crate) fn repo_work_dir(repo: &gix::Repository) -> &Path {
    repo.workdir().unwrap_or_else(|| repo.git_dir())
}

pub(crate) fn repo_work_dir_display(repo: &gix::Repository) -> String {
    repo_work_dir(repo).display().to_string()
}

pub(crate) fn describe_head(repo: &gix::Repository) -> Result<String, ToolError> {
    if let Some(name) = repo.head_name().map_err(io::Error::other)? {
        return Ok(name.shorten().to_string());
    }
    match repo.head_id() {
        Ok(id) => Ok(format!("detached at {}", shorten_id(repo, id.detach())?)),
        Err(_) => Ok("unborn HEAD".to_string()),
    }
}

pub(crate) fn shorten_id(repo: &gix::Repository, id: ObjectId) -> Result<String, ToolError> {
    Ok(id
        .attach(repo)
        .shorten()
        .map_err(io::Error::other)?
        .to_string())
}

pub(crate) fn path_from_bytes(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

pub(crate) fn sort_and_dedup(lines: &mut Vec<String>) {
    lines.sort();
    lines.dedup();
}

pub(crate) fn write_section(out: &mut String, title: &str, lines: &[String]) {
    let _ = writeln!(out, "{title}:");
    if lines.is_empty() {
        let _ = writeln!(out, "  (none)");
        return;
    }
    for line in lines {
        let _ = writeln!(out, "  {line}");
    }
}

pub(crate) fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

pub(crate) fn append_command_output(out: &mut String, label: &str, content: &str) {
    if content.is_empty() {
        return;
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "{label}:");
    let _ = writeln!(out, "{content}");
}

/// How long one `git` invocation may run: ten minutes.
///
/// Large on purpose: a fetch or push over a slow link is exactly the case the
/// ceiling exists for, while the budget's real job — bounding a command that is
/// wedged rather than progressing (a credential prompt, an index lock, a dead
/// remote) — is served just as well at ten minutes as at one. The dispatcher's
/// budget table reads this constant for `git_push`, so the outer wait and the
/// invocation's own deadline cannot disagree about it.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(600);

/// How long a cancelled `git` invocation's process group gets between `SIGTERM`
/// and the `SIGKILL` that follows it.
///
/// Twice the shell group's grace, because `git` has real cleanup to do on the
/// way out: it removes `.git/index.lock` and tears down the transport helpers it
/// spawned (`git-remote-https`, `ssh`). Killed without that moment, a push that
/// was cancelled mid-transfer leaves the lock behind and wedges the next
/// invocation. The deadline path stays hard: a command that already overran its
/// budget has nothing left to be polite about.
const GIT_CANCEL_GRACE: Duration = Duration::from_secs(2);

/// The budget and cancel signal one `git` invocation runs under.
///
/// Both are resolved once per call from the [`ToolContext`], so a dispatched
/// push reads the same number the dispatcher's outer wait does: that budget came
/// from `requests::tool_execution::tool_budget`, which is [`GIT_TIMEOUT`] for
/// `git_push`. The budget is the *call's* ceiling, though, so the child is armed
/// with the smaller of it and the time the call has left (see
/// [`clamp_to_remaining`]) — a push inside a multi-step call cannot outlive the
/// call. A direct call with no dispatcher behind it — the
/// [`execute_git_push_tool`](push::execute_git_push_tool) entry point, tests —
/// falls back to the same constant, and nothing can cancel it.
#[derive(Clone, Copy)]
pub(crate) struct GitRun<'a> {
    /// How long the invocation may run before its deadline kill.
    budget: Duration,
    /// The call's cancel signal, borrowed from its context.
    cancel: Option<&'a CancelSignal>,
}

impl<'a> GitRun<'a> {
    /// Resolve a call's budget and signal from its context (`None` for a direct
    /// call, which has neither).
    pub(crate) fn from_context(ctx: Option<&'a ToolContext>) -> Self {
        let ceiling = ctx.and_then(|c| c.budget).unwrap_or(GIT_TIMEOUT);
        Self {
            budget: clamp_to_remaining(ceiling, ctx.and_then(ToolContext::remaining)),
            cancel: ctx.and_then(|c| c.cancel.as_ref()),
        }
    }

    /// Has this call been cancelled?
    ///
    /// The signal's latch, not its queue: the queue holds one message, so a wakeup
    /// consumed by another step of the call leaves nothing to receive while the
    /// call stays cancelled (see [`super::cancel`]). A non-blocking atomic read,
    /// never a wait — this only ever asks whether the invocation may start.
    fn is_cancelled(self) -> bool {
        self.cancel.is_some_and(CancelSignal::is_cancelled)
    }
}

/// Run one `git` invocation in the repository's work tree and capture its
/// output.
///
/// The command goes through [`run_child`], so it is bounded by `run.budget`,
/// stopped when `run.cancel` fires, and its whole process group is killed — the
/// same primitive every shell tool uses. A stopped run is an error, never a
/// partial result a caller could render as a completed push. An invocation that
/// the call's latch refuses to start is that same error rather than a "failed to
/// run git" one: the binary is fine, the call was cancelled.
pub(crate) fn run_git_command(
    repo: &gix::Repository,
    args: &[String],
    run: GitRun<'_>,
) -> Result<std::process::Output, ToolError> {
    let mut cmd = git_command(repo_work_dir(repo), args);
    let (output, stop) = match run_child(SpawnSpec {
        cmd: &mut cmd,
        budget: run.budget,
        cancel: run.cancel,
        // A cancel reaches the whole group through `GIT_CANCEL_GRACE` so `git`
        // can drop `.git/index.lock` and tear down the transport helpers it
        // spawned before the `SIGKILL`; the deadline is already too late for
        // politeness and kills at once.
        kill: KillPolicy::cancellable(GIT_CANCEL_GRACE),
        output: OutputMode::Buffered,
        // Nothing is streamed: the caller formats a push result from the
        // captured stdout/stderr once the command is over.
        framing: RecordFraming::none(),
    }) {
        Ok(outcome) => outcome,
        // [`run_child`] refuses to spawn for a latched cancel, so this failure can
        // be the cancellation itself. Reporting it as a failure to run git would
        // tell the model the binary is broken when the user simply cancelled.
        Err(_) if run.is_cancelled() => return Err(cancelled_error()),
        Err(error) => return Err(ToolError::Other(format!("failed to run git: {error}"))),
    };
    if let Some(error) = stopped_error(stop, run.budget) {
        return Err(error);
    }
    Ok(output)
}

/// The `git` command for one invocation: the program, the argument vector, the
/// repository's work tree as the working directory, and a closed stdin.
///
/// stdin is closed deliberately. `git` prompts for a credential on stdin, so a
/// terminal inherited from the daemon — or a pipe nobody ever writes — makes a
/// push to an unauthenticated remote block until its budget expires. With no
/// stdin the prompt fails immediately and the push reports the failure it
/// actually hit.
fn git_command(work_dir: &Path, args: &[String]) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.args(args)
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// The error a stopped invocation is reported as, or `None` when it exited on
/// its own.
///
/// [`run_child`] reports a stop only for a trigger that actually landed, so a
/// timed-out or cancelled push must surface as an error: rendered as a success,
/// a truncated exchange would read to the model as a completed push. The message
/// names the reason and the budget, and nothing else — no arguments, no stderr,
/// no remote URL, since a remote can carry a credential inline and the reason is
/// all the model needs to know.
fn stopped_error(stop: Option<Stop>, budget: Duration) -> Option<ToolError> {
    match stop {
        // `run_child` reports a stop only for a trigger that actually fired on a
        // running child, so no stop means a real result.
        None => None,
        Some(Stop::TimedOut) => Some(ToolError::Other(format!(
            "git command timed out after {}s and was stopped",
            budget.as_secs()
        ))),
        Some(Stop::Cancelled) => Some(cancelled_error()),
    }
}

/// The error a cancelled invocation is reported as.
///
/// One message for both shapes a cancel takes: one that landed on a running
/// command (which the tree kill stops) and one that arrives before the invocation
/// starts (which is refused rather than run). Two wordings would give the model
/// two vocabularies for one user action, and only one of them would be true in
/// each case.
fn cancelled_error() -> ToolError {
    ToolError::Other("git command was cancelled and stopped".to_string())
}

pub(crate) fn normalize_nonempty_argument<'a>(
    value: &'a str,
    name: &str,
) -> Result<&'a str, ToolError> {
    let value = value.trim();
    if value.is_empty() {
        Err(ToolError::Other(format!("{name} must not be empty")))
    } else {
        Ok(value)
    }
}

pub(crate) fn current_branch_name(repo: &gix::Repository) -> Result<String, ToolError> {
    repo.head_name()
        .map_err(io::Error::other)?
        .map(|name| name.shorten().to_string())
        .ok_or_else(|| {
            ToolError::Other("branch must be provided when HEAD is detached".to_string())
        })
}

pub(crate) fn load_mutable_index(repo: &gix::Repository) -> Result<gix::index::File, ToolError> {
    match repo
        .index_or_load_from_head_or_empty()
        .map_err(io::Error::other)?
    {
        IndexPersistedOrInMemory::Persisted(index) => Ok((**index).clone()),
        IndexPersistedOrInMemory::InMemory(index) => Ok(index),
    }
}

pub(crate) fn collect_cached_diff_lines(
    repo: &gix::Repository,
    pathspec: &[String],
) -> Result<Vec<String>, ToolError> {
    let iter = repo
        .status(Discard)
        .map_err(io::Error::other)?
        .untracked_files(UntrackedFiles::None)
        .into_iter(Vec::<BString>::new())
        .map_err(io::Error::other)?;

    let mut lines = Vec::new();
    for item in iter {
        let item = item.map_err(io::Error::other)?;
        if let StatusItem::TreeIndex(change) = item {
            let path = path_from_bytes(change.location().as_ref());
            if pathspec_matches(pathspec, &path) {
                lines.push(format_tree_index_change(&change));
            }
        }
    }
    Ok(lines)
}

pub(crate) fn pathspec_patterns(pathspec: &[String]) -> Vec<BString> {
    pathspec
        .iter()
        .map(|spec| BString::from(spec.as_str()))
        .collect()
}

pub(crate) fn pathspec_matches(pathspec: &[String], path: &str) -> bool {
    if pathspec.is_empty() {
        return true;
    }
    pathspec.iter().any(|spec| {
        let spec = spec.trim();
        !spec.is_empty()
            && (path == spec
                || path.starts_with(spec.trim_suffix('/'))
                || simple_glob_matches(spec, path))
    })
}

pub(crate) fn simple_glob_matches(pattern: &str, text: &str) -> bool {
    // Early-out for patterns without glob wildcards — these are handled by
    // the exact-match and prefix-match checks in pathspec_matches.
    if !zlob::has_wildcards(pattern, ZlobFlags::RECOMMENDED) {
        return false;
    }
    ZlobPattern::compile(pattern, ZlobFlags::RECOMMENDED).is_ok_and(|p| p.matches_default(text))
}

/// Given a repo, an optional explicit `repo_path`, and the session
/// `working_dir`, compute the relative path from the repo worktree root
/// to the directory that pathspecs are relative to.
///
/// Returns `None` when no prefix is needed (pathspecs are already
/// repo-root-relative).
///
/// This is used during path-prefixing for `git_add` and `git_diff` so
/// that pathspecs provided relative to the session working directory
/// (or an explicit subdirectory path) are correctly remapped to the repo
/// root before being passed to gix's pathspec matching.
pub(crate) fn resolve_pathspec_prefix(
    repo: &gix::Repository,
    repo_path: Option<&str>,
    working_dir: Option<&Path>,
) -> Result<Option<String>, ToolError> {
    let Some(workdir) = repo.workdir() else {
        return Ok(None);
    };

    // Canonicalize the worktree root too: `working_dir` below is canonical,
    // and gix's `workdir()` returns the path exactly as it was stored at
    // discovery (no symlink resolution). On macOS `/var` is a symlink to
    // `/private/var`, so comparing the two raw paths would make `strip_prefix`
    // below silently fail and return `None` for every subdirectory.
    let workdir = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());

    // Canonicalize working_dir once so all path resolution below is
    // consistent with repo.workdir() (which always returns the real,
    // canonical path).  This handles symlinks (e.g. macOS /var → /private/var).
    let working_dir = match working_dir {
        Some(wd) => Some(wd.canonicalize().map_err(|e| {
            ToolError::Other(format!(
                "failed to canonicalize working directory '{}': {e}",
                wd.display()
            ))
        })?),
        None => None,
    };

    let base: PathBuf = match repo_path {
        Some(rp) => {
            let trimmed = rp.trim();
            if trimmed.is_empty() || trimmed == "." {
                return Ok(None);
            }
            let candidate = Path::new(trimmed);
            if candidate.is_absolute() {
                candidate.to_path_buf()
            } else if let Some(wd) = working_dir {
                wd.join(candidate)
            } else {
                candidate.to_path_buf()
            }
        }
        None => match working_dir {
            Some(wd) => wd,
            None => return Ok(None),
        },
    };

    // Canonicalize `base` as well so it is on the same footing as the
    // canonicalized `workdir` above: an absolute `repo_path` (or one joined
    // onto a raw working dir) may carry the unresolved `/var` → `/private/var`
    // prefix, which would otherwise make `strip_prefix` fail. Falls back to
    // the raw path when it doesn't exist yet (callers can path-prefix
    // not-yet-created paths).
    let base = base.canonicalize().unwrap_or(base);

    let Ok(prefix) = base.strip_prefix(workdir) else {
        return Ok(None);
    };
    if prefix.as_os_str().is_empty() {
        return Ok(None);
    }

    Ok(Some(
        prefix
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    ))
}

/// Filter out the special `"."` and `"./"` pathspecs since gix does not interpret
/// them the way real git does ("everything in the current directory").  With an
/// empty pathspec list, gix matches all files, which is the correct behaviour.
///
/// Called by both `git_diff` and `git_add` when the user's working directory
/// coincides with the repo root (no prefix to prepend).
pub(crate) fn filter_repo_root_pathspecs(pathspec: Vec<String>) -> Vec<String> {
    pathspec
        .into_iter()
        .filter(|spec| spec != "." && spec != "./")
        .collect()
}

pub(crate) fn format_tree_index_change(change: &gix::diff::index::Change) -> String {
    use gix::diff::index::ChangeRef;
    match change {
        ChangeRef::Addition { location, .. } => format!("A {}", path_from_bytes(location.as_ref())),
        ChangeRef::Deletion { location, .. } => format!("D {}", path_from_bytes(location.as_ref())),
        ChangeRef::Modification {
            location,
            previous_entry_mode,
            entry_mode,
            ..
        } => {
            let prefix = if previous_entry_mode == entry_mode {
                "M"
            } else {
                "T"
            };
            format!("{prefix} {}", path_from_bytes(location.as_ref()))
        }
        ChangeRef::Rewrite {
            source_location,
            location,
            copy,
            ..
        } => {
            let from = path_from_bytes(source_location.as_ref());
            let to = path_from_bytes(location.as_ref());
            if *copy {
                format!("C {from} -> {to}")
            } else {
                format!("R {from} -> {to}")
            }
        }
    }
}

pub(crate) fn format_index_worktree_change(change: &gix::status::index_worktree::Item) -> String {
    use gix::status::index_worktree::Item;
    match change {
        Item::Modification { .. } => match change.summary() {
            Some(summary) => format!(
                "{} {}",
                worktree_summary_code(summary),
                path_from_bytes(change.rela_path().as_ref())
            ),
            None => format!("M {}", path_from_bytes(change.rela_path().as_ref())),
        },
        Item::DirectoryContents { entry, .. } => {
            let path = path_from_bytes(entry.rela_path.as_ref());
            if matches!(entry.status, gix::dir::entry::Status::Untracked) {
                format!("?? {path}")
            } else {
                format!("DIR {path}")
            }
        }
        Item::Rewrite { source, copy, .. } => {
            let from = path_from_bytes(source.rela_path().as_ref());
            let to = path_from_bytes(change.rela_path().as_ref());
            if *copy {
                format!("C {from} -> {to}")
            } else {
                format!("R {from} -> {to}")
            }
        }
    }
}

pub(crate) fn worktree_summary_code(
    summary: gix::status::index_worktree::iter::Summary,
) -> &'static str {
    use gix::status::index_worktree::iter::Summary;
    match summary {
        Summary::Added => "A",
        Summary::Removed => "D",
        Summary::Modified => "M",
        Summary::Copied => "C",
        Summary::Renamed => "R",
        Summary::TypeChange => "T",
        Summary::Conflict => "U",
        Summary::IntentToAdd => "I",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::cancel::cancel_pair;
    use std::time::Instant;

    /// Create a temporary git repository with a subdirectory at `sub_path`
    /// relative to the repo root, and return the tempdir, subdirectory path,
    /// and opened gix repository.
    fn init_repo_with_subdir(sub_path: &str) -> (tempfile::TempDir, PathBuf, gix::Repository) {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = tmp.path();

        // Initialize a bare-bones git repo.
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo_root)
            .output()
            .unwrap();

        // Configure a minimal user so commits work.
        std::process::Command::new("git")
            .args(["config", "user.email", "test@test"])
            .current_dir(repo_root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "test"])
            .current_dir(repo_root)
            .output()
            .unwrap();

        // Create the subdirectory.
        let sub = repo_root.join(sub_path);
        std::fs::create_dir_all(&sub).unwrap();

        let repo = gix::discover(repo_root).unwrap();
        (tmp, sub, repo)
    }

    #[test]
    fn test_resolve_pathspec_prefix_none_when_working_dir_is_repo_root() {
        let (_tmp, _sub, repo) = init_repo_with_subdir("sub");
        let workdir = repo.workdir().unwrap().to_path_buf();
        let result = resolve_pathspec_prefix(&repo, None, Some(&workdir)).unwrap();
        // Working dir = repo root → no prefix needed.
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_pathspec_prefix_returns_subdir_prefix() {
        let (_tmp, sub, repo) = init_repo_with_subdir("sub");
        let result = resolve_pathspec_prefix(&repo, None, Some(&sub)).unwrap();
        assert_eq!(result.as_deref(), Some("sub"));
    }

    #[test]
    fn test_resolve_pathspec_prefix_nested_subdir() {
        let (_tmp, sub, repo) = init_repo_with_subdir("a/b/c");
        let result = resolve_pathspec_prefix(&repo, None, Some(&sub)).unwrap();
        assert_eq!(result.as_deref(), Some("a/b/c"));
    }

    #[test]
    fn test_resolve_pathspec_prefix_none_when_no_working_dir() {
        let (_tmp, _sub, repo) = init_repo_with_subdir("sub");
        let result = resolve_pathspec_prefix(&repo, None, None).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_pathspec_prefix_with_explicit_repo_path() {
        let (_tmp, _sub, repo) = init_repo_with_subdir("sub");
        let workdir = repo.workdir().unwrap().to_path_buf();
        // Pass repo_path = "sub" explicitly — should resolve to the same prefix.
        let result = resolve_pathspec_prefix(&repo, Some("sub"), Some(&workdir)).unwrap();
        assert_eq!(result.as_deref(), Some("sub"));
    }

    #[test]
    fn test_resolve_pathspec_prefix_empty_repo_path_returns_none() {
        let (_tmp, _sub, repo) = init_repo_with_subdir("sub");
        let workdir = repo.workdir().unwrap().to_path_buf();
        let result = resolve_pathspec_prefix(&repo, Some(""), Some(&workdir)).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_pathspec_prefix_dot_repo_path_returns_none() {
        let (_tmp, _sub, repo) = init_repo_with_subdir("sub");
        let workdir = repo.workdir().unwrap().to_path_buf();
        let result = resolve_pathspec_prefix(&repo, Some("."), Some(&workdir)).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_pathspec_prefix_absolute_repo_path() {
        let (_tmp, sub, repo) = init_repo_with_subdir("sub");
        let result = resolve_pathspec_prefix(&repo, Some(sub.to_str().unwrap()), None).unwrap();
        assert_eq!(result.as_deref(), Some("sub"));
    }

    #[test]
    fn test_filter_repo_root_pathspecs_removes_dot() {
        let result = filter_repo_root_pathspecs(vec![".".into()]);
        assert_eq!(result, [] as [std::string::String; 0]);
    }

    #[test]
    fn test_filter_repo_root_pathspecs_removes_dot_slash() {
        let result = filter_repo_root_pathspecs(vec!["./".into()]);
        assert_eq!(result, [] as [std::string::String; 0]);
    }

    #[test]
    fn test_filter_repo_root_pathspecs_preserves_other() {
        let result = filter_repo_root_pathspecs(vec!["src/".into(), "Cargo.toml".into()]);
        assert_eq!(result, vec!["src/", "Cargo.toml"]);
    }

    #[test]
    fn test_filter_repo_root_pathspecs_mixed() {
        let result = filter_repo_root_pathspecs(vec![".".into(), "src/".into(), "./".into()]);
        assert_eq!(result, vec!["src/"]);
    }

    #[test]
    fn test_filter_repo_root_pathspecs_empty() {
        let result = filter_repo_root_pathspecs(vec![]);
        assert_eq!(result, [] as [std::string::String; 0]);
    }

    #[test]
    fn test_filter_repo_root_pathspecs_keeps_dot_prefix() {
        // Only exact "." and "./" are filtered — not "./foo".
        let result = filter_repo_root_pathspecs(vec!["./foo.rs".into()]);
        assert_eq!(result, vec!["./foo.rs"]);
    }

    #[test]
    fn test_filter_repo_root_pathspecs_keeps_subdir_dot() {
        // "./bar/.gitkeep" is not a bare "./" — it must be kept.
        let result = filter_repo_root_pathspecs(vec!["./bar/.gitkeep".into()]);
        assert_eq!(result, vec!["./bar/.gitkeep"]);
    }

    #[test]
    fn test_resolve_pathspec_prefix_bare_repo_no_workdir_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = tmp.path();

        // Create a bare repo.
        std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .current_dir(repo_root)
            .output()
            .unwrap();

        let repo = gix::discover(repo_root).unwrap();
        // Bare repos have no workdir.
        assert!(repo.workdir().is_none());

        let result = resolve_pathspec_prefix(&repo, None, None).unwrap();
        assert_eq!(result, None);
    }

    // ── the spawned push: command shape, budget, and stop mapping ────────

    /// A [`ToolContext`] carrying `budget`, for the pieces that resolve an
    /// invocation's parameters from the dispatcher's context.
    fn context_with_budget(budget: Option<Duration>) -> (tempfile::TempDir, ToolContext) {
        let (daemon_tx, _daemon_rx) =
            crossbeam_channel::unbounded::<crate::daemon::DaemonCommand>();
        let dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(crate::db::Store::from_db(
            redb::Database::create(dir.path().join("test.redb")).unwrap(),
        ));
        let mut ctx = ToolContext::new(1, db, daemon_tx);
        ctx.budget = budget;
        (dir, ctx)
    }

    #[test]
    fn git_command_keeps_the_argument_vector_verbatim() {
        // The push argv (including its `--` separator) is built by
        // `build_push_args`; nothing between there and the child may rewrite it.
        // `Command` exposes no accessor for the configured stdin, so the closed
        // stdin is left to the integration suite, which can observe a prompt
        // failing fast.
        let args: Vec<String> = ["push", "--", "origin", "main"]
            .iter()
            .map(|arg| (*arg).to_string())
            .collect();
        let cmd = git_command(Path::new("/repo/worktree"), &args);

        assert_eq!(cmd.get_program(), "git");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            ["push", "--", "origin", "main"]
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/repo/worktree")));
    }

    #[test]
    fn a_direct_push_runs_under_the_git_budget_and_cannot_be_cancelled() {
        // No dispatcher behind the call: the tool's own constant is the budget
        // (the same number the budget table dispatches for `git_push`), and
        // there is no signal to fire.
        let run = GitRun::from_context(None);
        assert_eq!(run.budget, Duration::from_secs(600));
        assert_eq!(run.budget, GIT_TIMEOUT);
        assert!(run.cancel.is_none());
    }

    #[test]
    fn a_dispatched_push_takes_its_budget_and_signal_from_the_context() {
        // The dispatcher resolved both, so its numbers are authoritative — the
        // tool must not re-derive either one.
        let (signal, handle) = cancel_pair();
        let (_dir, mut ctx) = context_with_budget(Some(Duration::from_secs(90)));
        ctx.cancel = Some(signal);

        let run = GitRun::from_context(Some(&ctx));
        assert_eq!(run.budget, Duration::from_secs(90));
        let cancel = run.cancel.expect("a dispatched call carries its signal");
        // The signal is the one the dispatcher's handle fires — not a copy.
        handle.send();
        assert_eq!(cancel.receiver().try_recv(), Ok(()));
    }

    #[test]
    fn a_git_child_is_clamped_to_the_time_the_call_has_left() {
        // The context's budget is the call's ceiling; a call with 10 s left arms
        // the invocation with those 10 s, not the 90 s it was dispatched with.
        let (_dir, mut ctx) = context_with_budget(Some(Duration::from_secs(90)));
        ctx.deadline = Some(
            Instant::now()
                .checked_add(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
        );

        let run = GitRun::from_context(Some(&ctx));
        assert!(
            run.budget <= Duration::from_secs(10) && run.budget > Duration::from_secs(9),
            "the child gets what is left of the call, not the ceiling: {:?}",
            run.budget
        );

        // A spent deadline arms the invocation with nothing: its timer arm fires at
        // once rather than starting a push the call has no time for.
        ctx.deadline = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        );
        assert_eq!(GitRun::from_context(Some(&ctx)).budget, Duration::ZERO);
    }

    #[test]
    fn a_finished_run_is_a_real_result_and_a_stopped_one_is_an_error() {
        // Only a stop that actually landed is reported, and it must never be
        // rendered as a completed push.
        assert!(stopped_error(None, GIT_TIMEOUT).is_none());

        let timed_out = stopped_error(Some(Stop::TimedOut), Duration::from_secs(600))
            .expect("a timed-out run is an error")
            .to_string();
        assert!(timed_out.contains("timed out"), "{timed_out}");
        assert!(timed_out.contains("600s"), "{timed_out}");

        let cancelled = stopped_error(Some(Stop::Cancelled), GIT_TIMEOUT)
            .expect("a cancelled run is an error")
            .to_string();
        assert!(cancelled.contains("cancelled"), "{cancelled}");

        // Payload-free: no argument vector (a remote can carry a credential
        // inline) and no command output the child may have written.
        for message in [&timed_out, &cancelled] {
            assert!(!message.contains("push"), "{message}");
            assert!(!message.contains("origin"), "{message}");
            assert!(!message.contains("http"), "{message}");
        }
    }
}
