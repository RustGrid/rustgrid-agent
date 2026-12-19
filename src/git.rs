use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};

use crate::{command, github_retry::GitHubFailure};

#[derive(Debug, Clone)]
pub struct Repo {
    pub root: PathBuf,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ReconciliationKind {
    Unchanged,
    RemoteAdvanced,
    Rebased,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ReconciledCommit {
    pub commit: String,
    pub kind: ReconciliationKind,
}

#[derive(Debug)]
pub struct RemoteBranchMoved {
    branch: String,
}

impl RemoteBranchMoved {
    pub(crate) fn new(branch: impl Into<String>) -> Self {
        Self {
            branch: branch.into(),
        }
    }

    pub(crate) fn branch(&self) -> &str {
        &self.branch
    }
}

impl std::fmt::Display for RemoteBranchMoved {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "remote branch {} changed during publication",
            self.branch
        )
    }
}

impl std::error::Error for RemoteBranchMoved {}

/// How rebasing the agent commits onto the latest base branch ended.
#[derive(Debug)]
pub enum BaseRebase {
    Reconciled(ReconciledCommit),
    /// The rebase stopped on conflicts and is still in progress, so they can be
    /// resolved in place. [`Repo::abort_rebase`] restores the agent commits.
    Conflicted(BaseConflict),
}

#[derive(Clone, Debug)]
pub struct BaseConflict {
    pub base_branch: String,
    /// The fetched latest base commit the agent commits are rebased onto.
    pub base_ref: String,
    pub merge_base: String,
    /// The agent commit before the rebase.
    pub original_commit: String,
    pub conflicted_files: Vec<String>,
    /// Git's full output, for diagnostics only.
    pub output: String,
}

impl ReconciledCommit {
    pub const fn requires_validation(&self) -> bool {
        !matches!(self.kind, ReconciliationKind::Unchanged)
    }
}

impl Repo {
    pub fn discover() -> Result<Self> {
        let cwd = std::env::current_dir().context("could not determine current directory")?;
        let root = command::checked("git", ["rev-parse", "--show-toplevel"], &cwd)
            .context("current directory is not inside a Git repository")?;
        Ok(Self {
            root: PathBuf::from(root),
        })
    }

    /// The commit the checkout is exactly at: `HEAD`, when no tracked or
    /// untracked path differs from it. `None` for a checkout with changes,
    /// whose contents no commit describes.
    pub fn clean_head(&self) -> Result<Option<String>> {
        if !self.dirty_paths()?.is_empty() {
            return Ok(None);
        }
        command::checked("git", ["rev-parse", "HEAD"], &self.root).map(Some)
    }

    pub fn dirty_paths(&self) -> Result<BTreeSet<String>> {
        let output = command::capture(
            "git",
            ["status", "--porcelain=v1", "-z", "--untracked-files=all"],
            &self.root,
        )?;
        if !output.status.success() {
            bail!(
                "git status exited with {}: {}",
                output.status,
                output.stderr
            );
        }
        Ok(parse_porcelain_z(output.stdout.as_bytes()))
    }

    pub fn ensure_safe(&self, allow_dirty: bool) -> Result<BTreeSet<String>> {
        let dirty = self.dirty_paths()?;
        if !dirty.is_empty() && !allow_dirty {
            bail!(
                "Git working tree is dirty; commit/stash changes or pass --allow-dirty\n  {}",
                dirty.iter().cloned().collect::<Vec<_>>().join("\n  ")
            );
        }
        Ok(dirty)
    }

    pub fn verify_origin(&self, owner: &str, name: &str) -> Result<()> {
        let remote = command::checked("git", ["remote", "get-url", "origin"], &self.root)
            .context("repository does not have an origin remote")?;
        let expected = format!("{owner}/{name}");
        let matches = remote_repository(&remote).is_some_and(|(remote_owner, remote_name)| {
            remote_owner.eq_ignore_ascii_case(owner) && remote_name.eq_ignore_ascii_case(name)
        });
        if !matches {
            bail!("claimed manifest repository {expected} does not match origin {remote}");
        }
        Ok(())
    }

    /// The branch prefix configured for this repository.
    pub fn branch_prefix(&self) -> String {
        branch_prefix(&self.root)
    }

    pub fn local_branch_exists(&self, branch: &str) -> Result<bool> {
        Ok(command::capture(
            "git",
            [
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
            &self.root,
        )?
        .status
        .success())
    }

    pub fn create_branch(&self, branch: &str, base: &str) -> Result<()> {
        if self.local_branch_exists(branch)? {
            bail!("local branch {branch} already exists");
        }
        command::checked(
            "git",
            ["-c", hooks_disabled(), "switch", "--create", branch, base],
            &self.root,
        )?;
        Ok(())
    }

    pub fn checkout_or_create_branch(&self, branch: &str, base: &str) -> Result<bool> {
        if self.local_branch_exists(branch)? {
            command::checked(
                "git",
                ["-c", hooks_disabled(), "switch", branch],
                &self.root,
            )?;
            return Ok(true);
        }
        self.create_branch(branch, base)?;
        Ok(false)
    }

    pub fn new_agent_paths(&self, baseline: &BTreeSet<String>) -> Result<Vec<String>> {
        let now = self.dirty_paths()?;
        Ok(now.difference(baseline).cloned().collect())
    }

    pub fn has_commit(&self, commit: &str) -> Result<bool> {
        Ok(command::capture(
            "git",
            ["cat-file", "-e", &format!("{commit}^{{commit}}")],
            &self.root,
        )?
        .status
        .success())
    }

    // Deployment identity policy is explicit: never invent or borrow a GitHub identity.
    // Operators must verify this account's email and deployment-team access first.
    fn commit_identity(&self) -> Result<Option<(String, String)>> {
        self.commit_identity_with(
            std::env::var("RUSTGRID_COMMIT_NAME").ok(),
            std::env::var("RUSTGRID_COMMIT_EMAIL").ok(),
        )
    }

    fn commit_identity_with(
        &self,
        worker_name: Option<String>,
        worker_email: Option<String>,
    ) -> Result<Option<(String, String)>> {
        if worker_name.is_some() || worker_email.is_some() {
            // Worker environment survives fresh run clones, unlike .git/config
            // on the source checkout. Partial overrides must not borrow a value.
            return validate_commit_identity(worker_name, worker_email);
        }
        let name = command::capture(
            "git",
            ["config", "--get", "rustgrid.commitName"],
            &self.root,
        )?
        .stdout;
        let email = command::capture(
            "git",
            ["config", "--get", "rustgrid.commitEmail"],
            &self.root,
        )?
        .stdout;
        validate_commit_identity(Some(name), Some(email))
    }

    // Rebases preserve each commit's author. Only the identity creating the
    // replacement commit changes, and unrelated child environment stays intact.
    fn committer_environment(
        &self,
        mut environment: Vec<(&'static str, String)>,
    ) -> Result<Vec<(&'static str, String)>> {
        if let Some((name, email)) = self.commit_identity()? {
            environment
                .retain(|(key, _)| !matches!(*key, "GIT_COMMITTER_NAME" | "GIT_COMMITTER_EMAIL"));
            environment.extend([("GIT_COMMITTER_NAME", name), ("GIT_COMMITTER_EMAIL", email)]);
        }
        Ok(environment)
    }

    fn validate_publication_identity(&self, commit: &str) -> Result<()> {
        if let Some((name, email)) = self.commit_identity()? {
            let actual = command::checked(
                "git",
                ["show", "-s", "--format=%an%n%ae%n%cn%n%ce", commit],
                &self.root,
            )?;
            if actual.trim() != format!("{name}\n{email}\n{name}\n{email}") {
                bail!(
                    "publication commit identity differs from the configured worker identity; recreate the commit with the configured verified deployment account before pushing"
                );
            }
        }
        Ok(())
    }

    pub fn commit_paths(&self, paths: &[String], message: &str) -> Result<String> {
        if paths.is_empty() {
            bail!("the coding agent produced no committable changes");
        }
        // A path that is neither on disk nor in the index was already removed
        // with `git rm`: its deletion is staged, and `git add` would refuse it
        // ("pathspec did not match any files").
        let mut index_args = ["--literal-pathspecs", "ls-files", "-z", "--cached", "--"]
            .map(str::to_owned)
            .to_vec();
        index_args.extend(paths.iter().cloned());
        let indexed = command::checked("git", index_args, &self.root)?;
        let indexed: BTreeSet<&str> = indexed.split('\0').filter(|p| !p.is_empty()).collect();
        let addable: Vec<String> = paths
            .iter()
            .filter(|path| {
                indexed.contains(path.as_str())
                    || std::fs::symlink_metadata(self.root.join(path)).is_ok()
            })
            .cloned()
            .collect();
        if !addable.is_empty() {
            let mut add_args = ["--literal-pathspecs", "add", "--"]
                .map(str::to_owned)
                .to_vec();
            add_args.extend(addable);
            command::checked("git", add_args, &self.root)?;
        }

        let staged = command::capture(
            "git",
            ["diff", "--cached", "--quiet", "--exit-code"],
            &self.root,
        )?;
        if staged.status.success() {
            bail!("the coding agent produced no committable changes");
        }
        let mut args = vec![
            "-c".to_owned(),
            hooks_disabled().to_owned(),
            "-c".to_owned(),
            "user.useConfigOnly=true".to_owned(),
        ];
        if let Some((name, email)) = self.commit_identity()? {
            // --author also overrides inherited GIT_AUTHOR_* from the agent's shell.
            args.extend([
                "-c".to_owned(),
                format!("user.name={name}"),
                "-c".to_owned(),
                format!("user.email={email}"),
                "commit".to_owned(),
                "--author".to_owned(),
                format!("{name} <{email}>"),
                "-m".to_owned(),
                message.to_owned(),
            ]);
            let output = command::capture_with_env(
                "git",
                args,
                &self.root,
                [("GIT_COMMITTER_NAME", name), ("GIT_COMMITTER_EMAIL", email)],
            )?;
            if !output.status.success() {
                bail!("git commit failed: {}", output.stderr);
            }
        } else {
            args.extend(["commit".to_owned(), "-m".to_owned(), message.to_owned()]);
            command::checked("git", args, &self.root)?;
        }
        command::checked("git", ["rev-parse", "HEAD"], &self.root)
    }

    pub fn push(
        &self,
        branch: &str,
        expected_commit: &str,
        github_token: &str,
        web_base_url: &str,
    ) -> Result<bool> {
        self.push_with_lease(branch, expected_commit, None, github_token, web_base_url)
    }

    pub fn push_with_lease(
        &self,
        branch: &str,
        expected_commit: &str,
        expected_remote: Option<&str>,
        github_token: &str,
        web_base_url: &str,
    ) -> Result<bool> {
        self.validate_publication_identity(expected_commit)?;
        // Child-only dynamic Git config keeps the token out of argv and remote URLs.
        let environment = github_environment(github_token, web_base_url);
        let remote_before = self.remote_branch_commit(branch, environment.clone())?;
        if remote_before.as_deref() == Some(expected_commit) {
            return Ok(false);
        }
        if expected_remote.is_some() && remote_before.as_deref() != expected_remote {
            return Err(RemoteBranchMoved::new(branch).into());
        }
        let mut push_args = vec![
            "-c".to_owned(),
            hooks_disabled().to_owned(),
            "push".to_owned(),
            "--set-upstream".to_owned(),
        ];
        if let Some(expected_remote) = expected_remote {
            push_args.push(format!(
                "--force-with-lease=refs/heads/{branch}:{expected_remote}"
            ));
        }
        // A fully qualified refspec: the branch name is never read as a
        // refspec of its own (such as a leading `+` forcing the push).
        push_args.extend([
            "origin".to_owned(),
            format!("refs/heads/{branch}:refs/heads/{branch}"),
        ]);
        let output = command::capture_with_env("git", push_args, &self.root, environment.clone())?;
        if !output.status.success() {
            let remote_after = self.remote_branch_commit(branch, environment.clone())?;
            // GitHub can apply a push and still fail the response; the branch then
            // already holds the commit and there is nothing left to push.
            if remote_after.as_deref() == Some(expected_commit) {
                return Ok(true);
            }
            if remote_after != remote_before {
                return Err(RemoteBranchMoved::new(branch).into());
            }
            return Err(GitHubFailure::git("git push", output.status, &output.stderr).into());
        }
        let remote = self.remote_branch_commit(branch, environment)?;
        if remote.as_deref() != Some(expected_commit) {
            return Err(RemoteBranchMoved::new(branch).into());
        }
        Ok(true)
    }

    pub fn remote_branch_head(
        &self,
        branch: &str,
        github_token: &str,
        web_base_url: &str,
    ) -> Result<Option<String>> {
        self.remote_branch_commit(branch, github_environment(github_token, web_base_url))
    }

    pub fn reconcile_remote_branch(
        &self,
        branch: &str,
        expected_commit: &str,
        github_token: &str,
        web_base_url: &str,
    ) -> Result<ReconciledCommit> {
        self.reconcile_remote_branch_from(branch, expected_commit, None, github_token, web_base_url)
    }

    /// Like [`Repo::reconcile_remote_branch`], but when the remote branch moved,
    /// replays every local commit after `own_base` onto it instead of only the
    /// last one. `own_base` is the last remote head the local branch is known to
    /// contain, such as the head of a pull request branch a run started from.
    pub fn reconcile_remote_branch_from(
        &self,
        branch: &str,
        expected_commit: &str,
        own_base: Option<&str>,
        github_token: &str,
        web_base_url: &str,
    ) -> Result<ReconciledCommit> {
        let environment = github_environment(github_token, web_base_url);
        let Some(remote_commit) = self.remote_branch_commit(branch, environment.clone())? else {
            return Ok(ReconciledCommit {
                commit: expected_commit.to_owned(),
                kind: ReconciliationKind::Unchanged,
            });
        };
        if remote_commit == expected_commit {
            return Ok(ReconciledCommit {
                commit: expected_commit.to_owned(),
                kind: ReconciliationKind::Unchanged,
            });
        }

        let remote_ref = format!("refs/rustgrid-agent/remotes/{branch}");
        let fetch_spec = format!("+refs/heads/{branch}:{remote_ref}");
        let fetch = command::capture_with_env(
            "git",
            ["fetch", "--no-tags", "origin", &fetch_spec],
            &self.root,
            environment,
        )?;
        if !fetch.status.success() {
            return Err(GitHubFailure::git("git fetch", fetch.status, &fetch.stderr).into());
        }
        let fetched_commit = command::checked("git", ["rev-parse", &remote_ref], &self.root)?;
        if fetched_commit != remote_commit {
            bail!("remote branch {branch} moved while it was being fetched; retry publication");
        }

        if self.is_ancestor(&remote_commit, expected_commit)? {
            return Ok(ReconciledCommit {
                commit: expected_commit.to_owned(),
                kind: ReconciliationKind::Unchanged,
            });
        }

        let head = command::checked("git", ["rev-parse", "HEAD"], &self.root)?;
        if head != expected_commit {
            bail!(
                "local branch {branch} resolved to {head}, expected publication commit {expected_commit}"
            );
        }

        if self.is_ancestor(expected_commit, &remote_commit)? {
            command::checked(
                "git",
                ["-c", hooks_disabled(), "merge", "--ff-only", &remote_ref],
                &self.root,
            )?;
            return Ok(ReconciledCommit {
                commit: remote_commit,
                kind: ReconciliationKind::RemoteAdvanced,
            });
        }

        let upstream = match own_base {
            Some(own_base) => {
                if !self.contains_commit(own_base, expected_commit)? {
                    bail!(
                        "cannot safely reconcile branch {branch}: publication commit {expected_commit} does not contain {own_base}"
                    );
                }
                own_base.to_owned()
            }
            None => {
                let parents = command::checked(
                    "git",
                    ["rev-list", "--parents", "-n", "1", expected_commit],
                    &self.root,
                )?;
                let parents = parents.split_whitespace().collect::<Vec<_>>();
                if parents.len() != 2 {
                    bail!(
                        "cannot safely reconcile publication commit {expected_commit}: expected one parent"
                    );
                }
                parents[1].to_owned()
            }
        };
        let merge_base = command::capture(
            "git",
            ["merge-base", expected_commit, &remote_commit],
            &self.root,
        )?;
        if !merge_base.status.success() {
            bail!(
                "cannot safely reconcile branch {branch}: local and remote histories are unrelated"
            );
        }

        let rebase = command::capture_with_env(
            "git",
            [
                "-c",
                hooks_disabled(),
                "rebase",
                "--onto",
                &remote_ref,
                &upstream,
                branch,
            ],
            &self.root,
            self.committer_environment(Vec::new())?,
        )?;
        if !rebase.status.success() {
            let _ = command::capture(
                "git",
                ["-c", hooks_disabled(), "rebase", "--abort"],
                &self.root,
            );
            bail!(
                "concurrent changes on branch {branch} conflict with the agent commit; retained workspace requires manual reconciliation: {}",
                rebase.stderr
            );
        }
        let commit = command::checked("git", ["rev-parse", "HEAD"], &self.root)?;
        Ok(ReconciledCommit {
            commit,
            kind: ReconciliationKind::Rebased,
        })
    }

    pub fn rebase_onto_remote_base(
        &self,
        branch: &str,
        base_branch: &str,
        expected_commit: &str,
        github_token: &str,
        web_base_url: &str,
    ) -> Result<BaseRebase> {
        let head = command::checked("git", ["rev-parse", "HEAD"], &self.root)?;
        if head != expected_commit {
            bail!(
                "local branch {branch} resolved to {head}, expected publication commit {expected_commit}"
            );
        }
        let remote_ref = format!("refs/rustgrid-agent/bases/{base_branch}");
        let fetch_spec = format!("+refs/heads/{base_branch}:{remote_ref}");
        let fetch = command::capture_with_env(
            "git",
            ["fetch", "--no-tags", "origin", &fetch_spec],
            &self.root,
            github_environment(github_token, web_base_url),
        )?;
        if !fetch.status.success() {
            return Err(GitHubFailure::git("git fetch", fetch.status, &fetch.stderr))
                .with_context(|| format!("could not fetch latest base branch {base_branch}"));
        }
        let base_commit = command::checked("git", ["rev-parse", &remote_ref], &self.root)?;
        if self.is_ancestor(&base_commit, expected_commit)? {
            return Ok(BaseRebase::Reconciled(ReconciledCommit {
                commit: expected_commit.to_owned(),
                kind: ReconciliationKind::Unchanged,
            }));
        }
        let merge_base = command::capture(
            "git",
            ["merge-base", expected_commit, &base_commit],
            &self.root,
        )?;
        if !merge_base.status.success() {
            bail!("cannot rebase branch {branch} onto {base_branch}: histories are unrelated");
        }
        let merge_base = merge_base.stdout.trim();
        if merge_base == expected_commit {
            bail!(
                "branch {branch} has no unpublished commits after latest base {base_branch}; refusing to create an empty pull request"
            );
        }
        let rebase = command::capture_with_env(
            "git",
            [
                "-c",
                hooks_disabled(),
                "rebase",
                "--autostash",
                "--onto",
                &remote_ref,
                merge_base,
                branch,
            ],
            &self.root,
            self.committer_environment(Vec::new())?,
        )?;
        if !rebase.status.success() {
            let conflicted_files = self.conflicted_paths()?;
            if conflicted_files.is_empty() {
                self.abort_rebase();
                bail!(
                    "could not rebase agent changes onto latest base branch {base_branch}; the rebase was aborted cleanly: {}",
                    without_git_hints(&rebase.stderr)
                );
            }
            return Ok(BaseRebase::Conflicted(BaseConflict {
                base_branch: base_branch.to_owned(),
                base_ref: remote_ref,
                merge_base: merge_base.to_owned(),
                original_commit: expected_commit.to_owned(),
                conflicted_files,
                output: combine_git_output(&rebase.stdout, &rebase.stderr),
            }));
        }
        let commit = command::checked("git", ["rev-parse", "HEAD"], &self.root)?;
        Ok(BaseRebase::Reconciled(ReconciledCommit {
            commit,
            kind: ReconciliationKind::Rebased,
        }))
    }

    /// Paths with unresolved merge conflicts in the index.
    pub fn conflicted_paths(&self) -> Result<Vec<String>> {
        let output = command::capture(
            "git",
            ["diff", "--name-only", "--diff-filter=U", "-z"],
            &self.root,
        )?;
        if !output.status.success() {
            bail!("git diff exited with {}: {}", output.status, output.stderr);
        }
        let mut paths = output
            .stdout
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        paths.dedup();
        Ok(paths)
    }

    pub fn rebase_in_progress(&self) -> Result<bool> {
        for state in ["rebase-merge", "rebase-apply"] {
            let path = command::checked("git", ["rev-parse", "--git-path", state], &self.root)?;
            if self.root.join(path).exists() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `git log --oneline <merge-base>..<base> -- <files>`: the base commits that
    /// touched the conflicted files since the agent branched off.
    pub fn base_commits_touching(&self, conflict: &BaseConflict) -> Result<String> {
        let range = format!("{}..{}", conflict.merge_base, conflict.base_ref);
        let mut args = vec![
            "log",
            "--oneline",
            "--no-decorate",
            "-n",
            "50",
            &range,
            "--",
        ];
        args.extend(conflict.conflicted_files.iter().map(String::as_str));
        command::checked("git", args, &self.root)
    }

    /// Conflicted files that still contain conflict markers.
    pub fn files_with_conflict_markers(&self, files: &[String]) -> Vec<String> {
        files
            .iter()
            .filter(|file| {
                std::fs::read(self.root.join(file)).is_ok_and(|bytes| {
                    String::from_utf8_lossy(&bytes).lines().any(|line| {
                        line.starts_with("<<<<<<< ")
                            || line.starts_with(">>>>>>> ")
                            || line == "<<<<<<<"
                            || line == ">>>>>>>"
                    })
                })
            })
            .cloned()
            .collect()
    }

    /// Stages the resolved working tree and continues the rebase. It either finishes,
    /// or stops again on the next commit's conflicts.
    pub fn continue_rebase(&self, conflict: &BaseConflict) -> Result<BaseRebase> {
        if !self.rebase_in_progress()? {
            return self.finished_rebase(conflict);
        }
        command::checked("git", ["add", "--all"], &self.root)?;
        let continued = command::capture_with_env(
            "git",
            ["-c", hooks_disabled(), "rebase", "--continue"],
            &self.root,
            self.committer_environment(vec![("GIT_EDITOR", "true".to_owned())])?,
        )?;
        if continued.status.success() && !self.rebase_in_progress()? {
            return self.finished_rebase(conflict);
        }
        let conflicted_files = self.conflicted_paths()?;
        if conflicted_files.is_empty() {
            bail!(
                "git rebase --continue did not finish: {}",
                without_git_hints(&combine_git_output(&continued.stdout, &continued.stderr))
            );
        }
        Ok(BaseRebase::Conflicted(BaseConflict {
            conflicted_files,
            output: combine_git_output(&continued.stdout, &continued.stderr),
            ..conflict.clone()
        }))
    }

    /// Aborts a rebase in progress, returning the branch to its commit before the
    /// rebase. Doing nothing when no rebase is in progress.
    pub fn abort_rebase(&self) {
        if self.rebase_in_progress().unwrap_or(true) {
            let _ = command::capture(
                "git",
                ["-c", hooks_disabled(), "rebase", "--abort"],
                &self.root,
            );
        }
    }

    fn finished_rebase(&self, conflict: &BaseConflict) -> Result<BaseRebase> {
        let commit = command::checked("git", ["rev-parse", "HEAD"], &self.root)?;
        if !self.is_ancestor(&conflict.base_ref, &commit)? {
            bail!(
                "the rebase finished without the latest base branch {}",
                conflict.base_branch
            );
        }
        Ok(BaseRebase::Reconciled(ReconciledCommit {
            commit,
            kind: ReconciliationKind::Rebased,
        }))
    }

    /// Whether `descendant` contains `ancestor`; `false` when `ancestor` is not
    /// in this repository at all, such as a remote head that was never fetched.
    pub fn contains_commit(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        if !self.has_commit(ancestor)? {
            return Ok(false);
        }
        self.is_ancestor(ancestor, descendant)
    }

    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let output = command::capture(
            "git",
            ["merge-base", "--is-ancestor", ancestor, descendant],
            &self.root,
        )?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!(
                "git merge-base exited with {}: {}",
                output.status,
                output.stderr
            ),
        }
    }

    fn remote_branch_commit<E, K, V>(&self, branch: &str, environment: E) -> Result<Option<String>>
    where
        E: IntoIterator<Item = (K, V)>,
        K: AsRef<std::ffi::OsStr>,
        V: AsRef<std::ffi::OsStr>,
    {
        let reference = format!("refs/heads/{branch}");
        let output = command::capture_with_env(
            "git",
            ["ls-remote", "--heads", "origin", &reference],
            &self.root,
            environment,
        )?;
        if !output.status.success() {
            return Err(GitHubFailure::git("git ls-remote", output.status, &output.stderr).into());
        }
        // `ls-remote` patterns match ref name tails, so `refs/heads/x` also
        // matches `refs/heads/y/refs/heads/x`; only the exact ref counts.
        Ok(output.stdout.lines().find_map(|line| {
            let (commit, name) = line.split_once('\t')?;
            (name.trim() == reference).then(|| commit.trim().to_owned())
        }))
    }

    /// The branch the remote's `HEAD` points to: the repository's actual
    /// default branch, whatever the run manifest says.
    pub fn remote_default_branch(&self, github_token: &str, web_base_url: &str) -> Result<String> {
        let output = command::capture_with_env(
            "git",
            ["ls-remote", "--symref", "origin", "HEAD"],
            &self.root,
            github_environment(github_token, web_base_url),
        )?;
        if !output.status.success() {
            return Err(GitHubFailure::git("git ls-remote", output.status, &output.stderr).into());
        }
        output
            .stdout
            .lines()
            .find_map(|line| {
                let (target, name) = line.strip_prefix("ref:")?.split_once('\t')?;
                (name.trim() == "HEAD")
                    .then(|| target.trim().strip_prefix("refs/heads/"))
                    .flatten()
                    .map(str::to_owned)
            })
            .filter(|branch| !branch.is_empty())
            .context("could not determine the repository's default branch from origin HEAD")
    }
}

pub(crate) fn github_environment(
    github_token: &str,
    web_base_url: &str,
) -> Vec<(&'static str, String)> {
    let authorization = STANDARD.encode(format!("x-access-token:{github_token}"));
    vec![
        ("GIT_CONFIG_COUNT", "3".to_owned()),
        (
            "GIT_CONFIG_KEY_0",
            format!("http.{}/.extraheader", web_base_url.trim_end_matches('/')),
        ),
        (
            "GIT_CONFIG_VALUE_0",
            format!("AUTHORIZATION: basic {authorization}"),
        ),
        ("GIT_CONFIG_KEY_1", "credential.helper".to_owned()),
        ("GIT_CONFIG_VALUE_1", String::new()),
        ("GIT_CONFIG_KEY_2", "protocol.ext.allow".to_owned()),
        ("GIT_CONFIG_VALUE_2", "never".to_owned()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
        ("GIT_CONFIG_GLOBAL", null_git_config().to_owned()),
        ("GIT_TERMINAL_PROMPT", "0".to_owned()),
    ]
}

fn null_git_config() -> &'static str {
    #[cfg(windows)]
    {
        "NUL"
    }
    #[cfg(not(windows))]
    {
        "/dev/null"
    }
}

fn combine_git_output(stdout: &str, stderr: &str) -> String {
    [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Git output without its `hint:` advice lines.
pub fn without_git_hints(output: &str) -> String {
    output
        .lines()
        .filter(|line| !line.trim_start().starts_with("hint:"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn remote_repository(remote: &str) -> Option<(&str, &str)> {
    let normalized = remote.trim().trim_end_matches('/').trim_end_matches(".git");
    let (prefix, name) = normalized.rsplit_once('/')?;
    let owner = prefix.rsplit(['/', ':']).next()?;
    (!owner.is_empty() && !name.is_empty()).then_some((owner, name))
}

fn validate_commit_identity(
    name: Option<String>,
    email: Option<String>,
) -> Result<Option<(String, String)>> {
    let name = name.unwrap_or_default().trim().to_owned();
    let email = email.unwrap_or_default().trim().to_owned();
    if name.is_empty() && email.is_empty() {
        return Ok(None);
    }
    if name.is_empty()
        || !email.contains('@')
        || email
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>'))
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>'))
    {
        bail!(
            "configure both RUSTGRID_COMMIT_NAME/RUSTGRID_COMMIT_EMAIL (or rustgrid.commitName/commitEmail) for a verified GitHub deployment account"
        );
    }
    Ok(Some((name, email)))
}

fn hooks_disabled() -> &'static str {
    #[cfg(windows)]
    {
        "core.hooksPath=NUL"
    }
    #[cfg(not(windows))]
    {
        "core.hooksPath=/dev/null"
    }
}

fn parse_porcelain_z(bytes: &[u8]) -> BTreeSet<String> {
    let entries = bytes
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let mut paths = BTreeSet::new();
    let mut index = 0;
    while index < entries.len() {
        let entry = String::from_utf8_lossy(entries[index]);
        if entry.len() >= 3 {
            let status = &entry[..2];
            paths.insert(entry[3..].to_owned());
            if status.contains('R') || status.contains('C') {
                index += 1;
                if index < entries.len() {
                    paths.insert(String::from_utf8_lossy(entries[index]).into_owned());
                }
            }
        }
        index += 1;
    }
    paths
}

/// Longest slug a branch name segment gets, in bytes.
const SLUG_LIMIT: usize = 48;

/// The branch prefix used when the repository sets none.
pub const DEFAULT_BRANCH_PREFIX: &str = "agent";

/// The Git config key that sets the branch prefix, per repository or with
/// `--global` for every repository.
pub const BRANCH_PREFIX_KEY: &str = "rustgrid.branchPrefix";

/// Lowercase ASCII words joined by dashes. Long values are cut at the last
/// whole word within the limit, so a name never ends mid-word.
pub fn slug(value: &str) -> String {
    let mut output = String::new();
    let mut dash = false;
    for c in value.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            output.push(c);
            dash = false;
        } else if !output.is_empty() && !dash {
            output.push('-');
            dash = true;
        }
    }
    let output = output.trim_matches('-');
    if output.len() <= SLUG_LIMIT {
        return output.to_owned();
    }
    // A dash right after the limit means the word at the limit is whole.
    let cut = output[..=SLUG_LIMIT]
        .rfind('-')
        .filter(|&index| index > 0)
        .unwrap_or(SLUG_LIMIT);
    output[..cut].trim_end_matches('-').to_owned()
}

/// A branch prefix made safe for a ref name: each `/`-separated part is
/// slugged and empty parts are dropped. Falls back to the default.
pub fn normalize_branch_prefix(value: &str) -> String {
    let prefix = value
        .split('/')
        .map(slug)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    if prefix.is_empty() {
        DEFAULT_BRANCH_PREFIX.to_owned()
    } else {
        prefix
    }
}

/// The branch prefix Git config sets for the repository at `dir`, or the
/// default. Repository config wins over `--global`, as usual for Git.
pub fn branch_prefix(dir: &Path) -> String {
    let configured = command::capture("git", ["config", "--get", BRANCH_PREFIX_KEY], dir)
        .ok()
        .filter(|output| output.status.success())
        .map(|output| output.stdout)
        .unwrap_or_default();
    normalize_branch_prefix(configured.trim())
}

pub fn branch_name(prefix: &str, key: &str, title: &str) -> String {
    let key = slug(key);
    let title = slug(title);
    format!("{prefix}/{key}-{title}")
        .trim_end_matches('-')
        .to_owned()
}

pub fn fresh_branch_name(prefix: &str, key: &str, title: &str, run_id: &str) -> String {
    let run_id = slug(run_id);
    format!("{}-{run_id}", branch_name(prefix, key, title))
        .trim_end_matches('-')
        .to_owned()
}

/// The branch a run works on, and the earlier branch it stepped around.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunBranch {
    pub name: String,
    /// The ticket's usual branch, left by an earlier run. The run does not
    /// build on it, so its changes cannot mix with the new implementation.
    pub stale: Option<String>,
}

/// Picks the branch for a run.
///
/// A run that recorded a branch before stopping keeps it, so recovery resumes
/// its own work. Any other run starts from a branch nothing else has touched:
/// it uses the ticket's usual branch only when that branch exists nowhere yet,
/// and otherwise a branch named for the run, with the existing one reported
/// as stale.
pub fn choose_run_branch(
    prefix: &str,
    key: &str,
    title: &str,
    run_id: &str,
    recorded: Option<&str>,
    fresh_start: bool,
    branch_exists: impl FnOnce(&str) -> Result<bool>,
) -> Result<RunBranch> {
    if let Some(recorded) = recorded {
        return Ok(RunBranch {
            name: recorded.to_owned(),
            stale: None,
        });
    }
    let fresh = || fresh_branch_name(prefix, key, title, run_id);
    if fresh_start {
        return Ok(RunBranch {
            name: fresh(),
            stale: None,
        });
    }
    let usual = branch_name(prefix, key, title);
    if branch_exists(&usual)? {
        return Ok(RunBranch {
            name: fresh(),
            stale: Some(usual),
        });
    }
    Ok(RunBranch {
        name: usual,
        stale: None,
    })
}

pub fn read_repo_instructions(root: &Path) -> Result<Vec<(String, String)>> {
    let mut result = Vec::new();
    for name in ["AGENTS.md", "README.md"] {
        let path = root.join(name);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("could not inspect {}", path.display()));
            }
        };
        if metadata.is_file() && !metadata.file_type().is_symlink() {
            let content = std::fs::read_to_string(&path)
                .with_context(|| format!("could not read {}", path.display()))?;
            result.push((name.into(), content));
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_safe_branch_names() {
        assert_eq!(
            branch_name("agent", "RG-42", "Fix the Café / API!"),
            "agent/rg-42-fix-the-caf-api"
        );
    }

    #[test]
    fn long_titles_are_cut_at_a_whole_word() {
        assert_eq!(
            branch_name(
                "agent",
                "ADD-437",
                "redesign the UI/UX of sign in and registration dialog with the new flat design",
            ),
            "agent/add-437-redesign-the-ui-ux-of-sign-in-and-registration"
        );
        // A word ending exactly at the limit is kept whole.
        let exact = format!("{} tail", "a".repeat(SLUG_LIMIT));
        assert_eq!(slug(&exact), "a".repeat(SLUG_LIMIT));
        // A single word longer than the limit is cut at the limit.
        assert_eq!(slug(&"b".repeat(60)), "b".repeat(SLUG_LIMIT));
    }

    #[test]
    fn branch_names_use_the_given_prefix() {
        assert_eq!(
            branch_name("rustgrid", "ADD-12", "Fix login"),
            "rustgrid/add-12-fix-login"
        );
        assert_eq!(
            fresh_branch_name("team/bots", "ADD-12", "Fix login", "run-1"),
            "team/bots/add-12-fix-login-run-1"
        );
    }

    #[test]
    fn branch_prefixes_are_made_ref_safe() {
        assert_eq!(normalize_branch_prefix("rustgrid"), "rustgrid");
        assert_eq!(normalize_branch_prefix("Team/Bots/"), "team/bots");
        assert_eq!(normalize_branch_prefix("../x y"), "x-y");
        assert_eq!(normalize_branch_prefix(""), DEFAULT_BRANCH_PREFIX);
        assert_eq!(normalize_branch_prefix("//"), DEFAULT_BRANCH_PREFIX);
    }

    #[test]
    fn branch_prefix_comes_from_repository_git_config() {
        let directory = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(directory.path())
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "--quiet"]);
        git(&["config", BRANCH_PREFIX_KEY, "rustgrid"]);
        assert_eq!(branch_prefix(directory.path()), "rustgrid");
        git(&["config", "--unset", BRANCH_PREFIX_KEY]);
        // With nothing set here, a --global value may apply; it is never empty.
        assert!(!branch_prefix(directory.path()).is_empty());
    }

    #[test]
    fn run_branch_uses_the_usual_branch_when_none_exists() {
        let branch = choose_run_branch("agent", "RG-1", "Fix it", "run-2", None, false, |_| {
            Ok(false)
        })
        .unwrap();
        assert_eq!(
            branch,
            RunBranch {
                name: "agent/rg-1-fix-it".into(),
                stale: None,
            }
        );
    }

    #[test]
    fn run_branch_steps_around_an_existing_branch() {
        let branch = choose_run_branch("agent", "RG-1", "Fix it", "run-2", None, false, |name| {
            Ok(name == "agent/rg-1-fix-it")
        })
        .unwrap();
        assert_eq!(
            branch,
            RunBranch {
                name: "agent/rg-1-fix-it-run-2".into(),
                stale: Some("agent/rg-1-fix-it".into()),
            }
        );
    }

    #[test]
    fn run_branch_keeps_the_recorded_branch_when_resuming() {
        let branch = choose_run_branch(
            "agent",
            "RG-1",
            "Fix it",
            "run-2",
            Some("agent/rg-1-fix-it"),
            false,
            |_| panic!("a resumed run must not look for a stale branch"),
        )
        .unwrap();
        assert_eq!(
            branch,
            RunBranch {
                name: "agent/rg-1-fix-it".into(),
                stale: None,
            }
        );
    }

    #[test]
    fn run_branch_is_per_run_on_a_fresh_start() {
        let branch = choose_run_branch("agent", "RG-1", "Fix it", "run-2", None, true, |_| {
            panic!("a fresh start always uses a per-run branch")
        })
        .unwrap();
        assert_eq!(branch.name, "agent/rg-1-fix-it-run-2");
        assert_eq!(branch.stale, None);
    }

    #[test]
    fn fresh_branch_names_are_isolated_by_run() {
        let first = fresh_branch_name(
            "agent",
            "AOPS-102",
            "Production verification and security hardening",
            "11111111-1111-4111-8111-111111111111",
        );
        let second = fresh_branch_name(
            "agent",
            "AOPS-102",
            "Production verification and security hardening",
            "22222222-2222-4222-8222-222222222222",
        );

        assert_ne!(first, second);
        assert!(
            first.starts_with("agent/aops-102-production-verification-and-security-hardening-")
        );
    }

    #[test]
    fn parses_untracked_and_modified_paths() {
        let paths = parse_porcelain_z(b" M src/main.rs\0?? notes/a.txt\0");
        assert_eq!(
            paths.into_iter().collect::<Vec<_>>(),
            ["notes/a.txt", "src/main.rs"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn repository_instructions_do_not_follow_symlinks_outside_the_checkout() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(outside.path(), "outside secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), directory.path().join("AGENTS.md")).unwrap();
        std::fs::write(directory.path().join("README.md"), "safe instructions").unwrap();

        let instructions = read_repo_instructions(directory.path()).unwrap();
        assert_eq!(
            instructions,
            vec![("README.md".into(), "safe instructions".into())]
        );
    }

    #[test]
    fn repository_identity_is_case_insensitive_and_component_based() {
        assert_eq!(
            remote_repository("https://github.com/RustGrid/rustgrid-agentops.git"),
            Some(("RustGrid", "rustgrid-agentops"))
        );
        assert_eq!(
            remote_repository("git@github.com:RustGrid/rustgrid-agentops.git"),
            Some(("RustGrid", "rustgrid-agentops"))
        );
        let (owner, name) =
            remote_repository("https://github.com/RustGrid/rustgrid-agentops.git").unwrap();
        assert!(owner.eq_ignore_ascii_case("rustgrid"));
        assert!(name.eq_ignore_ascii_case("RUSTGRID-AGENTOPS"));
    }

    #[test]
    fn commit_paths_excludes_preexisting_dirty_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        command::checked("git", ["init", "--initial-branch=main"], root).unwrap();
        command::checked("git", ["config", "user.email", "agent@example.com"], root).unwrap();
        command::checked("git", ["config", "user.name", "Agent Test"], root).unwrap();
        std::fs::write(root.join("existing.txt"), "original\n").unwrap();
        command::checked("git", ["add", "existing.txt"], root).unwrap();
        command::checked("git", ["commit", "-m", "initial"], root).unwrap();

        std::fs::write(root.join("existing.txt"), "user work\n").unwrap();
        let repo = Repo { root: root.into() };
        let baseline = repo.ensure_safe(true).unwrap();
        std::fs::write(root.join("agent.txt"), "agent work\n").unwrap();
        let paths = repo.new_agent_paths(&baseline).unwrap();
        assert_eq!(paths, ["agent.txt"]);

        repo.commit_paths(&paths, "agent commit").unwrap();
        let committed =
            command::checked("git", ["show", "--pretty=", "--name-only", "HEAD"], root).unwrap();
        assert_eq!(committed, "agent.txt");
        assert!(repo.dirty_paths().unwrap().contains("existing.txt"));
    }

    #[test]
    fn commit_paths_keeps_deletions_the_agent_already_staged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        command::checked("git", ["init", "--initial-branch=main"], root).unwrap();
        command::checked("git", ["config", "user.email", "agent@example.com"], root).unwrap();
        command::checked("git", ["config", "user.name", "Agent Test"], root).unwrap();
        for name in ["removed.json", "deleted.txt", "kept.txt"] {
            std::fs::write(root.join(name), "original\n").unwrap();
        }
        command::checked("git", ["add", "--all"], root).unwrap();
        command::checked("git", ["commit", "-m", "initial"], root).unwrap();
        let repo = Repo { root: root.into() };
        let baseline = repo.ensure_safe(false).unwrap();

        // `git rm` stages the deletion; a plain delete leaves it unstaged.
        command::checked("git", ["rm", "--quiet", "removed.json"], root).unwrap();
        std::fs::remove_file(root.join("deleted.txt")).unwrap();
        std::fs::write(root.join("kept.txt"), "changed\n").unwrap();
        let paths = repo.new_agent_paths(&baseline).unwrap();
        assert_eq!(paths, ["deleted.txt", "kept.txt", "removed.json"]);

        repo.commit_paths(&paths, "agent commit").unwrap();
        let committed =
            command::checked("git", ["show", "--pretty=", "--name-status", "HEAD"], root).unwrap();
        assert_eq!(committed, "D\tdeleted.txt\nM\tkept.txt\nD\tremoved.json");
        assert!(repo.dirty_paths().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn agent_commits_do_not_execute_repository_hooks() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        command::checked("git", ["init", "--initial-branch=main"], root).unwrap();
        command::checked("git", ["config", "user.email", "agent@example.com"], root).unwrap();
        command::checked("git", ["config", "user.name", "Agent Test"], root).unwrap();
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\ntouch hook-ran\nexit 1\n").unwrap();
        let mut permissions = std::fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&hook, permissions).unwrap();
        std::fs::write(root.join("agent.txt"), "agent work\n").unwrap();

        Repo { root: root.into() }
            .commit_paths(&["agent.txt".into()], "agent commit")
            .unwrap();
        assert!(!root.join("hook-ran").exists());
    }

    #[test]
    fn push_reconciles_the_expected_remote_commit() {
        let directory = tempfile::tempdir().unwrap();
        let remote = directory.path().join("remote.git");
        let local = directory.path().join("local");
        command::checked(
            "git",
            ["init", "--bare", remote.to_str().unwrap()],
            directory.path(),
        )
        .unwrap();
        command::checked(
            "git",
            ["init", "--initial-branch=main", local.to_str().unwrap()],
            directory.path(),
        )
        .unwrap();
        command::checked("git", ["config", "user.email", "agent@example.com"], &local).unwrap();
        command::checked("git", ["config", "user.name", "Agent Test"], &local).unwrap();
        std::fs::write(local.join("file.txt"), "content\n").unwrap();
        command::checked("git", ["add", "file.txt"], &local).unwrap();
        command::checked("git", ["commit", "-m", "initial"], &local).unwrap();
        command::checked(
            "git",
            ["remote", "add", "origin", remote.to_str().unwrap()],
            &local,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let hook = local.join(".git/hooks/pre-push");
            std::fs::write(&hook, "#!/bin/sh\ntouch pre-push-hook-ran\nexit 1\n").unwrap();
            let mut permissions = std::fs::metadata(&hook).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&hook, permissions).unwrap();
        }
        let repo = Repo { root: local };
        let commit = command::checked("git", ["rev-parse", "HEAD"], &repo.root).unwrap();
        assert!(
            repo.push("main", &commit, "token", "https://github.com")
                .unwrap()
        );
        #[cfg(unix)]
        assert!(!repo.root.join("pre-push-hook-ran").exists());
        assert!(
            !repo
                .push("main", &commit, "token", "https://github.com")
                .unwrap()
        );
    }

    #[test]
    fn reconciliation_rebases_the_agent_commit_onto_concurrent_remote_work() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = initialized_repository(directory.path());
        configure_deployment_identity(&repo.root);
        std::fs::write(repo.root.join("agent.txt"), "agent work\n").unwrap();
        let agent_commit = repo
            .commit_paths(&["agent.txt".into()], "agent commit")
            .unwrap();

        let collaborator = directory.path().join("collaborator");
        clone_branch(&remote, &collaborator);
        std::fs::write(collaborator.join("human.txt"), "human work\n").unwrap();
        let human_commit = commit_all(&collaborator, "human commit");
        command::checked("git", ["push", "origin", "main"], &collaborator).unwrap();

        let reconciled = repo
            .reconcile_remote_branch("main", &agent_commit, "token", "https://github.com")
            .unwrap();
        assert_eq!(reconciled.kind, ReconciliationKind::Rebased);
        repo.validate_publication_identity(&reconciled.commit)
            .unwrap();
        assert_ne!(reconciled.commit, agent_commit);
        assert!(repo.is_ancestor(&human_commit, &reconciled.commit).unwrap());
        assert_eq!(
            command::checked("git", ["rev-parse", "main"], &repo.root).unwrap(),
            reconciled.commit
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join("agent.txt")).unwrap(),
            "agent work\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join("human.txt")).unwrap(),
            "human work\n"
        );
        assert!(
            repo.push("main", &reconciled.commit, "token", "https://github.com")
                .unwrap()
        );
    }

    #[test]
    fn reconciliation_accepts_remote_commits_after_the_agent_commit() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = initialized_repository(directory.path());
        std::fs::write(repo.root.join("agent.txt"), "agent work\n").unwrap();
        let agent_commit = commit_all(&repo.root, "agent commit");
        repo.push("main", &agent_commit, "token", "https://github.com")
            .unwrap();

        let collaborator = directory.path().join("collaborator");
        clone_branch(&remote, &collaborator);
        std::fs::write(collaborator.join("human.txt"), "human work\n").unwrap();
        let human_commit = commit_all(&collaborator, "human commit");
        command::checked("git", ["push", "origin", "main"], &collaborator).unwrap();

        let reconciled = repo
            .reconcile_remote_branch("main", &agent_commit, "token", "https://github.com")
            .unwrap();
        assert_eq!(reconciled.kind, ReconciliationKind::RemoteAdvanced);
        assert_eq!(reconciled.commit, human_commit);
        assert_eq!(
            command::checked("git", ["rev-parse", "HEAD"], &repo.root).unwrap(),
            human_commit
        );
        assert!(
            !repo
                .push("main", &human_commit, "token", "https://github.com")
                .unwrap()
        );
    }

    #[test]
    fn reconciliation_aborts_cleanly_when_concurrent_changes_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = initialized_repository(directory.path());
        std::fs::write(repo.root.join("file.txt"), "agent work\n").unwrap();
        let agent_commit = commit_all(&repo.root, "agent commit");

        let collaborator = directory.path().join("collaborator");
        clone_branch(&remote, &collaborator);
        std::fs::write(collaborator.join("file.txt"), "human work\n").unwrap();
        commit_all(&collaborator, "human commit");
        command::checked("git", ["push", "origin", "main"], &collaborator).unwrap();

        let error = repo
            .reconcile_remote_branch("main", &agent_commit, "token", "https://github.com")
            .unwrap_err();
        assert!(error.to_string().contains("requires manual reconciliation"));
        assert_eq!(
            command::checked("git", ["rev-parse", "HEAD"], &repo.root).unwrap(),
            agent_commit
        );
        assert!(repo.dirty_paths().unwrap().is_empty());
    }

    #[test]
    fn rebases_all_agent_commits_onto_the_latest_remote_base() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = initialized_repository(directory.path());
        configure_deployment_identity(&repo.root);
        command::checked("git", ["switch", "-c", "agent/work"], &repo.root).unwrap();
        std::fs::write(repo.root.join("agent-one.txt"), "one\n").unwrap();
        repo.commit_paths(&["agent-one.txt".into()], "agent one")
            .unwrap();
        std::fs::write(repo.root.join("agent-two.txt"), "two\n").unwrap();
        let agent_commit = repo
            .commit_paths(&["agent-two.txt".into()], "agent two")
            .unwrap();

        let collaborator = directory.path().join("collaborator");
        clone_branch(&remote, &collaborator);
        std::fs::write(collaborator.join("merged-pr.txt"), "merged\n").unwrap();
        let latest_base = commit_all(&collaborator, "merged pull request");
        command::checked("git", ["push", "origin", "main"], &collaborator).unwrap();

        let reconciled = repo
            .rebase_onto_remote_base(
                "agent/work",
                "main",
                &agent_commit,
                "token",
                "https://github.com",
            )
            .map(reconciled)
            .unwrap();
        assert_eq!(reconciled.kind, ReconciliationKind::Rebased);
        repo.validate_publication_identity(&reconciled.commit)
            .unwrap();
        assert!(repo.is_ancestor(&latest_base, &reconciled.commit).unwrap());
        assert_eq!(
            command::checked(
                "git",
                [
                    "rev-list",
                    "--count",
                    &format!("{latest_base}..{}", reconciled.commit)
                ],
                &repo.root,
            )
            .unwrap(),
            "2"
        );
    }

    #[test]
    fn safely_replaces_an_existing_agent_branch_after_base_rebase() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = initialized_repository(directory.path());
        command::checked("git", ["switch", "-c", "agent/work"], &repo.root).unwrap();
        std::fs::write(repo.root.join("agent.txt"), "agent\n").unwrap();
        let old_agent_commit = commit_all(&repo.root, "agent work");
        repo.push(
            "agent/work",
            &old_agent_commit,
            "token",
            "https://github.com",
        )
        .unwrap();

        let collaborator = directory.path().join("collaborator");
        clone_branch(&remote, &collaborator);
        std::fs::write(collaborator.join("merged-pr.txt"), "merged\n").unwrap();
        let latest_base = commit_all(&collaborator, "merged pull request");
        command::checked("git", ["push", "origin", "main"], &collaborator).unwrap();

        let reconciled = repo
            .rebase_onto_remote_base(
                "agent/work",
                "main",
                &old_agent_commit,
                "token",
                "https://github.com",
            )
            .map(reconciled)
            .unwrap();
        assert!(
            repo.push_with_lease(
                "agent/work",
                &reconciled.commit,
                Some(&old_agent_commit),
                "token",
                "https://github.com",
            )
            .unwrap()
        );
        assert!(repo.is_ancestor(&latest_base, &reconciled.commit).unwrap());
        assert_eq!(
            repo.remote_branch_head("agent/work", "token", "https://github.com")
                .unwrap()
                .as_deref(),
            Some(reconciled.commit.as_str())
        );
    }

    #[test]
    fn stale_force_with_lease_never_overwrites_concurrent_agent_work() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = initialized_repository(directory.path());
        command::checked("git", ["switch", "-c", "agent/work"], &repo.root).unwrap();
        std::fs::write(repo.root.join("agent.txt"), "agent\n").unwrap();
        let observed_remote = commit_all(&repo.root, "agent work");
        repo.push(
            "agent/work",
            &observed_remote,
            "token",
            "https://github.com",
        )
        .unwrap();
        std::fs::write(repo.root.join("repair.txt"), "repair\n").unwrap();
        let local_repair = commit_all(&repo.root, "local repair");

        let concurrent = directory.path().join("concurrent");
        command::checked(
            "git",
            [
                "clone",
                "--branch",
                "agent/work",
                remote.to_str().unwrap(),
                concurrent.to_str().unwrap(),
            ],
            directory.path(),
        )
        .unwrap();
        configure_identity(&concurrent);
        std::fs::write(concurrent.join("concurrent.txt"), "concurrent\n").unwrap();
        let concurrent_commit = commit_all(&concurrent, "concurrent work");
        command::checked("git", ["push", "origin", "agent/work"], &concurrent).unwrap();

        let error = repo
            .push_with_lease(
                "agent/work",
                &local_repair,
                Some(&observed_remote),
                "token",
                "https://github.com",
            )
            .unwrap_err();
        assert!(error.downcast_ref::<RemoteBranchMoved>().is_some());
        assert_eq!(
            repo.remote_branch_head("agent/work", "token", "https://github.com")
                .unwrap()
                .as_deref(),
            Some(concurrent_commit.as_str())
        );
    }

    const COMMIT_REFS_RULES: &str = "remote: fatal error in commit_refs_rules\nTo https://github.com/o/r.git\n ! [remote rejected] agent/work -> agent/work (failure)\nerror: failed to push some refs to 'https://github.com/o/r.git'";

    #[test]
    fn push_that_fails_transiently_twice_publishes_once() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, _remote) = initialized_repository(directory.path());
        command::checked("git", ["switch", "-c", "agent/work"], &repo.root).unwrap();
        std::fs::write(repo.root.join("agent.txt"), "agent\n").unwrap();
        let commit = commit_all(&repo.root, "agent work");

        let mut attempts = 0;
        let mut pushes = 0;
        let mut waits = Vec::new();
        let pushed = crate::github_retry::retry(
            &crate::github_retry::PUBLICATION_RETRY,
            |delay| {
                waits.push(delay);
                Ok(())
            },
            |_| Ok(()),
            || {
                attempts += 1;
                if attempts <= 2 {
                    return Err(GitHubFailure::git(
                        "git push",
                        "exit status: 1",
                        COMMIT_REFS_RULES,
                    )
                    .into());
                }
                let pushed = repo.push("agent/work", &commit, "token", "https://github.com")?;
                pushes += usize::from(pushed);
                Ok(pushed)
            },
        )
        .unwrap();

        assert!(pushed);
        assert_eq!((attempts, pushes, waits.len()), (3, 1, 2));
        assert_eq!(
            repo.remote_branch_head("agent/work", "token", "https://github.com")
                .unwrap()
                .as_deref(),
            Some(commit.as_str())
        );
    }

    #[test]
    fn push_retry_rechecks_the_remote_before_pushing_again() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, _remote) = initialized_repository(directory.path());
        command::checked("git", ["switch", "-c", "agent/work"], &repo.root).unwrap();
        std::fs::write(repo.root.join("agent.txt"), "agent\n").unwrap();
        let commit = commit_all(&repo.root, "agent work");

        // The first push lands but GitHub answers with a server fault.
        let mut results = Vec::new();
        crate::github_retry::retry(
            &crate::github_retry::PUBLICATION_RETRY,
            |_| Ok(()),
            |_| Ok(()),
            || {
                let pushed = repo.push("agent/work", &commit, "token", "https://github.com")?;
                results.push(pushed);
                if results.len() == 1 {
                    return Err(GitHubFailure::git(
                        "git push",
                        "exit status: 1",
                        COMMIT_REFS_RULES,
                    )
                    .into());
                }
                Ok(pushed)
            },
        )
        .unwrap();

        assert_eq!(results, [true, false]);
    }

    #[test]
    fn non_fast_forward_push_fails_without_retrying() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, remote) = initialized_repository(directory.path());
        let collaborator = directory.path().join("collaborator");
        clone_branch(&remote, &collaborator);
        std::fs::write(collaborator.join("other.txt"), "other\n").unwrap();
        commit_all(&collaborator, "collaborator work");
        command::checked("git", ["push", "origin", "main"], &collaborator).unwrap();
        std::fs::write(repo.root.join("agent.txt"), "agent\n").unwrap();
        let commit = commit_all(&repo.root, "agent work");

        let mut attempts = 0;
        let error = crate::github_retry::retry(
            &crate::github_retry::PUBLICATION_RETRY,
            |_| panic!("a rejected push must not wait"),
            |_| panic!("a rejected push must not retry"),
            || {
                attempts += 1;
                repo.push("main", &commit, "token", "https://github.com")
            },
        )
        .unwrap_err();

        assert_eq!(attempts, 1);
        let failure = crate::github_retry::github_failure(&error).unwrap();
        assert_eq!(
            failure.class,
            crate::github_retry::GitHubErrorClass::Permanent
        );
    }

    #[test]
    fn base_rebase_conflict_stays_in_progress_and_aborts_cleanly() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, agent_commit) = conflicting_changelog(directory.path());

        let conflict = conflicted(
            repo.rebase_onto_remote_base(
                "agent/work",
                "main",
                &agent_commit,
                "token",
                "https://github.com",
            )
            .unwrap(),
        );
        assert_eq!(conflict.conflicted_files, ["CHANGELOG.md"]);
        assert_eq!(conflict.original_commit, agent_commit);
        assert!(repo.rebase_in_progress().unwrap());
        assert!(conflict.output.contains("CONFLICT"));
        assert_eq!(
            repo.files_with_conflict_markers(&conflict.conflicted_files),
            ["CHANGELOG.md"]
        );
        assert!(
            repo.base_commits_touching(&conflict)
                .unwrap()
                .contains("merged changelog entry")
        );

        repo.abort_rebase();
        assert!(!repo.rebase_in_progress().unwrap());
        assert_eq!(
            command::checked("git", ["rev-parse", "HEAD"], &repo.root).unwrap(),
            agent_commit
        );
        assert!(repo.dirty_paths().unwrap().is_empty());
    }

    #[test]
    fn resolved_base_conflict_continues_onto_the_latest_base() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, agent_commit) = conflicting_changelog_with_policy(directory.path(), true);
        let conflict = conflicted(
            repo.rebase_onto_remote_base(
                "agent/work",
                "main",
                &agent_commit,
                "token",
                "https://github.com",
            )
            .unwrap(),
        );

        std::fs::write(
            repo.root.join("CHANGELOG.md"),
            "# Changelog\n- merged entry\n- agent entry\n",
        )
        .unwrap();
        assert!(
            repo.files_with_conflict_markers(&conflict.conflicted_files)
                .is_empty()
        );
        let reconciled = reconciled(repo.continue_rebase(&conflict).unwrap());

        assert_eq!(reconciled.kind, ReconciliationKind::Rebased);
        repo.validate_publication_identity(&reconciled.commit)
            .unwrap();
        assert!(!repo.rebase_in_progress().unwrap());
        assert!(
            repo.is_ancestor(&conflict.base_ref, &reconciled.commit)
                .unwrap()
        );
        assert_eq!(
            command::checked("git", ["branch", "--show-current"], &repo.root).unwrap(),
            "agent/work"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join("CHANGELOG.md")).unwrap(),
            "# Changelog\n- merged entry\n- agent entry\n"
        );
    }

    #[test]
    fn git_hints_are_removed_from_rebase_output() {
        let output = "Rebasing (1/1)\nerror: could not apply 1234567... agent work\nhint: Resolve all conflicts manually\n  hint: or run git rebase --abort\nCONFLICT (content): Merge conflict in CHANGELOG.md";
        let cleaned = without_git_hints(output);
        assert!(!cleaned.contains("hint:"));
        assert!(cleaned.contains("CONFLICT (content)"));
    }

    /// An agent branch and a newer `main` that both appended to CHANGELOG.md.
    fn conflicting_changelog(directory: &Path) -> (Repo, String) {
        conflicting_changelog_with_policy(directory, false)
    }

    fn conflicting_changelog_with_policy(
        directory: &Path,
        deployment_policy: bool,
    ) -> (Repo, String) {
        let (repo, remote) = initialized_repository(directory);
        std::fs::write(repo.root.join("CHANGELOG.md"), "# Changelog\n").unwrap();
        commit_all(&repo.root, "changelog");
        command::checked("git", ["push", "origin", "main"], &repo.root).unwrap();
        command::checked("git", ["switch", "-c", "agent/work"], &repo.root).unwrap();
        std::fs::write(
            repo.root.join("CHANGELOG.md"),
            "# Changelog\n- agent entry\n",
        )
        .unwrap();
        let agent_commit = if deployment_policy {
            configure_deployment_identity(&repo.root);
            repo.commit_paths(&["CHANGELOG.md".into()], "agent work")
                .unwrap()
        } else {
            commit_all(&repo.root, "agent work")
        };

        let collaborator = directory.join("collaborator");
        clone_branch(&remote, &collaborator);
        std::fs::write(
            collaborator.join("CHANGELOG.md"),
            "# Changelog\n- merged entry\n",
        )
        .unwrap();
        commit_all(&collaborator, "merged changelog entry");
        command::checked("git", ["push", "origin", "main"], &collaborator).unwrap();
        (repo, agent_commit)
    }

    fn reconciled(rebase: BaseRebase) -> ReconciledCommit {
        match rebase {
            BaseRebase::Reconciled(reconciled) => reconciled,
            BaseRebase::Conflicted(conflict) => panic!("unexpected conflict: {conflict:?}"),
        }
    }

    fn conflicted(rebase: BaseRebase) -> BaseConflict {
        match rebase {
            BaseRebase::Conflicted(conflict) => conflict,
            BaseRebase::Reconciled(reconciled) => panic!("unexpected rebase: {reconciled:?}"),
        }
    }

    fn initialized_repository(directory: &Path) -> (Repo, PathBuf) {
        let remote = directory.join("remote.git");
        let local = directory.join("local");
        command::checked(
            "git",
            ["init", "--bare", remote.to_str().unwrap()],
            directory,
        )
        .unwrap();
        command::checked(
            "git",
            ["init", "--initial-branch=main", local.to_str().unwrap()],
            directory,
        )
        .unwrap();
        configure_identity(&local);
        std::fs::write(local.join("file.txt"), "initial\n").unwrap();
        commit_all(&local, "initial");
        command::checked(
            "git",
            ["remote", "add", "origin", remote.to_str().unwrap()],
            &local,
        )
        .unwrap();
        command::checked("git", ["push", "-u", "origin", "main"], &local).unwrap();
        (Repo { root: local }, remote)
    }

    fn clone_branch(remote: &Path, target: &Path) {
        command::checked(
            "git",
            [
                "clone",
                "--branch",
                "main",
                remote.to_str().unwrap(),
                target.to_str().unwrap(),
            ],
            target.parent().unwrap(),
        )
        .unwrap();
        configure_identity(target);
    }

    #[test]
    fn deployment_identity_requires_a_complete_safe_pair() {
        assert!(validate_commit_identity(None, None).unwrap().is_none());
        assert!(validate_commit_identity(Some("Agent".into()), None).is_err());
        assert!(validate_commit_identity(None, Some("agent@example.com".into())).is_err());
        assert!(
            validate_commit_identity(
                Some("Agent <Other>".into()),
                Some("agent@example.com".into())
            )
            .is_err()
        );
        assert!(
            validate_commit_identity(
                Some("Agent".into()),
                Some("agent@example.com\nextra".into())
            )
            .is_err()
        );
        assert_eq!(
            validate_commit_identity(Some(" Agent ".into()), Some(" agent@example.com ".into()))
                .unwrap(),
            Some(("Agent".into(), "agent@example.com".into()))
        );
    }

    #[test]
    fn worker_policy_survives_a_fresh_clone_without_source_local_config() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let clone = temp.path().join("clone");
        std::fs::create_dir(&source).unwrap();
        command::checked("git", ["init"], &source).unwrap();
        configure_identity(&source);
        command::checked(
            "git",
            ["config", "rustgrid.commitName", "Source-only Policy"],
            &source,
        )
        .unwrap();
        command::checked(
            "git",
            ["config", "rustgrid.commitEmail", "source@example.com"],
            &source,
        )
        .unwrap();
        command::checked("git", ["commit", "--allow-empty", "-m", "initial"], &source).unwrap();
        command::checked(
            "git",
            ["clone", source.to_str().unwrap(), clone.to_str().unwrap()],
            temp.path(),
        )
        .unwrap();
        let repo = Repo { root: clone };
        let local = command::capture(
            "git",
            ["config", "--local", "--get", "rustgrid.commitEmail"],
            &repo.root,
        )
        .unwrap();
        assert!(!local.status.success());
        let identity = repo
            .commit_identity_with(
                Some("Worker Account".into()),
                Some("worker@example.com".into()),
            )
            .unwrap();
        assert_eq!(
            identity,
            Some(("Worker Account".into(), "worker@example.com".into()))
        );
        assert!(
            repo.commit_identity_with(Some("Worker Account".into()), None)
                .is_err()
        );
    }

    #[test]
    fn configured_deployment_identity_controls_commit_and_refuses_other_authors() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        command::checked("git", ["init"], root).unwrap();
        configure_identity(root);
        command::checked(
            "git",
            ["config", "rustgrid.commitName", "Deployment Account"],
            root,
        )
        .unwrap();
        command::checked(
            "git",
            [
                "config",
                "rustgrid.commitEmail",
                "123+deployment@users.noreply.github.com",
            ],
            root,
        )
        .unwrap();
        std::fs::write(root.join("file.txt"), "first").unwrap();
        let repo = Repo {
            root: root.to_path_buf(),
        };
        let commit = repo
            .commit_paths(&["file.txt".into()], "configured identity")
            .unwrap();
        repo.validate_publication_identity(&commit).unwrap();
        command::checked(
            "git",
            ["config", "rustgrid.commitEmail", "other@example.com"],
            root,
        )
        .unwrap();
        assert!(repo.validate_publication_identity(&commit).is_err());
    }

    fn configure_deployment_identity(root: &Path) {
        command::checked(
            "git",
            ["config", "rustgrid.commitName", "Deployment Account"],
            root,
        )
        .unwrap();
        command::checked(
            "git",
            ["config", "rustgrid.commitEmail", "deployment@example.com"],
            root,
        )
        .unwrap();
    }

    #[test]
    fn committer_policy_preserves_other_environment_and_original_author() {
        let directory = tempfile::tempdir().unwrap();
        let (repo, _) = initialized_repository(directory.path());
        configure_deployment_identity(&repo.root);
        let environment = repo
            .committer_environment(vec![
                ("GIT_EDITOR", "true".into()),
                ("GIT_CONFIG_VALUE_0", "authorization-placeholder".into()),
                ("GIT_AUTHOR_EMAIL", "original@example.com".into()),
            ])
            .unwrap();
        assert!(environment.contains(&("GIT_EDITOR", "true".into())));
        assert!(environment.contains(&("GIT_CONFIG_VALUE_0", "authorization-placeholder".into())));
        assert!(environment.contains(&("GIT_AUTHOR_EMAIL", "original@example.com".into())));
        assert!(environment.contains(&("GIT_COMMITTER_NAME", "Deployment Account".into())));
        assert!(environment.contains(&("GIT_COMMITTER_EMAIL", "deployment@example.com".into())));
    }

    fn configure_identity(root: &Path) {
        command::checked("git", ["config", "user.email", "agent@example.com"], root).unwrap();
        command::checked("git", ["config", "user.name", "Agent Test"], root).unwrap();
    }

    fn commit_all(root: &Path, message: &str) -> String {
        command::checked("git", ["add", "--all"], root).unwrap();
        command::checked("git", ["commit", "-m", message], root).unwrap();
        command::checked("git", ["rev-parse", "HEAD"], root).unwrap()
    }
}
