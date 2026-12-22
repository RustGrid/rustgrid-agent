//! Starting a run from an existing pull request branch or an attached patch.
//!
//! RustGrid puts a server-controlled `starting_point` in the run's metadata and
//! assigns such a run only to a worker that advertises [`CAPABILITY`]. The run
//! then continues on that branch, starts with that patch committed, or both: the
//! branch is checked out and the patch applied on top. A run without a
//! `starting_point` is unaffected.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    attachments::{PatchAttachment, safe_filename},
    command,
    execution::short_sha,
    git::{Repo, github_environment},
    github_retry::GitHubFailure,
    run_error::{RunFailure, StartCommitProblem, human_list},
    workspace::git_hooks_disabled,
};

/// Advertised in the worker heartbeat; RustGrid sends `starting_point` only to
/// workers that advertise it.
pub const CAPABILITY: &str = "run_starting_point";

/// The run metadata key RustGrid sets.
pub const METADATA_KEY: &str = "starting_point";

/// Advertised in the worker heartbeat: this worker checks out a run's
/// `execution_policy.start_commit` exactly, so RustGrid hands it a guarded
/// recovery pinned to its reviewed commit. A worker without it would start
/// from the branch's head, so RustGrid never sends it such a run.
pub const START_COMMIT_CAPABILITY: &str = "run_start_commit";

/// The execution policy key naming the commit the run starts from.
pub const START_COMMIT_POLICY_KEY: &str = "start_commit";

/// Whether `commit` is a full commit id as RustGrid sends it: 40 lower-case
/// hexadecimal digits.
pub fn is_full_commit(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Where the prepared starting point is recorded, inside the clone's `.git`, so
/// a resumed attempt of the same run does not fetch or apply it again.
const RECORD_FILE: &str = ".git/rustgrid-agent/starting-point.json";
const PATCH_DIRECTORY: &str = ".git/rustgrid-agent/starting-point";
const MAX_GIT_ERROR_CHARS: usize = 2_000;

/// What RustGrid asked the run to start from.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StartingPoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_attachment_id: Option<String>,
    /// The commit a guarded recovery is pinned to (ADD-689), which RustGrid
    /// also names in the hashed `execution_policy.start_commit`. RustGrid
    /// puts it here, where a worker that predates it refuses the whole
    /// starting point, and where a RustGrid release that predates it passes
    /// it on unchanged while leaving it out of the policy: a manifest that
    /// names it in one place but not the other is refused
    /// ([`crate::manifest::ExecutionManifest::start_commit`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

impl StartingPoint {
    /// Reads and checks `starting_point` from run metadata. `None` when the
    /// metadata has none (or it is `null`).
    pub fn from_metadata(metadata: &serde_json::Value) -> Result<Option<Self>> {
        let value = match metadata.get(METADATA_KEY) {
            None | Some(serde_json::Value::Null) => return Ok(None),
            Some(value) => value,
        };
        let starting_point: Self = serde_json::from_value(value.clone()).with_context(|| {
            format!("execution manifest metadata.{METADATA_KEY} is invalid; it accepts only branch, patch_attachment_id and commit")
        })?;
        starting_point.validate()?;
        Ok(Some(starting_point))
    }

    fn validate(&self) -> Result<()> {
        if self.branch.is_none() && self.patch_attachment_id.is_none() {
            bail!(
                "execution manifest metadata.{METADATA_KEY} must name a branch, a patch_attachment_id, or both"
            );
        }
        if let Some(branch) = &self.branch
            && !is_valid_branch_name(branch)
        {
            bail!("execution manifest metadata.{METADATA_KEY}.branch is not a valid branch name");
        }
        if let Some(id) = &self.patch_attachment_id
            && uuid::Uuid::parse_str(id).is_err()
        {
            bail!("execution manifest metadata.{METADATA_KEY}.patch_attachment_id must be a UUID");
        }
        if let Some(commit) = &self.commit {
            if !is_full_commit(commit) {
                bail!(
                    "execution manifest metadata.{METADATA_KEY}.commit must be a full lower-case commit id"
                );
            }
            if self.branch.is_none() {
                bail!(
                    "execution manifest metadata.{METADATA_KEY}.commit needs a branch to check it out on"
                );
            }
        }
        Ok(())
    }

    /// A short description of the request, before anything is fetched.
    pub fn describe_request(&self) -> String {
        match (&self.branch, &self.patch_attachment_id) {
            (Some(branch), Some(patch)) => {
                format!("branch `{branch}` with patch attachment {patch} on top")
            }
            (Some(branch), None) => format!("branch `{branch}`"),
            (None, Some(patch)) => format!("patch attachment {patch}"),
            (None, None) => "nothing".to_owned(),
        }
    }
}

/// Refuses `branch` when it is the repository's default branch. The server
/// already refuses that; the worker checks again before checking out and
/// before every push.
pub fn ensure_not_default_branch(branch: &str, default_branch: &str) -> Result<()> {
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    if branch.eq_ignore_ascii_case(default_branch) || branch.eq_ignore_ascii_case("HEAD") {
        return Err(RunFailure::PolicyViolation {
            detail: format!(
                "refusing to work on or push to the repository's default branch {default_branch}"
            ),
        }
        .into());
    }
    Ok(())
}

/// A conservative subset of `git check-ref-format --branch`. It also refuses
/// `+`, which forces a push when it leads a refspec.
fn is_valid_branch_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "@"
        && name != "HEAD"
        && !name.starts_with('-')
        && !name.starts_with('/')
        && !name.starts_with("refs/")
        && !name.ends_with('/')
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("@{")
        && !name.chars().any(|character| {
            character.is_ascii_control()
                || matches!(
                    character,
                    ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '+'
                )
        })
        && name
            .split('/')
            .all(|component| !component.starts_with('.') && !component.ends_with(".lock"))
}

/// What the run started from, once the worker prepared it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PreparedStartingPoint {
    pub requested: StartingPoint,
    /// The branch the run works and pushes on.
    pub branch: String,
    /// The fetched head of the requested branch, when the run continues one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_head: Option<String>,
    /// The commit RustGrid named and the run started from instead of the
    /// branch's head (a guarded recovery's reviewed commit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<AppliedPatch>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AppliedPatch {
    pub attachment_id: String,
    pub filename: String,
    pub sha256: String,
    /// The commit that holds the patch, made before the agent starts.
    pub commit: String,
    /// `git am` or `git apply --3way`.
    pub method: String,
}

impl PreparedStartingPoint {
    /// For run summaries: the branch and its head, and the patch and its sha256.
    pub fn describe(&self) -> String {
        let branch = match (self.start_commit.as_deref(), self.branch_head.as_deref()) {
            (Some(commit), Some(head)) if commit != head => Some(format!(
                "branch `{}` at the reviewed commit {} (the branch is at {})",
                self.branch,
                short_sha(commit),
                short_sha(head)
            )),
            (Some(commit), _) => Some(format!(
                "branch `{}` at the reviewed commit {}",
                self.branch,
                short_sha(commit)
            )),
            (None, head) => {
                head.map(|head| format!("branch `{}` at {}", self.branch, short_sha(head)))
            }
        };
        let patch = self
            .patch
            .as_ref()
            .map(|patch| format!("patch `{}` (sha256 {})", patch.filename, patch.sha256));
        match (branch, patch) {
            (Some(branch), Some(patch)) => format!("{branch} with {patch} applied on top"),
            (Some(branch), None) => branch,
            (None, Some(patch)) => patch,
            (None, None) => format!("branch `{}`", self.branch),
        }
    }

    /// The commit the run's work starts from on the branch, which publication
    /// reconciles the branch from: the start commit when RustGrid pinned one,
    /// else the branch head the worker fetched. Commits pushed to the branch
    /// after it are kept, as concurrent work is.
    pub fn continued_head(&self) -> Option<String> {
        self.start_commit
            .clone()
            .or_else(|| self.branch_head.clone())
    }

    /// Tells the agent it continues existing work.
    pub fn prompt_section(&self) -> String {
        let mut section = format!(
            "\n\n## Starting point\n\nThis run continues existing work. It started from {}, and the checked-out branch `{}` already contains that work.",
            self.describe(),
            self.branch
        );
        if let Some(patch) = &self.patch {
            section.push_str(&format!(
                " The worker committed the patch as {} before you started.",
                short_sha(&patch.commit)
            ));
        }
        section.push_str(
            " Build on it instead of starting over: change only what the ticket and its latest comments still ask for. The worker publishes to the same branch, so an existing pull request is updated.\n",
        );
        section
    }

    /// The pull request body section; see [`with_pull_request_section`].
    pub fn pull_request_section(&self) -> String {
        format!(
            "{SECTION_START}\n### Starting point\n\nThis run started from {}.\n{SECTION_END}\n",
            self.describe()
        )
    }
}

const SECTION_START: &str = "<!-- rustgrid-agent:starting-point -->";
const SECTION_END: &str = "<!-- /rustgrid-agent:starting-point -->";

/// `body` with its starting-point section replaced by `section`, or with
/// `section` appended when it has none.
pub fn with_pull_request_section(body: &str, section: &str) -> String {
    if let Some(start) = body.find(SECTION_START)
        && let Some(end) = body[start..].find(SECTION_END)
    {
        let end = start + end + SECTION_END.len();
        let rest = body[end..].strip_prefix('\n').unwrap_or(&body[end..]);
        return format!("{}{section}{rest}", &body[..start]);
    }
    let separator = match body {
        "" => "",
        body if body.ends_with("\n\n") => "",
        body if body.ends_with('\n') => "\n",
        _ => "\n\n",
    };
    format!("{body}{separator}{section}")
}

/// The outcome of [`prepare`].
#[derive(Debug)]
pub struct Prepared {
    pub record: PreparedStartingPoint,
    /// The starting point was prepared by an earlier attempt of this run.
    pub resumed: bool,
}

/// What the run starts from: the requested starting point and, for a guarded
/// recovery, the commit RustGrid pinned it to.
#[derive(Clone, Copy, Debug)]
pub struct StartRequest<'a> {
    pub requested: &'a StartingPoint,
    /// `execution_policy.start_commit`: the branch is checked out at exactly
    /// this commit, not at its head.
    pub start_commit: Option<&'a str>,
}

/// Checks out the run's branch at its starting point and commits the patch.
///
/// For a branch, `fetch_branch` fetches it and returns its head, and `branch`
/// must be that branch. With a start commit the branch is checked out at that
/// commit instead of its head, once [`ensure_start_commit`] found it on the
/// branch (`fetch_commit` fetches it by id when it is not); `HEAD` is verified
/// before anything else happens. Otherwise `branch` is the run's own branch,
/// created from `base_branch`. Setup that an earlier attempt finished is
/// reused; setup it did not finish is redone from the start.
#[allow(clippy::too_many_arguments)]
pub fn prepare(
    repo: &Repo,
    start: StartRequest<'_>,
    branch: &str,
    base_branch: &str,
    patch_message: &str,
    fetch_branch: impl FnOnce(&str) -> Result<String>,
    fetch_commit: impl FnOnce(&str) -> Result<()>,
    download_patch: impl FnOnce(&str) -> Result<PatchAttachment>,
) -> Result<Prepared> {
    let requested = start.requested;
    ensure_not_default_branch(branch, base_branch)?;
    if let Some(requested_branch) = &requested.branch
        && requested_branch != branch
    {
        bail!("the run's branch {branch} is not the requested starting branch {requested_branch}");
    }
    if start.start_commit.is_some() && requested.branch.is_none() {
        bail!("a start commit needs a starting branch to check it out on");
    }
    if let Some(record) = read_record(repo)?
        && record.requested == *requested
        && record.start_commit.as_deref() == start.start_commit
        && record.branch == branch
        && repo.local_branch_exists(branch)?
    {
        command::checked(
            "git",
            [
                "-c",
                git_hooks_disabled(),
                "switch",
                "--discard-changes",
                branch,
            ],
            &repo.root,
        )?;
        return Ok(Prepared {
            record,
            resumed: true,
        });
    }
    remove_record(repo)?;
    abort_patch_in_progress(repo);

    let branch_head = match &requested.branch {
        Some(requested_branch) => Some(fetch_branch(requested_branch)?),
        None => None,
    };
    if let (Some(commit), Some(head)) = (start.start_commit, branch_head.as_deref()) {
        ensure_start_commit(repo, commit, head, branch, fetch_commit)?;
    }
    let start_ref = start
        .start_commit
        .or(branch_head.as_deref())
        .unwrap_or(base_branch);
    command::checked(
        "git",
        [
            "-c",
            git_hooks_disabled(),
            "switch",
            "--discard-changes",
            "--no-track",
            "--force-create",
            branch,
            start_ref,
        ],
        &repo.root,
    )?;
    if let Some(commit) = start.start_commit {
        let head = command::checked("git", ["rev-parse", "HEAD"], &repo.root)?;
        if head != commit {
            return Err(RunFailure::Invariant {
                detail: format!(
                    "branch {branch} was checked out at {head}, not at the start commit {commit}"
                ),
            }
            .into());
        }
    }
    let start_commit = start.start_commit.map(str::to_owned);
    let start = start_ref;

    let patch = match &requested.patch_attachment_id {
        Some(attachment_id) => {
            let attachment = download_patch(attachment_id)?;
            let sha256 = hex::encode(Sha256::digest(&attachment.bytes));
            let path = write_patch(repo, &attachment)?;
            let applied =
                apply_patch(repo, &path, patch_message).map_err(|error| match error
                    .downcast::<PatchDoesNotApply>(
                ) {
                    Ok(failure) => RunFailure::HumanIntervention {
                        action: failure.action(&attachment.filename, branch, start),
                    }
                    .into(),
                    Err(error) => error,
                })?;
            Some(AppliedPatch {
                attachment_id: attachment_id.clone(),
                filename: attachment.filename,
                sha256,
                commit: applied.commit,
                method: applied.method.to_owned(),
            })
        }
        None => None,
    };
    let record = PreparedStartingPoint {
        requested: requested.clone(),
        branch: branch.to_owned(),
        branch_head,
        start_commit,
        patch,
    };
    write_record(repo, &record)?;
    Ok(Prepared {
        record,
        resumed: false,
    })
}

/// Fetches `branch` from origin and returns its head. A branch that does not
/// exist stops the run for a person rather than falling back to the default.
pub fn fetch_branch(
    repo: &Repo,
    branch: &str,
    github_token: &str,
    web_base_url: &str,
) -> Result<String> {
    if repo
        .remote_branch_head(branch, github_token, web_base_url)?
        .is_none()
    {
        return Err(RunFailure::HumanIntervention {
            action: format!(
                "the run should start from branch {branch}, but the repository has no such branch. Restore the branch or start the run without it."
            ),
        }
        .into());
    }
    let local_ref = format!("refs/rustgrid-agent/starting-point/{branch}");
    let fetch = command::capture_with_env(
        "git",
        [
            "fetch",
            "--no-tags",
            "origin",
            &format!("+refs/heads/{branch}:{local_ref}"),
        ],
        &repo.root,
        github_environment(github_token, web_base_url),
    )?;
    if !fetch.status.success() {
        return Err(GitHubFailure::git("git fetch", fetch.status, &fetch.stderr).into());
    }
    command::checked(
        "git",
        ["rev-parse", "--verify", &format!("{local_ref}^{{commit}}")],
        &repo.root,
    )
}

/// Checks that `commit` is on the run's branch, whose fetched head is `head`,
/// before anything is checked out: the commit itself or one of its
/// ancestors, so a branch that moved on from it is fine. When the branch's
/// history does not hold it, `fetch_commit` fetches it by id to tell a
/// rewritten branch (the commit exists elsewhere) from one the worker cannot
/// reach. Either ends the run with [`RunFailure::StartCommitUnavailable`];
/// GitHub being unavailable is reported as such.
pub fn ensure_start_commit(
    repo: &Repo,
    commit: &str,
    head: &str,
    branch: &str,
    fetch_commit: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    if has_commit(repo, commit)? && is_ancestor(repo, commit, head)? {
        return Ok(());
    }
    let unavailable = |problem| RunFailure::StartCommitUnavailable {
        commit: commit.to_owned(),
        branch: branch.to_owned(),
        problem,
    };
    if !has_commit(repo, commit)? {
        if let Err(error) = fetch_commit(commit) {
            // GitHub being down says nothing about the commit.
            if error
                .downcast_ref::<crate::github_retry::GitHubUnavailable>()
                .is_some()
                || crate::github_retry::is_transient(&error)
            {
                return Err(error);
            }
            eprintln!("[warning] could not fetch the start commit {commit}: {error:#}");
            return Err(unavailable(StartCommitProblem::Unreachable).into());
        }
        if !has_commit(repo, commit)? {
            return Err(unavailable(StartCommitProblem::Unreachable).into());
        }
    }
    Err(unavailable(StartCommitProblem::NotOnBranch).into())
}

fn has_commit(repo: &Repo, commit: &str) -> Result<bool> {
    Ok(command::capture(
        "git",
        ["cat-file", "-e", &format!("{commit}^{{commit}}")],
        &repo.root,
    )?
    .status
    .success())
}

fn is_ancestor(repo: &Repo, commit: &str, head: &str) -> Result<bool> {
    let output = command::capture(
        "git",
        ["merge-base", "--is-ancestor", commit, head],
        &repo.root,
    )?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git merge-base --is-ancestor failed: {}",
            bounded(&output.stderr)
        ),
    }
}

/// Fetches `commit` from origin by its id into a ref of the worker's own, so
/// a commit no branch holds can still be told apart from a missing one.
pub fn fetch_commit(
    repo: &Repo,
    commit: &str,
    github_token: &str,
    web_base_url: &str,
) -> Result<()> {
    let fetch = command::capture_with_env(
        "git",
        [
            "fetch",
            "--no-tags",
            "origin",
            &format!("{commit}:refs/rustgrid-agent/start-commit"),
        ],
        &repo.root,
        github_environment(github_token, web_base_url),
    )?;
    if !fetch.status.success() {
        return Err(GitHubFailure::git("git fetch", fetch.status, &fetch.stderr).into());
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub struct AppliedCommit {
    pub commit: String,
    pub method: &'static str,
}

/// A patch that applied neither with `git am` nor with `git apply --3way`.
/// The branch is reset to where it was.
#[derive(Debug)]
pub struct PatchDoesNotApply {
    pub conflicted_files: Vec<String>,
    pub error: String,
}

impl PatchDoesNotApply {
    fn action(&self, filename: &str, branch: &str, start: &str) -> String {
        let files = if self.conflicted_files.is_empty() {
            String::new()
        } else {
            format!(
                " Conflicting files: {}.",
                human_list(&self.conflicted_files)
            )
        };
        format!(
            "the patch {filename} does not apply on top of {start} (branch {branch}).{files} Git said: {} Update the patch so it applies, or start the run from a different branch, and run the ticket again.",
            self.error
        )
    }
}

impl std::fmt::Display for PatchDoesNotApply {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "the patch does not apply: {}", self.error)
    }
}

impl std::error::Error for PatchDoesNotApply {}

/// Applies the patch at `path` and commits it: `git am` first, which keeps the
/// patch's own message and author, then `git apply --3way`, committed with
/// `message`. A patch that applies with neither fails with [`PatchDoesNotApply`].
pub fn apply_patch(repo: &Repo, path: &Path, message: &str) -> Result<AppliedCommit> {
    let head = command::checked("git", ["rev-parse", "HEAD"], &repo.root)?;
    let path = path.to_str().context("patch path is not UTF-8")?;
    let am = command::capture(
        "git",
        ["-c", git_hooks_disabled(), "am", "--quiet", "--", path],
        &repo.root,
    )?;
    if am.status.success() {
        let commit = command::checked("git", ["rev-parse", "HEAD"], &repo.root)?;
        if commit != head {
            return Ok(AppliedCommit {
                commit,
                method: "git am",
            });
        }
    }
    abort_patch_in_progress(repo);
    reset_to(repo, &head)?;

    let apply = command::capture(
        "git",
        ["-c", git_hooks_disabled(), "apply", "--3way", "--", path],
        &repo.root,
    )?;
    if !apply.status.success() {
        let mut conflicted_files = repo.conflicted_paths().unwrap_or_default();
        for file in files_named_in_apply_errors(&apply.stderr) {
            if !conflicted_files.contains(&file) {
                conflicted_files.push(file);
            }
        }
        let error = bounded(&crate::git::without_git_hints(
            [apply.stderr.trim(), apply.stdout.trim()]
                .into_iter()
                .find(|output| !output.is_empty())
                .unwrap_or("git apply --3way failed without output"),
        ));
        reset_to(repo, &head)?;
        return Err(PatchDoesNotApply {
            conflicted_files,
            error,
        }
        .into());
    }
    let staged = command::capture(
        "git",
        ["diff", "--cached", "--quiet", "--exit-code"],
        &repo.root,
    )?;
    if staged.status.success() {
        reset_to(repo, &head)?;
        return Err(PatchDoesNotApply {
            conflicted_files: Vec::new(),
            error: "the patch changes nothing on this branch".to_owned(),
        }
        .into());
    }
    command::checked(
        "git",
        [
            "-c",
            git_hooks_disabled(),
            "commit",
            "--quiet",
            "-m",
            message,
        ],
        &repo.root,
    )?;
    Ok(AppliedCommit {
        commit: command::checked("git", ["rev-parse", "HEAD"], &repo.root)?,
        method: "git apply --3way",
    })
}

/// Paths named by `git apply` errors such as `error: patch failed: a.txt:3`
/// and `error: a.txt: patch does not apply`.
fn files_named_in_apply_errors(stderr: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in stderr.lines() {
        let Some(rest) = line.trim().strip_prefix("error: ") else {
            continue;
        };
        let file = if let Some(location) = rest.strip_prefix("patch failed: ") {
            location.rsplit_once(':').map(|(file, _)| file)
        } else {
            [
                ": patch does not apply",
                ": does not exist in index",
                ": already exists in working directory",
                ": does not match index",
            ]
            .iter()
            .find_map(|suffix| rest.strip_suffix(suffix))
        };
        if let Some(file) = file.map(str::trim).filter(|file| !file.is_empty())
            && !files.iter().any(|known| known == file)
        {
            files.push(file.to_owned());
        }
    }
    files
}

fn bounded(value: &str) -> String {
    let value = value.trim();
    if value.chars().count() <= MAX_GIT_ERROR_CHARS {
        return value.to_owned();
    }
    let truncated = value.chars().take(MAX_GIT_ERROR_CHARS).collect::<String>();
    format!("{truncated}…")
}

fn reset_to(repo: &Repo, commit: &str) -> Result<()> {
    command::checked(
        "git",
        [
            "-c",
            git_hooks_disabled(),
            "reset",
            "--quiet",
            "--hard",
            commit,
        ],
        &repo.root,
    )?;
    Ok(())
}

fn abort_patch_in_progress(repo: &Repo) {
    if repo.root.join(".git/rebase-apply").exists() {
        let _ = command::capture(
            "git",
            ["-c", git_hooks_disabled(), "am", "--abort"],
            &repo.root,
        );
    }
}

fn write_patch(repo: &Repo, attachment: &PatchAttachment) -> Result<PathBuf> {
    let directory = repo.root.join(PATCH_DIRECTORY);
    fs::create_dir_all(&directory)
        .with_context(|| format!("could not create {}", directory.display()))?;
    let path = directory.join(safe_filename(&attachment.filename));
    fs::write(&path, &attachment.bytes)
        .with_context(|| format!("could not stage the starting patch {}", path.display()))?;
    Ok(path)
}

fn read_record(repo: &Repo) -> Result<Option<PreparedStartingPoint>> {
    let path = repo.root.join(RECORD_FILE);
    match fs::read(&path) {
        // An unreadable record means setup did not finish; it is redone.
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn write_record(repo: &Repo, record: &PreparedStartingPoint) -> Result<()> {
    let path = repo.root.join(RECORD_FILE);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(record)?)
        .with_context(|| format!("could not write {}", temporary.display()))?;
    fs::rename(&temporary, &path).with_context(|| format!("could not write {}", path.display()))
}

fn remove_record(repo: &Repo) -> Result<()> {
    let path = repo.root.join(RECORD_FILE);
    match fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("could not remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PATCH_ID: &str = "7f1c2a0e-3b4d-4c5e-8f60-718293a4b5c6";

    /// [`prepare`] for a run that names no start commit.
    fn prepare_unpinned(
        repo: &Repo,
        requested: &StartingPoint,
        branch: &str,
        base_branch: &str,
        patch_message: &str,
        fetch_branch: impl FnOnce(&str) -> Result<String>,
        download_patch: impl FnOnce(&str) -> Result<PatchAttachment>,
    ) -> Result<Prepared> {
        prepare(
            repo,
            StartRequest {
                requested,
                start_commit: None,
            },
            branch,
            base_branch,
            patch_message,
            fetch_branch,
            |_| unreachable!("no start commit is fetched"),
            download_patch,
        )
    }

    #[test]
    fn parses_a_branch_a_patch_or_both_from_run_metadata() {
        assert_eq!(StartingPoint::from_metadata(&json!({})).unwrap(), None);
        assert_eq!(
            StartingPoint::from_metadata(&json!({"starting_point": null})).unwrap(),
            None
        );
        assert_eq!(
            StartingPoint::from_metadata(&json!({"starting_point": {"branch": "agent/rg-1-fix"}}))
                .unwrap(),
            Some(StartingPoint {
                branch: Some("agent/rg-1-fix".into()),
                patch_attachment_id: None,
                commit: None,
            })
        );
        assert_eq!(
            StartingPoint::from_metadata(&json!({
                "starting_point": {"branch": "agent/rg-1-fix", "patch_attachment_id": PATCH_ID}
            }))
            .unwrap()
            .unwrap()
            .patch_attachment_id
            .as_deref(),
            Some(PATCH_ID)
        );
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_values() {
        for starting_point in [
            json!({"branch": "agent/x", "sha": "abc"}),
            json!({}),
            json!("agent/x"),
            json!({"branch": 7}),
            json!({"branch": ""}),
            json!({"branch": "-delete"}),
            json!({"branch": "a..b"}),
            json!({"branch": "a b"}),
            json!({"branch": "feature/"}),
            json!({"branch": "x.lock"}),
            json!({"branch": "refs/heads/x"}),
            json!({"branch": "HEAD"}),
            json!({"branch": "+agent/x"}),
            json!({"branch": "agent/x:main"}),
            json!({"branch": "--upload-pack=touch /tmp/x"}),
            json!({"patch_attachment_id": "not-a-uuid"}),
        ] {
            assert!(
                StartingPoint::from_metadata(&json!({"starting_point": starting_point})).is_err(),
                "{starting_point}"
            );
        }
    }

    #[test]
    fn the_default_branch_is_never_a_working_branch() {
        for branch in ["main", "MAIN", "refs/heads/main", "HEAD"] {
            let error = ensure_not_default_branch(branch, "main").unwrap_err();
            assert!(matches!(
                error.downcast_ref::<RunFailure>(),
                Some(RunFailure::PolicyViolation { .. })
            ));
        }
        ensure_not_default_branch("agent/rg-1-fix", "main").unwrap();
        ensure_not_default_branch("main-fix", "main").unwrap();
    }

    #[test]
    fn describes_what_the_run_started_from() {
        let record = PreparedStartingPoint {
            requested: StartingPoint::default(),
            branch: "agent/rg-1-fix".into(),
            branch_head: Some("0123456789abcdef0123456789abcdef01234567".into()),
            start_commit: None,
            patch: Some(AppliedPatch {
                attachment_id: PATCH_ID.into(),
                filename: "fix.patch".into(),
                sha256: "ab".repeat(32),
                commit: "fedcba9876543210fedcba9876543210fedcba98".into(),
                method: "git am".into(),
            }),
        };
        let description = record.describe();
        assert!(description.contains("branch `agent/rg-1-fix` at 0123456"));
        assert!(description.contains(&format!("patch `fix.patch` (sha256 {})", "ab".repeat(32))));
        assert!(record.prompt_section().contains("## Starting point"));
    }

    #[test]
    fn the_pull_request_section_is_appended_once_and_then_replaced() {
        let first = "<!-- rustgrid-agent:starting-point -->\n### Starting point\n\nThis run started from branch `a` at 1111111.\n<!-- /rustgrid-agent:starting-point -->\n";
        let second = first.replace("1111111", "2222222");
        let body = with_pull_request_section("Fixes the thing.", first);
        assert_eq!(body, format!("Fixes the thing.\n\n{first}"));
        let body = format!("{body}\nReviewer notes.\n");
        let updated = with_pull_request_section(&body, &second);
        assert_eq!(
            updated,
            format!("Fixes the thing.\n\n{second}\nReviewer notes.\n")
        );
        assert_eq!(with_pull_request_section("", first), first);
    }

    #[test]
    fn names_the_files_in_git_apply_errors() {
        let stderr = "error: patch failed: src/lib.rs:12\nerror: src/lib.rs: patch does not apply\nerror: docs/a.md: does not exist in index\nhint: use --3way\n";
        assert_eq!(
            files_named_in_apply_errors(stderr),
            vec!["src/lib.rs".to_owned(), "docs/a.md".to_owned()]
        );
    }

    // Temporary git repositories.

    fn git(root: &Path, args: &[&str]) -> String {
        command::checked("git", args, root).unwrap()
    }

    fn configure_identity(root: &Path) {
        git(root, &["config", "user.email", "agent@example.com"]);
        git(root, &["config", "user.name", "Agent Test"]);
    }

    fn commit_all(root: &Path, message: &str) -> String {
        git(root, &["add", "--all"]);
        git(root, &["commit", "--quiet", "-m", message]);
        git(root, &["rev-parse", "HEAD"])
    }

    fn numbered_lines(changed: &[(usize, &str)]) -> String {
        (1..=10)
            .map(|line| {
                changed
                    .iter()
                    .find(|(number, _)| *number == line)
                    .map_or_else(|| format!("line {line}\n"), |(_, text)| format!("{text}\n"))
            })
            .collect()
    }

    /// A bare remote whose `main` has `file.txt`, and a working clone of it.
    fn repository(directory: &Path) -> (Repo, PathBuf) {
        let remote = directory.join("remote.git");
        let seed = directory.join("seed");
        git(
            directory,
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                remote.to_str().unwrap(),
            ],
        );
        git(
            directory,
            &[
                "init",
                "--quiet",
                "--initial-branch=main",
                seed.to_str().unwrap(),
            ],
        );
        configure_identity(&seed);
        fs::write(seed.join("file.txt"), numbered_lines(&[])).unwrap();
        commit_all(&seed, "initial");
        git(
            &seed,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&seed, &["push", "--quiet", "origin", "main"]);
        (Repo { root: seed }, remote)
    }

    /// A single-branch clone of `main`, as the worker makes.
    fn worker_clone(remote: &Path, target: &Path) -> Repo {
        git(
            target.parent().unwrap(),
            &[
                "clone",
                "--quiet",
                "--branch",
                "main",
                "--single-branch",
                remote.to_str().unwrap(),
                target.to_str().unwrap(),
            ],
        );
        configure_identity(target);
        Repo {
            root: target.to_owned(),
        }
    }

    /// A `git format-patch` mailbox that changes line 2 of `file.txt` on `main`.
    fn mailbox_patch(seed: &Repo) -> Vec<u8> {
        git(
            &seed.root,
            &["switch", "--quiet", "-c", "patch-source", "main"],
        );
        fs::write(
            seed.root.join("file.txt"),
            numbered_lines(&[(2, "line 2 from the patch")]),
        )
        .unwrap();
        commit_all(&seed.root, "Change line 2");
        let patch = git(&seed.root, &["format-patch", "-1", "--stdout"]);
        git(&seed.root, &["switch", "--quiet", "main"]);
        format!("{patch}\n").into_bytes()
    }

    fn write_file(directory: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = directory.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn a_mailbox_patch_applies_with_git_am() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let patch = mailbox_patch(&seed);
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let path = write_file(directory.path(), "fix.patch", &patch);

        let applied = apply_patch(&repo, &path, "RG-1: apply starting patch").unwrap();

        assert_eq!(applied.method, "git am");
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), applied.commit);
        assert_eq!(
            git(&repo.root, &["log", "-1", "--format=%s"]),
            "Change line 2"
        );
        assert!(
            fs::read_to_string(repo.root.join("file.txt"))
                .unwrap()
                .contains("line 2 from the patch")
        );
    }

    #[test]
    fn a_patch_that_needs_a_merge_falls_back_to_a_three_way_apply() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let patch = mailbox_patch(&seed);
        // Line 5 is in the patch's context, so it no longer applies as is, but
        // a three-way merge combines the two changes.
        fs::write(
            seed.root.join("file.txt"),
            numbered_lines(&[(5, "line 5 changed on main")]),
        )
        .unwrap();
        commit_all(&seed.root, "Change line 5");
        git(&seed.root, &["push", "--quiet", "origin", "main"]);
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let head = git(&repo.root, &["rev-parse", "HEAD"]);
        let path = write_file(directory.path(), "fix.patch", &patch);

        let applied = apply_patch(&repo, &path, "RG-1: apply starting patch").unwrap();

        assert_eq!(applied.method, "git apply --3way");
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD~1"]), head);
        assert_eq!(
            git(&repo.root, &["log", "-1", "--format=%s"]),
            "RG-1: apply starting patch"
        );
        assert_eq!(
            fs::read_to_string(repo.root.join("file.txt")).unwrap(),
            numbered_lines(&[(2, "line 2 from the patch"), (5, "line 5 changed on main")])
        );
        assert!(repo.dirty_paths().unwrap().is_empty());
        assert!(!repo.root.join(".git/rebase-apply").exists());
    }

    #[test]
    fn a_plain_diff_applies_with_the_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let (_, remote) = repository(directory.path());
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        fs::write(
            repo.root.join("file.txt"),
            numbered_lines(&[(9, "line nine")]),
        )
        .unwrap();
        let diff = git(&repo.root, &["diff"]);
        git(&repo.root, &["checkout", "--", "file.txt"]);
        let path = write_file(directory.path(), "fix.diff", format!("{diff}\n").as_bytes());

        let applied = apply_patch(&repo, &path, "RG-1: apply starting patch").unwrap();

        assert_eq!(applied.method, "git apply --3way");
        assert!(
            fs::read_to_string(repo.root.join("file.txt"))
                .unwrap()
                .contains("line nine")
        );
    }

    #[test]
    fn a_conflicting_patch_stops_with_the_files_and_resets_the_branch() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let patch = mailbox_patch(&seed);
        fs::write(
            seed.root.join("file.txt"),
            numbered_lines(&[(2, "line 2 changed on main")]),
        )
        .unwrap();
        commit_all(&seed.root, "Change line 2 differently");
        git(&seed.root, &["push", "--quiet", "origin", "main"]);
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let head = git(&repo.root, &["rev-parse", "HEAD"]);
        let path = write_file(directory.path(), "fix.patch", &patch);

        let error = apply_patch(&repo, &path, "RG-1: apply starting patch").unwrap_err();

        let failure = error.downcast_ref::<PatchDoesNotApply>().unwrap();
        assert_eq!(failure.conflicted_files, vec!["file.txt".to_owned()]);
        assert!(!failure.error.is_empty());
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), head);
        assert!(repo.dirty_paths().unwrap().is_empty());
        assert!(!repo.root.join(".git/rebase-apply").exists());
    }

    #[test]
    fn a_patch_that_does_not_apply_stops_the_run_for_a_person() {
        let directory = tempfile::tempdir().unwrap();
        let (_, remote) = repository(directory.path());
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let head = git(&repo.root, &["rev-parse", "HEAD"]);
        let requested = StartingPoint {
            branch: None,
            patch_attachment_id: Some(PATCH_ID.into()),
            commit: None,
        };

        let error = prepare_unpinned(
            &repo,
            &requested,
            "agent/rg-1-fix",
            "main",
            "RG-1: apply starting patch",
            |_| unreachable!("no branch is fetched"),
            |_| {
                Ok(PatchAttachment {
                    filename: "broken.patch".into(),
                    bytes: b"--- a/missing.txt\n+++ b/missing.txt\n@@ -1 +1 @@\n-a\n+b\n".to_vec(),
                })
            },
        )
        .unwrap_err();

        let Some(RunFailure::HumanIntervention { action }) = error.downcast_ref::<RunFailure>()
        else {
            panic!("unexpected error: {error:#}");
        };
        assert!(action.contains("broken.patch"), "{action}");
        assert!(action.contains("missing.txt"), "{action}");
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), head);
        assert!(read_record(&repo).unwrap().is_none());
    }

    #[test]
    fn a_run_from_a_patch_starts_with_the_patch_committed() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let patch = mailbox_patch(&seed);
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let base = git(&repo.root, &["rev-parse", "HEAD"]);
        let requested = StartingPoint {
            branch: None,
            patch_attachment_id: Some(PATCH_ID.into()),
            commit: None,
        };
        let download = |id: &str| {
            assert_eq!(id, PATCH_ID);
            Ok(PatchAttachment {
                filename: "fix.patch".into(),
                bytes: patch.clone(),
            })
        };

        let prepared = prepare_unpinned(
            &repo,
            &requested,
            "agent/rg-1-fix",
            "main",
            "RG-1: apply starting patch",
            |_| unreachable!("no branch is fetched"),
            download,
        )
        .unwrap();

        assert!(!prepared.resumed);
        let applied = prepared.record.patch.clone().unwrap();
        assert_eq!(applied.sha256, hex::encode(Sha256::digest(&patch)));
        assert_eq!(
            git(&repo.root, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "agent/rg-1-fix"
        );
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), applied.commit);
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD~1"]), base);
        assert!(prepared.record.describe().contains("patch `fix.patch`"));

        // A resumed attempt of the same run reuses the committed patch.
        git(&repo.root, &["switch", "--quiet", "main"]);
        let resumed = prepare_unpinned(
            &repo,
            &requested,
            "agent/rg-1-fix",
            "main",
            "RG-1: apply starting patch",
            |_| unreachable!("no branch is fetched"),
            |_| unreachable!("the patch is not downloaded again"),
        )
        .unwrap();
        assert!(resumed.resumed);
        assert_eq!(resumed.record, prepared.record);
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), applied.commit);
    }

    /// Pushes a pull request branch `agent/rg-1-fix` with one commit.
    fn pull_request_branch(seed: &Repo) -> String {
        git(
            &seed.root,
            &["switch", "--quiet", "-c", "agent/rg-1-fix", "main"],
        );
        fs::write(seed.root.join("feature.txt"), "first try\n").unwrap();
        let head = commit_all(&seed.root, "RG-1: first try");
        git(&seed.root, &["push", "--quiet", "origin", "agent/rg-1-fix"]);
        git(&seed.root, &["switch", "--quiet", "main"]);
        head
    }

    fn remote_heads(remote: &Path) -> Vec<String> {
        git(
            remote,
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    #[test]
    fn a_run_from_a_branch_pushes_back_to_that_branch() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let pr_head = pull_request_branch(&seed);
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let requested = StartingPoint {
            branch: Some("agent/rg-1-fix".into()),
            patch_attachment_id: None,
            commit: None,
        };

        let prepared = prepare_unpinned(
            &repo,
            &requested,
            "agent/rg-1-fix",
            "main",
            "RG-1: apply starting patch",
            |branch| fetch_branch(&repo, branch, "token", "https://github.com"),
            |_| unreachable!("no patch is downloaded"),
        )
        .unwrap();
        assert_eq!(
            prepared.record.branch_head.as_deref(),
            Some(pr_head.as_str())
        );
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), pr_head);
        assert!(repo.root.join("feature.txt").is_file());

        // The agent continues on the branch.
        fs::write(repo.root.join("feature.txt"), "after review\n").unwrap();
        let commit = repo
            .commit_paths(&["feature.txt".into()], "RG-1: address review")
            .unwrap();
        let reconciled = repo
            .reconcile_remote_branch_from(
                "agent/rg-1-fix",
                &commit,
                Some(&pr_head),
                "token",
                "https://github.com",
            )
            .unwrap();
        assert_eq!(reconciled.commit, commit);
        let pushed = repo
            .push_with_lease(
                "agent/rg-1-fix",
                &commit,
                Some(&pr_head),
                "token",
                "https://github.com",
            )
            .unwrap();

        assert!(pushed);
        assert_eq!(git(&remote, &["rev-parse", "agent/rg-1-fix"]), commit);
        assert_eq!(git(&remote, &["rev-parse", "agent/rg-1-fix~1"]), pr_head);
        assert_eq!(
            remote_heads(&remote),
            vec![
                "refs/heads/agent/rg-1-fix".to_owned(),
                "refs/heads/main".to_owned()
            ]
        );
    }

    /// `repo` prepared from branch `agent/rg-1-fix` pinned to `commit`.
    fn prepare_pinned(repo: &Repo, commit: &str) -> Result<Prepared> {
        let requested = StartingPoint {
            branch: Some("agent/rg-1-fix".into()),
            patch_attachment_id: None,
            commit: Some(commit.into()),
        };
        prepare(
            repo,
            StartRequest {
                requested: &requested,
                start_commit: Some(commit),
            },
            "agent/rg-1-fix",
            "main",
            "RG-1: apply starting patch",
            |branch| fetch_branch(repo, branch, "token", "https://github.com"),
            |commit| fetch_commit(repo, commit, "token", "https://github.com"),
            |_| unreachable!("no patch is downloaded"),
        )
    }

    /// Pushes one more commit to `agent/rg-1-fix` and returns it.
    fn move_branch(seed: &Repo, file: &str) -> String {
        git(&seed.root, &["switch", "--quiet", "agent/rg-1-fix"]);
        fs::write(seed.root.join(file), "pushed after the review\n").unwrap();
        let head = commit_all(&seed.root, "RG-1: pushed after the review");
        git(
            &seed.root,
            &["push", "--quiet", "--force", "origin", "agent/rg-1-fix"],
        );
        git(&seed.root, &["switch", "--quiet", "main"]);
        head
    }

    /// The worker clone's state a failed start must leave as it was.
    fn clone_state(repo: &Repo) -> (String, String, Vec<String>, bool) {
        (
            git(&repo.root, &["rev-parse", "HEAD"]),
            git(&repo.root, &["rev-parse", "--abbrev-ref", "HEAD"]),
            git(
                &repo.root,
                &["for-each-ref", "--format=%(refname)", "refs/heads"],
            )
            .lines()
            .map(str::to_owned)
            .collect(),
            repo.dirty_paths().unwrap().is_empty(),
        )
    }

    #[test]
    fn a_pinned_run_starts_from_the_reviewed_commit_after_the_branch_moved() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let reviewed = pull_request_branch(&seed);
        let moved = move_branch(&seed, "later.txt");
        let repo = worker_clone(&remote, &directory.path().join("clone"));

        let prepared = prepare_pinned(&repo, &reviewed).unwrap();

        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), reviewed);
        assert_eq!(
            git(&repo.root, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "agent/rg-1-fix"
        );
        assert!(!repo.root.join("later.txt").exists());
        assert_eq!(
            prepared.record.start_commit.as_deref(),
            Some(reviewed.as_str())
        );
        assert_eq!(prepared.record.branch_head.as_deref(), Some(moved.as_str()));
        let description = prepared.record.describe();
        assert!(description.contains(&format!("reviewed commit {}", short_sha(&reviewed))));
        assert!(description.contains(&format!("the branch is at {}", short_sha(&moved))));

        // A resumed attempt reuses it; one pinned to another commit does not.
        git(&repo.root, &["switch", "--quiet", "main"]);
        let resumed = prepare_pinned(&repo, &reviewed).unwrap();
        assert!(resumed.resumed);
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), reviewed);
        let repinned = prepare_pinned(&repo, &moved).unwrap();
        assert!(!repinned.resumed);
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), moved);
    }

    #[test]
    fn publishing_a_pinned_run_keeps_the_commits_pushed_after_the_review() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let reviewed = pull_request_branch(&seed);
        let moved = move_branch(&seed, "later.txt");
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let prepared = prepare_pinned(&repo, &reviewed).unwrap();
        let continued = prepared.record.continued_head();
        assert_eq!(continued.as_deref(), Some(reviewed.as_str()));

        // The agent works from the reviewed commit, then the run publishes as
        // any run continuing a branch does: reconciled with the branch's head
        // and pushed with a lease on it.
        fs::write(repo.root.join("feature.txt"), "after review\n").unwrap();
        let commit = repo
            .commit_paths(&["feature.txt".into()], "RG-1: address review")
            .unwrap();
        let reconciled = repo
            .reconcile_remote_branch_from(
                "agent/rg-1-fix",
                &commit,
                continued.as_deref(),
                "token",
                "https://github.com",
            )
            .unwrap();
        repo.push_with_lease(
            "agent/rg-1-fix",
            &reconciled.commit,
            Some(&moved),
            "token",
            "https://github.com",
        )
        .unwrap();

        let pushed = git(&remote, &["rev-parse", "agent/rg-1-fix"]);
        assert_eq!(pushed, reconciled.commit);
        assert!(repo.contains_commit(&moved, &pushed).unwrap());
        assert!(repo.contains_commit(&reviewed, &pushed).unwrap());
        assert_eq!(
            git(&remote, &["show", &format!("{pushed}:feature.txt")]),
            "after review"
        );
    }

    #[test]
    fn a_commit_no_longer_on_the_rewritten_branch_stops_the_run_and_changes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let reviewed = pull_request_branch(&seed);
        // The reviewed commit survives on another branch, as GitHub keeps a
        // force-pushed commit fetchable by id, while the run's branch is
        // rewritten from main.
        git(
            &seed.root,
            &[
                "push",
                "--quiet",
                "origin",
                &format!("{reviewed}:refs/heads/keep"),
            ],
        );
        git(
            &seed.root,
            &["switch", "--quiet", "-C", "agent/rg-1-fix", "main"],
        );
        git(&seed.root, &["switch", "--quiet", "main"]);
        move_branch(&seed, "rewritten.txt");
        git(
            &remote,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let before = clone_state(&repo);
        let remote_before = remote_heads(&remote);

        let error = prepare_pinned(&repo, &reviewed).unwrap_err();

        let Some(RunFailure::StartCommitUnavailable {
            commit, problem, ..
        }) = error.downcast_ref::<RunFailure>()
        else {
            panic!("unexpected error: {error:#}");
        };
        assert_eq!(
            (commit.as_str(), *problem),
            (reviewed.as_str(), StartCommitProblem::NotOnBranch)
        );
        assert_eq!(clone_state(&repo), before);
        assert_eq!(remote_heads(&remote), remote_before);
        assert!(read_record(&repo).unwrap().is_none());
    }

    #[test]
    fn an_unreachable_start_commit_stops_the_run_and_changes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        pull_request_branch(&seed);
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let before = clone_state(&repo);
        let remote_before = remote_heads(&remote);
        let missing = "0123456789abcdef0123456789abcdef01234567";

        let error = prepare_pinned(&repo, missing).unwrap_err();

        let Some(failure @ RunFailure::StartCommitUnavailable { problem, .. }) =
            error.downcast_ref::<RunFailure>()
        else {
            panic!("unexpected error: {error:#}");
        };
        assert_eq!(*problem, StartCommitProblem::Unreachable);
        assert!(failure.to_string().contains(missing), "{failure}");
        assert_eq!(clone_state(&repo), before);
        assert_eq!(remote_heads(&remote), remote_before);
        assert!(read_record(&repo).unwrap().is_none());
    }

    #[test]
    fn concurrent_pushes_to_the_branch_keep_the_patch_commit() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let pr_head = pull_request_branch(&seed);
        let patch = mailbox_patch(&seed);
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let requested = StartingPoint {
            branch: Some("agent/rg-1-fix".into()),
            patch_attachment_id: Some(PATCH_ID.into()),
            commit: None,
        };
        let prepared = prepare_unpinned(
            &repo,
            &requested,
            "agent/rg-1-fix",
            "main",
            "RG-1: apply starting patch",
            |branch| fetch_branch(&repo, branch, "token", "https://github.com"),
            |_| {
                Ok(PatchAttachment {
                    filename: "fix.patch".into(),
                    bytes: patch.clone(),
                })
            },
        )
        .unwrap();
        let patch_commit = prepared.record.patch.clone().unwrap().commit;
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD~1"]), pr_head);
        assert!(prepared.record.describe().contains("applied on top"));

        fs::write(repo.root.join("agent.txt"), "agent work\n").unwrap();
        let commit = repo
            .commit_paths(&["agent.txt".into()], "RG-1: agent work")
            .unwrap();
        // Someone pushes to the pull request branch meanwhile.
        git(&seed.root, &["switch", "--quiet", "agent/rg-1-fix"]);
        fs::write(seed.root.join("reviewer.txt"), "reviewer fix\n").unwrap();
        let concurrent = commit_all(&seed.root, "Reviewer fix");
        git(&seed.root, &["push", "--quiet", "origin", "agent/rg-1-fix"]);

        // A stale lease never overwrites it.
        assert!(
            repo.push_with_lease(
                "agent/rg-1-fix",
                &commit,
                Some(&pr_head),
                "token",
                "https://github.com",
            )
            .unwrap_err()
            .downcast_ref::<crate::git::RemoteBranchMoved>()
            .is_some()
        );
        let reconciled = repo
            .reconcile_remote_branch_from(
                "agent/rg-1-fix",
                &commit,
                Some(&pr_head),
                "token",
                "https://github.com",
            )
            .unwrap();
        repo.push_with_lease(
            "agent/rg-1-fix",
            &reconciled.commit,
            Some(&concurrent),
            "token",
            "https://github.com",
        )
        .unwrap();

        let subjects = git(&remote, &["log", "--format=%s", "agent/rg-1-fix"]);
        assert_eq!(
            subjects.lines().take(4).collect::<Vec<_>>(),
            vec![
                "RG-1: agent work",
                "Change line 2",
                "Reviewer fix",
                "RG-1: first try"
            ]
        );
        assert_ne!(reconciled.commit, patch_commit);
    }

    #[test]
    fn the_default_branch_guard_uses_the_remote_head_and_exact_branch_heads() {
        let directory = tempfile::tempdir().unwrap();
        let (seed, remote) = repository(directory.path());
        let pr_head = pull_request_branch(&seed);
        // A branch whose name ends with the pull request branch's full ref.
        git(
            &seed.root,
            &[
                "push",
                "--quiet",
                "origin",
                "main:refs/heads/a/refs/heads/agent/rg-1-fix",
            ],
        );
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        assert_eq!(
            repo.remote_branch_head("agent/rg-1-fix", "token", "https://github.com")
                .unwrap()
                .as_deref(),
            Some(pr_head.as_str())
        );
        assert_eq!(
            repo.remote_default_branch("token", "https://github.com")
                .unwrap(),
            "main"
        );

        // The repository's default branch is whatever origin's HEAD names,
        // even when the manifest says otherwise.
        git(
            &remote,
            &["symbolic-ref", "HEAD", "refs/heads/agent/rg-1-fix"],
        );
        let default = repo
            .remote_default_branch("token", "https://github.com")
            .unwrap();
        assert_eq!(default, "agent/rg-1-fix");
        assert!(ensure_not_default_branch("agent/rg-1-fix", &default).is_err());
    }

    #[test]
    fn a_missing_branch_stops_the_run_for_a_person() {
        let directory = tempfile::tempdir().unwrap();
        let (_, remote) = repository(directory.path());
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let error = fetch_branch(&repo, "agent/gone", "token", "https://github.com").unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RunFailure>(),
            Some(RunFailure::HumanIntervention { .. })
        ));
    }

    #[test]
    fn preparation_refuses_the_default_branch() {
        let directory = tempfile::tempdir().unwrap();
        let (_, remote) = repository(directory.path());
        let repo = worker_clone(&remote, &directory.path().join("clone"));
        let requested = StartingPoint {
            branch: Some("main".into()),
            patch_attachment_id: None,
            commit: None,
        };
        let error = prepare_unpinned(
            &repo,
            &requested,
            "main",
            "main",
            "message",
            |_| unreachable!("the default branch is never fetched"),
            |_| unreachable!("no patch is downloaded"),
        )
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RunFailure>(),
            Some(RunFailure::PolicyViolation { .. })
        ));
    }
}
