use crate::tools::run::RunControl;
use crate::tools::{Tool, ToolError, ToolExecError, truncate_tool_output};
use schemars::JsonSchema;
use serde::Deserialize;
use std::fmt::Write as _;
use std::time::Duration;
use url::Url;

use super::{
    GIT_CANCEL_GRACE, GIT_TIMEOUT, append_command_output, current_branch_name, describe_head,
    normalize_nonempty_argument, open_repo, repo_work_dir_display, run_git_command, yes_no,
};
use crate::tools::child::KillPolicy;
use crate::tools::context::ToolContext;

/// Arguments for the `git_push` tool ([`execute_git_push_tool`]).
///
/// The repository is discovered from `repo_path` (or the session working
/// directory), and the push is invoked as `git push`.
///
/// `remote` and `branch` are model-supplied, so they are placed after a
/// literal `--` separator: everything after it is positional, and a value
/// beginning with `-` can never be parsed as a git option.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GitPushArgs {
    /// Path to the git repository. Defaults to the session working directory.
    pub repo_path: Option<String>,
    /// Remote to push to, such as `origin`. Must be non-empty after trimming.
    pub remote: String,
    /// Branch to push. Defaults to the current branch; an error when HEAD is
    /// detached and no branch is supplied.
    pub branch: Option<String>,
    /// When true, set the upstream tracking branch (`--set-upstream`).
    /// Defaults to false.
    pub set_upstream: Option<bool>,
    /// When true, push with `--force-with-lease`, which refuses to overwrite
    /// remote work the local ref does not already know about. Defaults to
    /// false.
    pub force_with_lease: Option<bool>,
    /// When true, run `--dry-run` — report what would be pushed without
    /// pushing. Defaults to false.
    pub dry_run: Option<bool>,
}

/// Push to a Git remote branch.
///
/// # Errors
///
/// Returns Err if the repository cannot be opened, the remote/branch names
/// are invalid, the push command fails, or the push is stopped (its budget
/// expired, or the call was cancelled).
pub fn execute_git_push_tool(
    args: &GitPushArgs,
    working_dir: Option<&std::path::Path>,
) -> Result<String, ToolError> {
    execute_git_push_with(args, working_dir, None)
}

/// [`execute_git_push_tool`] for a dispatched call, with the call's context so
/// the `git` child runs under the dispatcher's budget and is stopped when the
/// call is cancelled.
///
/// The [`GitPush`] tool passes the context; the public entry point above calls
/// with `None`, because a direct call has no dispatcher behind it to resolve a
/// budget or raise a cancel.
///
/// This is where a real push arms its kill policy: [`KillPolicy::cancellable`]
/// with the git group's own [`GIT_CANCEL_GRACE`]. [`git_push_impl`] takes the
/// policy as a value so that choice sits here, at the production call site,
/// rather than at the bottom of the spawn chain.
pub(crate) fn execute_git_push_with(
    args: &GitPushArgs,
    working_dir: Option<&std::path::Path>,
    ctx: Option<&ToolContext>,
) -> Result<String, ToolError> {
    let output = git_push_impl(
        args,
        working_dir,
        RunControl::from_context(ctx, GIT_TIMEOUT),
        KillPolicy::cancellable(GIT_CANCEL_GRACE),
    )?;
    Ok(truncate_tool_output(&output))
}

/// [`git_push_impl`] with the kill policy as an argument, for the integration
/// suite's escalation case.
///
/// That case pins the **order** of the two signals a cancel sends — the shim's
/// `SIGTERM` handler must run before the `SIGKILL` — which no production grace
/// length can guarantee on a loaded machine, so it arms a grace generous enough
/// that the race cannot be lost. Everything else is the real thing: the tool's
/// own [`GitPushArgs`] parsed from its argument JSON and the one spawn chain a
/// dispatch runs, including the call's budget and cancel signal arriving through
/// the context rather than being reimplemented here.
///
/// Compiled only under the crate's `test-utils` feature and reached through
/// [`crate::tools::test_support`]; hidden from the published docs, like the rest
/// of that seam.
///
/// # Errors
///
/// The same failures as [`execute_git_push_tool`], flattened to a string so the
/// caller needs no tool-error type.
#[cfg(feature = "test-utils")]
#[doc(hidden)]
pub fn git_push_with_policy_for_test(
    args_json: &str,
    working_dir: Option<&std::path::Path>,
    ctx: Option<&ToolContext>,
    kill: KillPolicy,
) -> Result<String, String> {
    let args: GitPushArgs = serde_json::from_str(args_json).map_err(|error| error.to_string())?;
    git_push_impl(
        &args,
        working_dir,
        RunControl::from_context(ctx, GIT_TIMEOUT),
        kill,
    )
    .map(|output| truncate_tool_output(&output))
    .map_err(|error| error.to_string())
}

/// Build the argument vector for `git push`.
///
/// All option flags come first, then a literal `--` that ends option parsing,
/// then the positional `remote` and `branch`. The separator is what makes the
/// push safe against argument injection: without it, a model-supplied remote
/// or branch beginning with `-` (for example `--upload-pack=...`) would be
/// read by git as an option rather than as a positional argument. Placing the
/// separator after the flags — never before them — keeps the flags effective.
fn build_push_args(
    remote: &str,
    branch: &str,
    dry_run: bool,
    set_upstream: bool,
    force_with_lease: bool,
) -> Vec<String> {
    let mut args = vec!["push".to_string()];
    if dry_run {
        args.push("--dry-run".to_string());
    }
    if set_upstream {
        args.push("--set-upstream".to_string());
    }
    if force_with_lease {
        args.push("--force-with-lease".to_string());
    }
    args.push("--".to_string());
    args.push(remote.to_string());
    args.push(branch.to_string());
    args
}

/// Run the push and format its result: the repository, HEAD, and the flags as
/// resolved, then whatever the command wrote.
///
/// A failed push is reported as an error whose body carries the command's own
/// stdout/stderr, so the model sees git's reason (a rejected non-fast-forward, a
/// missing remote) instead of a bare "push failed".
///
/// `kill` is how a stopped push's process group is signalled; it is a parameter
/// so the grace is the caller's choice — see [`run_git_command`].
///
/// The remote and the command's output are both passed through
/// [`redact_credentials`] on the way into the body: a remote may be a URL with an
/// inline credential, and git echoes the URL it talked to — so the raw value
/// reaches the argument vector (git needs it) and never the result.
fn git_push_impl(
    args: &GitPushArgs,
    working_dir: Option<&std::path::Path>,
    run: RunControl<'_>,
    kill: KillPolicy,
) -> Result<String, ToolError> {
    let repo = open_repo(args.repo_path.as_deref(), working_dir)?;
    let remote = normalize_nonempty_argument(&args.remote, "remote")?;
    let branch = match args.branch.as_deref() {
        Some(branch) => normalize_nonempty_argument(branch, "branch")?.to_string(),
        None => current_branch_name(&repo)?,
    };
    let dry_run = args.dry_run.unwrap_or(false);
    let set_upstream = args.set_upstream.unwrap_or(false);
    let force_with_lease = args.force_with_lease.unwrap_or(false);

    let argv = build_push_args(remote, &branch, dry_run, set_upstream, force_with_lease);

    let output = run_git_command(&repo, &argv, run, kill)?;
    // Both streams are redacted before they are formatted into the body, not
    // after: a URL git quoted is the same secret whichever line it sits on.
    let stdout = redact_credentials(String::from_utf8_lossy(&output.stdout).trim());
    let stderr = redact_credentials(String::from_utf8_lossy(&output.stderr).trim());
    // The remote is rendered stripped of its userinfo; `repository` (a local
    // path) and `branch` (a ref name) carry no credential and are printed as
    // given.
    let display_remote = redact_credentials(remote);

    if !output.status.success() {
        let mut out = String::new();
        writeln!(&mut out, "repository: {}", repo_work_dir_display(&repo)).ok();
        writeln!(&mut out, "head: {}", describe_head(&repo)?).ok();
        writeln!(&mut out, "remote: {display_remote}").ok();
        writeln!(&mut out, "branch: {branch}").ok();
        writeln!(&mut out, "dry_run: {}", yes_no(dry_run)).ok();
        writeln!(&mut out, "set_upstream: {}", yes_no(set_upstream)).ok();
        writeln!(&mut out, "force_with_lease: {}", yes_no(force_with_lease)).ok();
        writeln!(&mut out, "result: push failed").ok();
        append_command_output(&mut out, "stdout", &stdout);
        append_command_output(&mut out, "stderr", &stderr);
        return Err(ToolError::Other(out.trim_end().to_string()));
    }

    let mut out = String::new();
    writeln!(&mut out, "repository: {}", repo_work_dir_display(&repo)).ok();
    writeln!(&mut out, "head: {}", describe_head(&repo)?).ok();
    writeln!(&mut out, "remote: {display_remote}").ok();
    writeln!(&mut out, "branch: {branch}").ok();
    writeln!(&mut out, "dry_run: {}", yes_no(dry_run)).ok();
    writeln!(&mut out, "set_upstream: {}", yes_no(set_upstream)).ok();
    writeln!(&mut out, "force_with_lease: {}", yes_no(force_with_lease)).ok();
    writeln!(
        &mut out,
        "result: {}",
        if dry_run {
            "dry run complete"
        } else {
            "pushed"
        }
    )
    .ok();
    append_command_output(&mut out, "stdout", &stdout);
    append_command_output(&mut out, "stderr", &stderr);
    Ok(out.trim_end().to_string())
}

pub fn describe_git_push_invocation(args: &GitPushArgs) -> String {
    // The description is rendered by the client as the call's header, so the
    // remote is stripped of any inline credential here too.
    let mut parts = vec![format!(
        "Pushing to `{}`.",
        redact_credentials(&args.remote)
    )];
    if let Some(ref branch) = args.branch {
        parts.push(format!(" Branch: `{branch}`."));
    }
    if args.set_upstream.unwrap_or(false) {
        parts.push(" Setting upstream.".to_string());
    }
    if args.force_with_lease.unwrap_or(false) {
        parts.push(" Force-with-lease.".to_string());
    }
    if args.dry_run.unwrap_or(false) {
        parts.push(" Dry run.".to_string());
    }
    parts.concat()
}

pub(crate) struct GitPush;

/// Hand-written rather than `define_tool!` so the tool can declare its budget to
/// the dispatcher: `git_push` is the one git tool that spawns a child (it reaches
/// a remote, which `gix` does not transport), and the ceiling that child is armed
/// with has to be the number the outer wait counts down from — [`GIT_TIMEOUT`],
/// declared here and read by [`execute_git_push_with`] alike.
impl Tool for GitPush {
    type Args = GitPushArgs;
    type Return = String;
    type Error = ToolExecError;

    fn name(&self) -> &'static str {
        "git_push"
    }

    fn group(&self) -> &'static str {
        "git"
    }

    fn budget(&self, _args_json: &str) -> Option<Duration> {
        // Generous on purpose: the budget bounds a WEDGED invocation (a
        // credential prompt, an index lock, a dead remote), not a slow but
        // progressing one. The model has no argument that can move it.
        Some(GIT_TIMEOUT)
    }

    fn description(&self) -> &'static str {
        "Push to a Git remote branch."
    }

    fn describe_invocation(&self, args: &Self::Args) -> String {
        describe_git_push_invocation(args)
    }

    fn return_string(ret: &Self::Return) -> String {
        ret.clone()
    }

    fn execute(
        &self,
        args: Self::Args,
        _x_credentials: Option<&crate::tools::ServiceCredential>,
        working_dir: Option<&std::path::Path>,
        ctx: Option<&ToolContext>,
    ) -> Result<Self::Return, Self::Error> {
        execute_git_push_with(&args, working_dir, ctx).map_err(Into::into)
    }
}

/// What a stripped userinfo is replaced with.
const REDACTED_USERINFO: &str = "***";

/// Strip the userinfo out of every URL in `text`, so a remote that carries an
/// inline credential (`https://user:token@host/repo`) never reaches the
/// transcript, the session database, or a log line. Applied to the remote the
/// model supplied and to the command's own output, because git echoes the URL it
/// talked to.
///
/// A remote is not always a URL, so there are three shapes:
///
/// - A string that **is** an absolute URL carrying a username or password is
///   rebuilt without the userinfo: the authority renders as `***@host` and the
///   scheme, host, port, path and query all survive. The `url` crate owns this
///   case, because parsing the authority is exactly what it already does.
/// - A string that is not a URL at all — a remote *name* (`origin`), an scp-style
///   `git@github.com:owner/repo`, a plain path — is returned unchanged: it has no
///   userinfo to strip, and rewriting a name would break the push.
/// - A longer text containing one or more `scheme://…@…` spans (git's stderr can
///   quote a URL mid-sentence) has each span's userinfo replaced with `***`,
///   with everything else preserved byte for byte.
///
/// Text with no `@` cannot carry userinfo and is returned unchanged.
pub(crate) fn redact_credentials(text: &str) -> String {
    // No `@` means no userinfo anywhere: this is the common case (a remote name,
    // a plain output line) and it costs neither a parse nor a scan.
    if !text.contains('@') {
        return text.to_string();
    }
    if let Some(redacted) = redact_absolute_url(text) {
        return redacted;
    }
    redact_embedded_urls(text)
}

/// `text` as a URL with its userinfo stripped, or `None` when it is not an
/// absolute URL carrying a username or password.
///
/// `set_username` refuses a URL with no authority (`mailto:`, `data:`), which is
/// the right answer anyway: those have no userinfo, so `None` leaves the text to
/// the embedded-span scan, which finds nothing to strip.
fn redact_absolute_url(text: &str) -> Option<String> {
    let mut url = Url::parse(text).ok()?;
    if url.username().is_empty() && url.password().is_none() {
        return None;
    }
    url.set_username(REDACTED_USERINFO).ok()?;
    // Clearing the password after the username is what makes a `user:token`
    // pair render as the single `***`. Order does not matter to the result, but
    // both must happen: a credential can be either half.
    url.set_password(None).ok()?;
    Some(url.into())
}

/// Replace the userinfo of every `scheme://userinfo@authority` span in `text`
/// with `***`, leaving every other byte as it was.
///
/// A conservative scan rather than a URL parse, because the interesting input is
/// prose with a URL inside it: each span is only touched when a real scheme
/// precedes `://` and an `@` sits inside that span's authority.
fn redact_embedded_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // Everything before `copied` is already in `out`; everything from it on is
    // written once at the end (or after the next span, if there is one).
    let mut copied = 0;
    // Where the next `://` search starts. Every branch below moves it forward,
    // so the loop always terminates.
    let mut search = 0;
    while let Some(found) = text.get(search..).and_then(|rest| rest.find("://")) {
        let separator = search + found;
        let authority_start = separator + "://".len();
        // `://` alone is not a URL: a scheme must precede it, or prose that
        // happens to contain the separator would be rewritten.
        if scheme_start(text, separator).is_none() {
            search = authority_start;
            continue;
        }
        let authority_end = authority_end(text, authority_start);
        let authority = text.get(authority_start..authority_end).unwrap_or_default();
        // The LAST `@` in the authority. A password containing a raw (unescaped)
        // `@` is malformed, but stripping too much is the safe direction here —
        // stripping too little would let the credential through.
        let Some(at) = authority.rfind('@') else {
            search = authority_end;
            continue;
        };
        out.push_str(text.get(copied..authority_start).unwrap_or_default());
        out.push_str(REDACTED_USERINFO);
        // The `@` itself and everything after it are copied below, so the
        // authority renders as `***@host`.
        copied = authority_start + at;
        search = authority_end;
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    out
}

/// The start of the scheme that ends at `separator`, or `None` when what precedes
/// it is not a scheme.
fn scheme_start(text: &str, separator: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut start = separator;
    while let Some(previous) = start.checked_sub(1) {
        let Some(byte) = bytes.get(previous) else {
            break;
        };
        if !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')) {
            break;
        }
        start = previous;
    }
    // A scheme cannot be empty and must start with a letter (RFC 3986 §3.1).
    if start == separator {
        return None;
    }
    bytes.get(start).filter(|byte| byte.is_ascii_alphabetic())?;
    Some(start)
}

/// The index that ends the authority starting at `from`: the first `/`, `?`, `#`,
/// or whitespace character, or the end of the text.
fn authority_end(text: &str, from: usize) -> usize {
    text.get(from..)
        .and_then(|rest| {
            rest.char_indices()
                .find(|(_, ch)| matches!(ch, '/' | '?' | '#') || ch.is_whitespace())
                .map(|(index, _)| from + index)
        })
        .unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Index of the literal `--` separator, or a panic when it is missing.
    fn separator_index(args: &[String]) -> usize {
        args.iter()
            .position(|arg| arg == "--")
            .expect("push args must contain a `--` separator")
    }

    #[test]
    fn test_build_push_args_places_positionals_after_separator() {
        let args = build_push_args("origin", "main", false, false, false);
        assert_eq!(args, vec!["push", "--", "origin", "main"]);
    }

    #[test]
    fn test_build_push_args_rejects_option_shaped_positionals() {
        // Both values begin with `-`, so without the separator git would read
        // them as options. They must appear only after `--`, never before it.
        let args = build_push_args("--upload-pack=evil", "-x", false, false, false);
        let separator = separator_index(&args);
        assert_eq!(args, vec!["push", "--", "--upload-pack=evil", "-x"]);
        assert_eq!(&args[separator + 1..], ["--upload-pack=evil", "-x"]);
        // Nothing option-shaped may precede the separator.
        assert!(args[..separator].iter().all(|arg| !arg.starts_with('-')));
    }

    #[test]
    fn test_build_push_args_orders_flags_before_separator() {
        let args = build_push_args("origin", "main", true, true, true);
        let separator = separator_index(&args);
        assert_eq!(
            &args[..separator],
            ["push", "--dry-run", "--set-upstream", "--force-with-lease"]
        );
        assert_eq!(&args[separator + 1..], ["origin", "main"]);
    }

    #[test]
    fn test_build_push_args_separator_always_present() {
        // The separator is structural: it appears even with every flag off.
        let args = build_push_args("upstream", "feature", false, false, false);
        assert_eq!(separator_index(&args), 1);
    }

    // ── credential redaction ─────────────────────────────────────────

    #[test]
    fn a_remote_url_with_an_inline_credential_loses_its_userinfo() {
        // `user:token` collapses to the single marker; host and path survive.
        assert_eq!(
            redact_credentials("https://user:token@example.com/owner/repo"),
            "https://***@example.com/owner/repo"
        );
        // A token as the username alone is the common single-secret shape.
        assert_eq!(
            redact_credentials("https://ghp_secret@example.com/owner/repo.git"),
            "https://***@example.com/owner/repo.git"
        );
        // A password with an empty username is still a credential.
        assert_eq!(
            redact_credentials("https://:token@example.com/owner/repo"),
            "https://***@example.com/owner/repo"
        );
        // Scheme, host, port, path and query are preserved by the rebuild.
        assert_eq!(
            redact_credentials("ssh://git:secret@example.com:2222/owner/repo?x=1"),
            "ssh://***@example.com:2222/owner/repo?x=1"
        );
    }

    #[test]
    fn a_remote_that_is_not_a_url_is_unchanged() {
        for text in [
            "origin",
            "upstream",
            // scp-style: a user and a host, never a URL with an authority.
            "git@github.com:owner/repo",
            "/srv/git/repo.git",
            "./repo",
            "../sibling",
        ] {
            assert_eq!(redact_credentials(text), text, "{text} must pass through");
        }
    }

    #[test]
    fn text_without_userinfo_is_unchanged() {
        for text in [
            "https://example.com/owner/repo",
            // An `@` that is not in an authority: a query value, an email in a
            // sentence, a word.
            "https://example.com/repo?owner=team@example.com",
            "contact dev@example.com about the push",
            "user@host",
            "",
        ] {
            assert_eq!(redact_credentials(text), text, "{text} must pass through");
        }
    }

    #[test]
    fn a_url_quoted_inside_a_line_is_redacted_and_the_rest_is_preserved() {
        // The shape git's own stderr takes: the URL sits mid-sentence, quoted.
        assert_eq!(
            redact_credentials(
                "fatal: unable to access 'https://user:tok@example.com/owner/repo/': \
                 The requested URL returned error: 403"
            ),
            "fatal: unable to access 'https://***@example.com/owner/repo/': \
             The requested URL returned error: 403"
        );
        // Every span, not just the first, and text between them untouched.
        assert_eq!(
            redact_credentials("a https://u:p@h1/x then https://tok@h2/y done"),
            "a https://***@h1/x then https://***@h2/y done"
        );
        // `://` with no scheme is prose, not a URL: nothing is rewritten.
        assert_eq!(redact_credentials("see ://u@h"), "see ://u@h");
        // A trailing authority with no host still yields the marker, so the
        // credential cannot survive a malformed URL.
        assert_eq!(redact_credentials("https://u:pw@"), "https://***@");
    }

    #[test]
    fn describe_git_push_invocation_redacts_a_credential_bearing_remote() {
        // The description is what the client renders as the call's header, so a
        // token in the remote must not survive into it.
        let args = GitPushArgs {
            repo_path: None,
            remote: "https://user:tok@example.com/owner/repo.git".into(),
            branch: Some("main".into()),
            set_upstream: None,
            force_with_lease: None,
            dry_run: None,
        };
        let described = describe_git_push_invocation(&args);
        assert!(!described.contains("tok"), "{described}");
        assert!(
            described.contains("Pushing to `https://***@example.com/owner/repo.git`."),
            "{described}"
        );
        assert!(described.contains("Branch: `main`."), "{described}");
    }
}
