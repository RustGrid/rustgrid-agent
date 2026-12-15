use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};

use crate::{command, git::Repo, journal::RunJournal, manifest::ExecutionManifest};

pub struct RunWorkspace {
    pub root: PathBuf,
    pub repo: Repo,
    resumed: bool,
}

pub struct RecoveryWorkspace {
    pub journal: RunJournal,
    pub workspace_id: String,
}

impl RunWorkspace {
    pub fn adopt_recovery(
        workspace_root: &Path,
        run_id: &str,
        ticket_id: &str,
        source_run_id: &str,
    ) -> Result<RecoveryWorkspace> {
        validate_run_id(run_id)?;
        validate_run_id(source_run_id)?;
        if run_id == source_run_id {
            bail!("a run cannot adopt its own recovery workspace");
        }
        let mut candidates = Vec::new();
        for entry in fs::read_dir(workspace_root)
            .with_context(|| format!("could not scan {}", workspace_root.display()))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(workspace_id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_run_id(&workspace_id).is_err() {
                continue;
            }
            let journal_path = entry.path().join("journal.json");
            let Ok(bytes) = fs::read(&journal_path) else {
                continue;
            };
            let Ok(journal) = serde_json::from_slice::<RunJournal>(&bytes) else {
                continue;
            };
            let is_source = journal.run_id == source_run_id;
            let is_idempotent = journal.run_id == run_id
                && journal.recovery_source_run_id.as_deref() == Some(source_run_id);
            if is_source || is_idempotent {
                candidates.push((workspace_id, journal_path));
            }
        }
        if candidates.len() != 1 {
            bail!(
                "expected exactly one recovery workspace for source run {source_run_id}, found {}",
                candidates.len()
            );
        }
        let (workspace_id, journal_path) = candidates.pop().expect("one candidate checked");
        let journal = RunJournal::adopt_recovery(&journal_path, run_id, ticket_id, source_run_id)?;
        Ok(RecoveryWorkspace {
            journal,
            workspace_id,
        })
    }

    pub fn prepare(
        workspace_root: &Path,
        run_id: &str,
        manifest: &ExecutionManifest,
        github_token: &str,
    ) -> Result<Self> {
        validate_run_id(run_id)?;
        let root = workspace_root.join(run_id);
        let repo_root = root.join("repo");
        fs::create_dir_all(&root)
            .with_context(|| format!("could not create workspace {}", root.display()))?;

        let resumed = repo_root.join(".git").exists();
        if !resumed {
            if repo_root.exists() {
                fs::remove_dir_all(&repo_root).with_context(|| {
                    format!("could not reset incomplete clone {}", repo_root.display())
                })?;
            }
            let authorization = STANDARD.encode(format!("x-access-token:{github_token}"));
            let base = manifest.default_branch.as_deref().unwrap_or("main");
            let output = command::capture_with_env(
                "git",
                [
                    "-c",
                    git_hooks_disabled(),
                    "clone",
                    "--branch",
                    base,
                    "--single-branch",
                    "--",
                    &manifest.clone_url,
                    repo_root.to_str().context("workspace path is not UTF-8")?,
                ],
                &root,
                [
                    ("GIT_CONFIG_COUNT", "1".to_owned()),
                    (
                        "GIT_CONFIG_KEY_0",
                        format!(
                            "http.{}/.extraheader",
                            manifest.web_base_url.trim_end_matches('/')
                        ),
                    ),
                    (
                        "GIT_CONFIG_VALUE_0",
                        format!("AUTHORIZATION: basic {authorization}"),
                    ),
                ],
            )?;
            if !output.status.success() {
                bail!("git clone exited with {}: {}", output.status, output.stderr);
            }
            record_base_commit(&root, &repo_root)?;
        }
        let repo = Repo { root: repo_root };
        let identity = manifest.repo_config()?;
        repo.verify_origin(&identity.owner, &identity.name)?;
        Ok(Self {
            root,
            repo,
            resumed,
        })
    }

    /// The CI workflow of the recorded base commit, as copied when the clone
    /// was made. `None` when the base commit has none or nothing was recorded.
    pub(crate) fn base_workflow(repo_root: &Path) -> Option<String> {
        let path = repo_root.parent()?.join(BASE_WORKFLOW_FILE);
        let workflow = fs::read_to_string(path).ok()?;
        (workflow.len() <= crate::gate_tools::MAX_WORKFLOW_BYTES).then_some(workflow)
    }

    /// The base commit recorded when the run's clone was made, before any
    /// agent could change its refs. `None` for a workspace that has none.
    pub(crate) fn base_commit(repo_root: &Path) -> Option<String> {
        let path = repo_root.parent()?.join(BASE_COMMIT_FILE);
        let commit = fs::read_to_string(path).ok()?;
        let commit = commit.trim();
        (matches!(commit.len(), 40 | 64) && commit.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| commit.to_owned())
    }

    pub fn journal_path(workspace_root: &Path, run_id: &str) -> Result<PathBuf> {
        validate_run_id(run_id)?;
        Ok(workspace_root.join(run_id).join("journal.json"))
    }

    pub fn resumed(&self) -> bool {
        self.resumed
    }

    pub fn cleanup(self) -> Result<()> {
        fs::remove_dir_all(&self.root)
            .with_context(|| format!("could not remove workspace {}", self.root.display()))
    }

    pub fn enforce_size_limit(&self, max_bytes: u64) -> Result<u64> {
        let size = directory_size(&self.root)?;
        if size > max_bytes {
            return Err(WorkspaceLimitExceeded {
                limit_bytes: max_bytes,
                used_bytes: Some(size),
            }
            .into());
        }
        Ok(size)
    }

    /// The number and total size of run workspaces kept under the root, such
    /// as failed runs retained for recovery.
    pub fn retained_usage(workspace_root: &Path) -> Result<(usize, u64)> {
        if !workspace_root.exists() {
            return Ok((0, 0));
        }
        let mut count = 0;
        let mut total = 0u64;
        for entry in fs::read_dir(workspace_root)
            .with_context(|| format!("could not scan {}", workspace_root.display()))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name
                .to_str()
                .is_none_or(|name| validate_run_id(name).is_err())
            {
                continue;
            }
            count += 1;
            total = total.saturating_add(directory_size(&entry.path())?);
        }
        Ok((count, total))
    }

    pub fn sweep_stale(
        workspace_root: &Path,
        retention: Duration,
        protected_run_ids: &HashSet<String>,
    ) -> Result<usize> {
        if !workspace_root.exists() {
            return Ok(0);
        }
        let mut removed = 0;
        for entry in fs::read_dir(workspace_root)
            .with_context(|| format!("could not scan {}", workspace_root.display()))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if validate_run_id(name).is_err() {
                continue;
            }
            let journal_run_is_protected = fs::read(entry.path().join("journal.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<RunJournal>(&bytes).ok())
                .is_some_and(|journal| protected_run_ids.contains(&journal.run_id));
            if protected_run_ids.contains(name) || journal_run_is_protected {
                continue;
            }
            let modified = entry.metadata()?.modified()?;
            if modified.elapsed().unwrap_or_default() >= retention {
                fs::remove_dir_all(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub fn recoverable_sandbox_names(
        workspace_root: &Path,
        retention: Duration,
    ) -> Result<HashSet<String>> {
        let mut recoverable = HashSet::new();
        if !workspace_root.exists() {
            return Ok(recoverable);
        }
        for entry in fs::read_dir(workspace_root)
            .with_context(|| format!("could not scan {}", workspace_root.display()))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(run_id) = name.to_str() else {
                continue;
            };
            if validate_run_id(run_id).is_err() {
                continue;
            }
            let journal_path = entry.path().join("journal.json");
            let Ok(metadata) = journal_path.metadata() else {
                continue;
            };
            if metadata.modified()?.elapsed().unwrap_or_default() >= retention {
                continue;
            }
            let Ok(bytes) = fs::read(&journal_path) else {
                continue;
            };
            let Ok(journal) = serde_json::from_slice::<RunJournal>(&bytes) else {
                continue;
            };
            if journal
                .executor
                .as_ref()
                .is_some_and(|executor| executor.state != "destroyed")
                && let Some(executor) = journal.executor
            {
                recoverable.insert(executor.id);
            }
        }
        Ok(recoverable)
    }
}

pub(crate) fn git_hooks_disabled() -> &'static str {
    #[cfg(windows)]
    {
        "core.hooksPath=NUL"
    }
    #[cfg(not(windows))]
    {
        "core.hooksPath=/dev/null"
    }
}

/// A run workspace grew past `max_workspace_bytes`. The worker stops the run
/// and reports it as a resource limit that needs operator action.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct WorkspaceLimitExceeded {
    pub limit_bytes: u64,
    /// Measured size when the worker checked after a step; unknown when the
    /// sandbox monitor stopped execution as soon as the limit was crossed.
    pub used_bytes: Option<u64>,
}

impl std::fmt::Display for WorkspaceLimitExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.used_bytes {
            Some(used) => write!(
                formatter,
                "run workspace uses {used} bytes, exceeding limit {}",
                self.limit_bytes
            ),
            None => write!(
                formatter,
                "sandbox workspace exceeded {} bytes",
                self.limit_bytes
            ),
        }
    }
}

impl std::error::Error for WorkspaceLimitExceeded {}

/// A size for operators, such as `20.0 GiB` or `512.0 MiB`.
pub fn human_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GiB", value / GIB)
    } else {
        format!("{:.1} MiB", value / MIB)
    }
}

/// The startup notice shown when retained run workspaces together use more
/// than one run's `max_workspace_bytes`; `None` otherwise.
pub fn retained_workspace_notice(
    workspace_root: &Path,
    count: usize,
    total_bytes: u64,
    max_workspace_bytes: u64,
    retention_hours: u64,
) -> Option<String> {
    if total_bytes <= max_workspace_bytes {
        return None;
    }
    Some(format!(
        "{count} retained run workspace(s) under {root} use {used}, more than max_workspace_bytes ({limit}). \
They are kept for recovery and removed automatically {retention_hours} hours after their last change (failed_workspace_retention_hours). \
To free the space now, stop the worker, check that no ticket still needs a run's work, remove the run directories you no longer need with `rm -rf {root}/<workspace-id>` and their stopped sandboxes with `sbx rm <name>`, then start the worker. See docs/operations.md#retained-workspaces.",
        root = workspace_root.display(),
        used = human_bytes(total_bytes),
        limit = human_bytes(max_workspace_bytes),
    ))
}

pub(crate) fn directory_size(path: &Path) -> Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_symlink() {
            total = total.saturating_add(metadata.len());
        } else if metadata.is_dir() {
            total = total.saturating_add(directory_size(&entry.path())?);
        } else if metadata.is_file() {
            total = total.saturating_add(metadata.len());
        }
    }
    Ok(total)
}

/// Beside the clone in the run workspace, which only the worker writes.
const BASE_COMMIT_FILE: &str = "base-commit";
/// The base commit's CI workflow, copied beside the clone with the commit.
const BASE_WORKFLOW_FILE: &str = "base-workflow.yml";

/// Records the commit the fresh clone checked out, the base branch's tip, so
/// later steps read the base from it rather than from refs the agent can move,
/// and copies that commit's CI workflow beside it. The copy is what the gate's
/// pins come from: the clone's object store is the agent's to write (a loose
/// object at the workflow's ID wins over the packed one, and git does not
/// re-hash on read), so reading the commit again later would trust it.
fn record_base_commit(workspace: &Path, repo_root: &Path) -> Result<()> {
    let commit = command::checked("git", ["rev-parse", "--verify", "HEAD^{commit}"], repo_root)?;
    let workflow = command::capture_with_env(
        "git",
        [
            "--no-replace-objects",
            "cat-file",
            "blob",
            &format!("{commit}:{}", crate::gate_tools::WORKFLOW),
        ],
        repo_root,
        [("GIT_NO_REPLACE_OBJECTS", "1".to_owned())],
    )
    .ok()
    .filter(|output| {
        output.status.success() && output.stdout.len() <= crate::gate_tools::MAX_WORKFLOW_BYTES
    });
    let workflow_path = workspace.join(BASE_WORKFLOW_FILE);
    match workflow {
        Some(output) => fs::write(&workflow_path, output.stdout),
        None => match fs::remove_file(&workflow_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    }
    .with_context(|| {
        format!(
            "could not record the base workflow in {}",
            workspace.display()
        )
    })?;
    fs::write(workspace.join(BASE_COMMIT_FILE), format!("{commit}\n")).with_context(|| {
        format!(
            "could not record the base commit in {}",
            workspace.display()
        )
    })
}

pub(crate) fn validate_run_id(run_id: &str) -> Result<()> {
    if run_id.is_empty()
        || !run_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
    {
        bail!("run ID is not safe for a workspace path");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::RunPhase;
    use crate::manifest::{ExecutionManifest, ManifestRun};
    use serde_json::json;

    #[test]
    fn rejects_workspace_path_traversal() {
        assert!(RunWorkspace::journal_path(Path::new("/tmp"), "../escape").is_err());
        assert!(RunWorkspace::journal_path(Path::new("/tmp"), "run-123").is_ok());
    }

    #[test]
    fn records_the_base_commit_outside_the_clone_before_the_agent_runs() {
        let workspace = tempfile::tempdir().unwrap();
        let repo_root = workspace.path().join("repo");
        fs::create_dir(&repo_root).unwrap();
        let git = |args: &[&str]| {
            command::checked(
                "git",
                ["-c", "user.name=t", "-c", "user.email=t@example.com"]
                    .iter()
                    .chain(args),
                &repo_root,
            )
            .unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        assert_eq!(RunWorkspace::base_commit(&repo_root), None);
        record_base_commit(workspace.path(), &repo_root).unwrap();
        // The agent's later commits and moved refs do not change it.
        git(&["commit", "-q", "--allow-empty", "-m", "agent"]);
        let own = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", &own]);
        assert_eq!(RunWorkspace::base_commit(&repo_root), Some(base));
        fs::write(workspace.path().join(BASE_COMMIT_FILE), "main\n").unwrap();
        assert_eq!(RunWorkspace::base_commit(&repo_root), None);
        // That base commit has no workflow, so none is recorded.
        assert_eq!(RunWorkspace::base_workflow(&repo_root), None);
    }

    #[test]
    fn the_base_workflow_is_copied_before_the_agent_can_forge_objects() {
        let workspace = tempfile::tempdir().unwrap();
        let repo_root = workspace.path().join("repo");
        fs::create_dir(&repo_root).unwrap();
        let git = |args: &[&str]| {
            command::checked(
                "git",
                ["-c", "user.name=t", "-c", "user.email=t@example.com"]
                    .iter()
                    .chain(args),
                &repo_root,
            )
            .unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        let workflow = repo_root.join(crate::gate_tools::WORKFLOW);
        fs::create_dir_all(workflow.parent().unwrap()).unwrap();
        fs::write(&workflow, "SQLX_VERSION: 0.8.6\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "ci"]);
        git(&["repack", "-adq"]);
        record_base_commit(workspace.path(), &repo_root).unwrap();
        let recorded = RunWorkspace::base_workflow(&repo_root);
        assert_eq!(recorded.as_deref(), Some("SQLX_VERSION: 0.8.6\n"));

        // The agent writes a loose object at the workflow blob's ID with
        // other content (it wins over the packed copy and git does not re-hash
        // it on read), commits its own pins and moves the refs.
        let blob = git(&[
            "rev-parse",
            &format!("HEAD:{}", crate::gate_tools::WORKFLOW),
        ]);
        let forged = b"SQLX_VERSION: 6.6.6\n";
        let mut object = format!("blob {}\0", forged.len()).into_bytes();
        object.extend_from_slice(forged);
        let loose = repo_root.join(".git/objects").join(&blob[..2]);
        fs::create_dir_all(&loose).unwrap();
        fs::write(loose.join(&blob[2..]), zlib_stored(&object)).unwrap();
        fs::write(&workflow, "SQLX_VERSION: 7.7.7\n").unwrap();
        git(&["commit", "-q", "-am", "own pins"]);
        let own = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", &own]);

        assert_eq!(RunWorkspace::base_workflow(&repo_root), recorded);
    }

    /// `data` as a zlib stream of stored (uncompressed) blocks.
    fn zlib_stored(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x78, 0x01];
        let chunks = data.chunks(0xffff).collect::<Vec<_>>();
        for (index, chunk) in chunks.iter().enumerate() {
            out.push(u8::from(index + 1 == chunks.len()));
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for byte in data {
            a = (a + u32::from(*byte)) % 65521;
            b = (b + a) % 65521;
        }
        out.extend_from_slice(&((b << 16) | a).to_be_bytes());
        out
    }

    #[test]
    fn creates_and_resumes_an_isolated_clone() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("RustGrid/example");
        fs::create_dir_all(&source).unwrap();
        command::checked("git", ["init", "--initial-branch=main"], &source).unwrap();
        command::checked(
            "git",
            ["config", "user.email", "agent@example.com"],
            &source,
        )
        .unwrap();
        command::checked("git", ["config", "user.name", "Agent Test"], &source).unwrap();
        fs::write(source.join("README.md"), "example\n").unwrap();
        command::checked("git", ["add", "README.md"], &source).unwrap();
        command::checked("git", ["commit", "-m", "initial"], &source).unwrap();
        let manifest = ExecutionManifest {
            manifest_version: 2,
            run: ManifestRun {
                maximum_duration_seconds: None,
                started_at: None,
                id: "run-1".into(),
                ticket_id: "ticket-1".into(),
                input_prompt: "Implement the ticket.".into(),
                attempt: 1,
                metadata: json!({}),
            },
            attachments: vec![],
            project_id: "project-1".into(),
            project_key: "RG".into(),
            project_name: "RustGrid".into(),
            ticket_id: "ticket-1".into(),
            ticket_key: "RG-1".into(),
            ticket_title: "Task".into(),
            repository_id: 1,
            repository: "RustGrid/example".into(),
            clone_url: source.to_string_lossy().into_owned(),
            web_base_url: "https://github.com".into(),
            installation_id: 1,
            default_branch: Some("main".into()),
            required_workflows: vec![],
            required_permissions: json!({}),
            execution_policy: json!({}),
            execution_policy_sha256: String::new(),
            architecture: None,
            hierarchy: None,
            time_budget: None,
        };
        let root = directory.path().join("workspaces");
        let first = RunWorkspace::prepare(&root, "run-1", &manifest, "token").unwrap();
        assert!(!first.resumed());
        assert!(first.repo.root.join("README.md").is_file());
        let second = RunWorkspace::prepare(&root, "run-1", &manifest, "token").unwrap();
        assert!(second.resumed());
        let error = second.enforce_size_limit(1).unwrap_err();
        let limit = error.downcast_ref::<WorkspaceLimitExceeded>().unwrap();
        assert_eq!(limit.limit_bytes, 1);
        assert!(limit.used_bytes.is_some_and(|used| used > 1));
    }

    #[cfg(unix)]
    #[test]
    fn workspace_accounting_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let outside = directory.path().join("outside");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("large"), vec![0u8; 1024 * 1024]).unwrap();
        symlink(&outside, workspace.join("escape")).unwrap();

        assert!(directory_size(&workspace).unwrap() < 1024 * 1024);
    }

    #[test]
    fn human_bytes_reports_gibibytes_and_mebibytes() {
        assert_eq!(human_bytes(21_474_836_480), "20.0 GiB");
        assert_eq!(human_bytes(5 * 1024 * 1024 * 1024), "5.0 GiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024 / 2), "1.5 GiB");
        assert_eq!(human_bytes(64 * 1024 * 1024), "64.0 MiB");
    }

    #[test]
    fn retained_workspace_notice_appears_only_above_the_limit() {
        let root = Path::new("/var/lib/rustgrid-agent/workspaces");
        let limit = 5 * 1024 * 1024 * 1024;
        assert_eq!(retained_workspace_notice(root, 2, limit, limit, 72), None);
        assert_eq!(retained_workspace_notice(root, 0, 0, limit, 72), None);

        let notice = retained_workspace_notice(root, 3, 3 * limit, limit, 72).unwrap();
        assert!(notice.contains("3 retained run workspace(s)"));
        assert!(notice.contains("use 15.0 GiB"));
        assert!(notice.contains("max_workspace_bytes (5.0 GiB)"));
        assert!(notice.contains("rm -rf /var/lib/rustgrid-agent/workspaces/<workspace-id>"));
    }

    #[test]
    fn retained_usage_counts_only_run_workspaces() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("workspaces");
        assert_eq!(RunWorkspace::retained_usage(&root).unwrap(), (0, 0));
        fs::create_dir_all(root.join("run-1/repo")).unwrap();
        fs::create_dir_all(root.join("run-2")).unwrap();
        fs::create_dir_all(root.join("not a run")).unwrap();
        fs::write(root.join("run-1/repo/large"), vec![0u8; 4096]).unwrap();
        fs::write(root.join("run-2/journal.json"), b"{}").unwrap();
        fs::write(root.join("not a run/ignored"), vec![0u8; 8192]).unwrap();
        fs::write(root.join("worker.lock"), vec![0u8; 8192]).unwrap();

        assert_eq!(RunWorkspace::retained_usage(&root).unwrap(), (2, 4098));
    }

    #[test]
    fn stale_sweep_never_removes_protected_active_runs() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("workspaces");
        fs::create_dir_all(root.join("active-run")).unwrap();
        fs::create_dir_all(root.join("expired-run")).unwrap();
        let protected = HashSet::from(["active-run".to_owned()]);

        let removed = RunWorkspace::sweep_stale(&root, Duration::ZERO, &protected).unwrap();

        assert_eq!(removed, 1);
        assert!(root.join("active-run").is_dir());
        assert!(!root.join("expired-run").exists());
    }

    #[test]
    fn stale_sweep_protects_an_adopted_attempt_in_a_stable_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("workspaces");
        let workspace = root.join("run-1");
        fs::create_dir_all(&workspace).unwrap();
        let mut journal =
            RunJournal::create(&workspace.join("journal.json"), "run-1", "ticket-1").unwrap();
        journal.checkpoint(RunPhase::Failed, 1).unwrap();
        journal
            .record_executor(
                "docker_sandbox",
                "rustgrid-0123456789abcdef0123456789abcdef",
                "retained",
            )
            .unwrap();
        RunWorkspace::adopt_recovery(&root, "run-2", "ticket-1", "run-1").unwrap();

        let removed =
            RunWorkspace::sweep_stale(&root, Duration::ZERO, &HashSet::from(["run-2".to_owned()]))
                .unwrap();

        assert_eq!(removed, 0);
        assert!(workspace.exists());
    }

    #[test]
    fn recent_retained_executor_is_protected_for_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let run_root = directory.path().join("run-1");
        fs::create_dir_all(&run_root).unwrap();
        let mut journal =
            RunJournal::create(&run_root.join("journal.json"), "run-1", "ticket-1").unwrap();
        journal
            .record_executor("docker_sandbox", "rustgrid-run-1", "retained")
            .unwrap();

        assert_eq!(
            RunWorkspace::recoverable_sandbox_names(directory.path(), Duration::from_secs(60))
                .unwrap(),
            HashSet::from(["rustgrid-run-1".to_owned()])
        );

        journal
            .record_executor("docker_sandbox", "rustgrid-run-1", "destroyed")
            .unwrap();
        assert!(
            RunWorkspace::recoverable_sandbox_names(directory.path(), Duration::from_secs(60))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn retry_atomically_adopts_the_retained_workspace_without_moving_its_mount() {
        let directory = tempfile::tempdir().unwrap();
        let source_root = directory.path().join("run-1");
        fs::create_dir_all(source_root.join("repo")).unwrap();
        fs::write(source_root.join("repo/work.txt"), "salvage me").unwrap();
        let mut journal =
            RunJournal::create(&source_root.join("journal.json"), "run-1", "ticket-1").unwrap();
        journal.checkpoint(RunPhase::Failed, 9).unwrap();
        journal
            .record_executor(
                "docker_sandbox",
                "rustgrid-0123456789abcdef0123456789abcdef",
                "retained",
            )
            .unwrap();

        let mut adopted =
            RunWorkspace::adopt_recovery(directory.path(), "run-2", "ticket-1", "run-1").unwrap();

        assert!(source_root.exists());
        assert!(!directory.path().join("run-2").exists());
        assert_eq!(
            fs::read_to_string(source_root.join("repo/work.txt")).unwrap(),
            "salvage me"
        );
        assert_eq!(adopted.workspace_id, "run-1");
        assert_eq!(adopted.journal.run_id, "run-2");
        assert_eq!(adopted.journal.last_sequence, 0);
        assert!(
            RunWorkspace::adopt_recovery(directory.path(), "run-2", "ticket-1", "run-1").is_ok()
        );

        adopted.journal.checkpoint(RunPhase::Failed, 4).unwrap();
        let third =
            RunWorkspace::adopt_recovery(directory.path(), "run-3", "ticket-1", "run-2").unwrap();
        assert_eq!(third.workspace_id, "run-1");
        assert_eq!(third.journal.run_id, "run-3");
        assert_eq!(
            third.journal.recovery_source_run_id.as_deref(),
            Some("run-2")
        );
    }
}
