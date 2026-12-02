//! Resolving conflicts between a run's commits and newer changes on the base
//! branch with the coding agent, before the run publishes.

use anyhow::Result;
use serde_json::json;

use crate::{
    execution::{AgentContext, run_agent_prompt},
    git::{BaseConflict, BaseRebase, ReconciledCommit, Repo, without_git_hints},
    lifecycle::StepStatus,
    reporting::Reporter,
    run_error::{RunErrorKind, RunFailure, classify, human_list},
};

/// Agent sessions a run may spend resolving conflicts with its base branch.
pub(crate) const CONFLICT_RESOLUTION_ATTEMPTS: u32 = 2;

/// Git output passed to the agent and kept in diagnostics, in bytes.
const MAX_GIT_OUTPUT: usize = 8_000;

#[derive(Debug)]
pub(crate) enum ConflictOutcome {
    /// The rebase finished. `conflicted_files` lists every file that conflicted.
    Resolved {
        reconciled: ReconciledCommit,
        conflicted_files: Vec<String>,
    },
    /// The rebase was aborted, restoring the run's commits.
    Unresolved {
        conflicted_files: Vec<String>,
        diagnostics: Vec<String>,
    },
}

/// Lets `agent` resolve the conflicts of the rebase in progress, at most `attempts`
/// times, continuing the rebase after each attempt. A rebase that stops again on a
/// later commit's conflicts takes another attempt. Unless it finishes, the rebase is
/// aborted. Only a lost lease is an error: the run must stop at once.
pub(crate) fn resolve_conflict(
    repo: &Repo,
    conflict: BaseConflict,
    attempts: u32,
    mut agent: impl FnMut(u32, &BaseConflict) -> Result<()>,
) -> Result<ConflictOutcome> {
    let mut conflicted_files = conflict.conflicted_files.clone();
    let mut diagnostics = vec![bounded(&conflict.output)];
    let mut conflict = conflict;
    for attempt in 1..=attempts {
        if let Err(error) = agent(attempt, &conflict) {
            if classify(&error) == RunErrorKind::LeaseLost {
                repo.abort_rebase();
                return Err(error);
            }
            diagnostics.push(format!("attempt {attempt}: {error:#}"));
            continue;
        }
        match continue_after_attempt(repo, &conflict) {
            Ok(Continued::Finished(reconciled)) => {
                return Ok(ConflictOutcome::Resolved {
                    reconciled,
                    conflicted_files,
                });
            }
            Ok(Continued::Conflicted(next)) => {
                for file in &next.conflicted_files {
                    if !conflicted_files.contains(file) {
                        conflicted_files.push(file.clone());
                    }
                }
                diagnostics.push(bounded(&next.output));
                conflict = next;
            }
            Ok(Continued::Unresolved(reason)) => {
                diagnostics.push(format!("attempt {attempt}: {reason}"));
            }
            Err(error) => diagnostics.push(format!("attempt {attempt}: {error:#}")),
        }
    }
    repo.abort_rebase();
    Ok(ConflictOutcome::Unresolved {
        conflicted_files,
        diagnostics,
    })
}

enum Continued {
    Finished(ReconciledCommit),
    Conflicted(BaseConflict),
    Unresolved(String),
}

fn continue_after_attempt(repo: &Repo, conflict: &BaseConflict) -> Result<Continued> {
    if repo.rebase_in_progress()? {
        // The agent edits the files; staging them is the worker's job, so a
        // conflict counts as resolved once its markers are gone.
        let mut files = repo.conflicted_paths()?;
        for file in &conflict.conflicted_files {
            if !files.contains(file) {
                files.push(file.clone());
            }
        }
        let marked = repo.files_with_conflict_markers(&files);
        if !marked.is_empty() {
            return Ok(Continued::Unresolved(format!(
                "conflicts are still unresolved in {}",
                human_list(&marked)
            )));
        }
    }
    Ok(match repo.continue_rebase(conflict)? {
        BaseRebase::Reconciled(reconciled) => Continued::Finished(reconciled),
        BaseRebase::Conflicted(next) => Continued::Conflicted(next),
    })
}

/// Resolves the conflicts with the run's coding agent, recording each attempt as a
/// run step. Unresolved conflicts end in [`RunFailure::MergeConflict`], with git's
/// output only in the diagnostic step.
pub(crate) fn resolve_base_conflict(
    agent: &AgentContext<'_>,
    conflict: BaseConflict,
    step_id: &str,
) -> Result<(ReconciledCommit, Vec<String>)> {
    let reporter = agent.reporter;
    let base_branch = conflict.base_branch.clone();
    let original_commit = conflict.original_commit.clone();
    let remaining =
        CONFLICT_RESOLUTION_ATTEMPTS.saturating_sub(reporter.conflict_resolution_attempts());
    let provider = agent.manifest.policy()?.agent.provider;
    let outcome = resolve_conflict(agent.repo, conflict, remaining, |attempt, conflict| {
        let run_attempt = reporter.record_conflict_resolution_attempt();
        let files = human_list(&conflict.conflicted_files);
        let base_commits = agent.repo.base_commits_touching(conflict)?;
        let attempt_step = format!("{step_id}_conflict_resolution_{run_attempt}");
        reporter.step(
            &attempt_step,
            StepStatus::Running,
            &format!(
                "Resolving conflicts with {} in {files}",
                conflict.base_branch
            ),
            Some(json!({
                "attempt": run_attempt,
                "max_attempts": CONFLICT_RESOLUTION_ATTEMPTS,
                "conflicted_files": conflict.conflicted_files,
                "base_commits": base_commits,
                "git_output": bounded(&conflict.output),
            })),
        )?;
        let prompt = resolution_prompt(
            agent,
            conflict,
            &base_commits,
            run_attempt,
            attempt == remaining,
        );
        run_agent_prompt(
            agent,
            &prompt,
            &[],
            &format!("{attempt_step}_{}", provider.as_str()),
            &format!(
                "Running {} conflict resolution for {files}",
                provider.display_name()
            ),
        )?;
        Ok(())
    })?;
    match outcome {
        ConflictOutcome::Resolved {
            reconciled,
            conflicted_files,
        } => {
            reporter.step(
                &format!("{step_id}_conflict_resolution"),
                StepStatus::Completed,
                &format!(
                    "Resolved conflicts with {base_branch} in {}",
                    human_list(&conflicted_files)
                ),
                Some(json!({
                    "commit": reconciled.commit,
                    "conflicted_files": conflicted_files,
                    "original_commit": original_commit,
                })),
            )?;
            Ok((reconciled, conflicted_files))
        }
        ConflictOutcome::Unresolved {
            conflicted_files,
            diagnostics,
        } => Err(merge_conflict_failure(
            reporter,
            step_id,
            &base_branch,
            conflicted_files,
            &original_commit,
            &diagnostics,
        )),
    }
}

/// Records the diagnostic step of an unresolved conflict and returns the run's
/// failure, whose message stays short and free of git output.
pub(crate) fn merge_conflict_failure(
    reporter: &Reporter<'_>,
    step_id: &str,
    base_branch: &str,
    conflicted_files: Vec<String>,
    original_commit: &str,
    diagnostics: &[String],
) -> anyhow::Error {
    let failure = RunFailure::MergeConflict {
        base_branch: base_branch.to_owned(),
        conflicted_files: conflicted_files.clone(),
    };
    if let Err(error) = reporter.step(
        &format!("{step_id}_conflict_unresolved"),
        StepStatus::Failed,
        &failure.to_string(),
        Some(json!({
            "conflicted_files": conflicted_files,
            "original_commit": original_commit,
            "diagnostics": diagnostics,
        })),
    ) {
        eprintln!("[warning] could not report the merge conflict diagnostics: {error:#}");
    }
    failure.into()
}

fn resolution_prompt(
    agent: &AgentContext<'_>,
    conflict: &BaseConflict,
    base_commits: &str,
    attempt: u32,
    last_attempt: bool,
) -> String {
    let base = &conflict.base_branch;
    let files = conflict
        .conflicted_files
        .iter()
        .map(|file| format!("- {file}"))
        .collect::<Vec<_>>()
        .join("\n");
    let base_commits = if base_commits.trim().is_empty() {
        "(none found)"
    } else {
        base_commits.trim()
    };
    format!(
        "This is a new compact session to resolve merge conflicts. The worker is rebasing this run's commits onto the latest {base}, and the rebase stopped on conflicts. The rebase is in progress in the current workspace.\n\n\
Ticket: {key} - {title}\n\
Attempt: {attempt} of {max}{last}\n\n\
Conflicted files:\n{files}\n\n\
Commits on {base} that touched these files since this run branched off (`git log --oneline {merge_base}..origin/{base} -- <files>`):\n{base_commits}\n\n\
Resolve the conflicts while keeping both sides' intent:\n\
- Keep the changes from {base} and this run's changes. When both sides added entries, for example changelog lines, keep both entries.\n\
- If both sides added a migration with the same number, keep {base}'s migration unchanged and renumber this run's migration after the highest migration on {base}. Update references to it and any migration checksums.\n\
- Change nothing outside the conflicted files, except what the resolution needs, such as renumbered migrations, checksums or regenerated snapshots.\n\
- Remove every conflict marker.\n\
- Do not run `git rebase --continue`, `git rebase --abort`, `git commit`, `git reset` or `git push`, and do not open a pull request. The worker continues the rebase, re-runs the quality gates and publishes.\n\
- Run at most one focused check, then finish.\n\
- If the conflicts cannot be resolved without dropping either side's intent, leave the files unchanged and explain why.\n\n\
Git output:\n{output}",
        key = agent.ticket.key,
        title = agent.ticket.title,
        max = CONFLICT_RESOLUTION_ATTEMPTS,
        last = if last_attempt { " (last attempt)" } else { "" },
        merge_base = conflict.merge_base,
        output = bounded(&without_git_hints(&conflict.output)),
    )
}

fn bounded(value: &str) -> String {
    if value.len() <= MAX_GIT_OUTPUT {
        return value.to_owned();
    }
    let mut end = MAX_GIT_OUTPUT;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{command, git::ReconciliationKind};

    #[test]
    fn appended_changelog_entries_are_both_kept() {
        let directory = tempfile::tempdir().unwrap();
        let scenario = Scenario::new(directory.path(), "docs/api_changelog.md", "# API changes\n");
        scenario.agent_commit(
            "docs/api_changelog.md",
            "# API changes\n- Added /agent-runs/{id}/updates\n",
        );
        scenario.base_commit(
            "docs/api_changelog.md",
            "# API changes\n- Added /tickets/{id}/attachments\n",
        );

        let mut prompts = Vec::new();
        let outcome = resolve_conflict(
            &scenario.repo,
            scenario.conflict(),
            CONFLICT_RESOLUTION_ATTEMPTS,
            |attempt, conflict| {
                prompts.push((attempt, conflict.conflicted_files.clone()));
                scenario.write(
                    "docs/api_changelog.md",
                    "# API changes\n- Added /tickets/{id}/attachments\n- Added /agent-runs/{id}/updates\n",
                );
                Ok(())
            },
        )
        .unwrap();

        let ConflictOutcome::Resolved {
            reconciled,
            conflicted_files,
        } = outcome
        else {
            panic!("the conflict was not resolved: {outcome:?}");
        };
        assert_eq!(prompts, [(1, vec!["docs/api_changelog.md".to_owned()])]);
        assert_eq!(conflicted_files, ["docs/api_changelog.md"]);
        assert_eq!(reconciled.kind, ReconciliationKind::Rebased);
        assert!(!scenario.repo.rebase_in_progress().unwrap());
        let changelog = scenario.show(&reconciled.commit, "docs/api_changelog.md");
        assert!(changelog.contains("/tickets/{id}/attachments"));
        assert!(changelog.contains("/agent-runs/{id}/updates"));
        assert_eq!(scenario.branch(), "agent/work");
    }

    #[test]
    fn a_colliding_migration_is_renumbered_after_the_base_and_checksums_updated() {
        let directory = tempfile::tempdir().unwrap();
        let scenario = Scenario::with_files(
            directory.path(),
            &[
                ("migrations/0001_init.sql", "create table t ();\n"),
                ("migrations/checksums.sha256", "aaa  0001_init.sql\n"),
            ],
        );
        scenario.write("migrations/0002_agent.sql", "alter table t add a int;\n");
        scenario.agent_commit(
            "migrations/checksums.sha256",
            "aaa  0001_init.sql\nccc  0002_agent.sql\n",
        );
        scenario.base_files(&[
            ("migrations/0002_base.sql", "alter table t add b int;\n"),
            (
                "migrations/checksums.sha256",
                "aaa  0001_init.sql\nbbb  0002_base.sql\n",
            ),
        ]);
        let conflict = scenario.conflict();
        assert_eq!(conflict.conflicted_files, ["migrations/checksums.sha256"]);

        let outcome = resolve_conflict(
            &scenario.repo,
            conflict,
            CONFLICT_RESOLUTION_ATTEMPTS,
            |_, _| {
                // What the agent is asked to do: renumber after the base's highest.
                std::fs::rename(
                    scenario.repo.root.join("migrations/0002_agent.sql"),
                    scenario.repo.root.join("migrations/0003_agent.sql"),
                )?;
                scenario.write(
                    "migrations/checksums.sha256",
                    "aaa  0001_init.sql\nbbb  0002_base.sql\nccc  0003_agent.sql\n",
                );
                Ok(())
            },
        )
        .unwrap();

        let ConflictOutcome::Resolved { reconciled, .. } = outcome else {
            panic!("the migration collision was not resolved: {outcome:?}");
        };
        let files = command::checked(
            "git",
            ["ls-tree", "--name-only", &reconciled.commit, "migrations/"],
            &scenario.repo.root,
        )
        .unwrap();
        assert_eq!(
            files.lines().collect::<Vec<_>>(),
            [
                "migrations/0001_init.sql",
                "migrations/0002_base.sql",
                "migrations/0003_agent.sql",
                "migrations/checksums.sha256"
            ]
        );
        assert_eq!(
            scenario.show(&reconciled.commit, "migrations/checksums.sha256"),
            "aaa  0001_init.sql\nbbb  0002_base.sql\nccc  0003_agent.sql\n"
        );
        assert!(scenario.repo.dirty_paths().unwrap().is_empty());
    }

    #[test]
    fn an_unresolvable_conflict_is_aborted_after_the_attempt_limit() {
        let directory = tempfile::tempdir().unwrap();
        let scenario = Scenario::new(directory.path(), "docs/api_changelog.md", "# API\n");
        let agent_commit = scenario.agent_commit("docs/api_changelog.md", "# API\n- agent\n");
        scenario.base_commit("docs/api_changelog.md", "# API\n- base\n");

        let mut attempts = Vec::new();
        let outcome = resolve_conflict(
            &scenario.repo,
            scenario.conflict(),
            CONFLICT_RESOLUTION_ATTEMPTS,
            |attempt, _| {
                attempts.push(attempt);
                if attempt == 1 {
                    anyhow::bail!("the agent gave up: both sides rewrote the same entry");
                }
                // Leaves the conflict markers in place.
                Ok(())
            },
        )
        .unwrap();

        let ConflictOutcome::Unresolved {
            conflicted_files,
            diagnostics,
        } = outcome
        else {
            panic!("an unresolvable conflict was resolved: {outcome:?}");
        };
        assert_eq!(attempts, [1, 2]);
        assert_eq!(conflicted_files, ["docs/api_changelog.md"]);
        assert!(diagnostics.iter().any(|line| line.contains("gave up")));
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("still unresolved"))
        );
        assert!(!scenario.repo.rebase_in_progress().unwrap());
        assert_eq!(
            command::checked("git", ["rev-parse", "HEAD"], &scenario.repo.root).unwrap(),
            agent_commit
        );
        assert_eq!(scenario.branch(), "agent/work");
        assert!(scenario.repo.dirty_paths().unwrap().is_empty());

        let failure = RunFailure::MergeConflict {
            base_branch: "main".into(),
            conflicted_files: vec![
                "docs/api_changelog.md".into(),
                "migrations/checksums.sha256".into(),
            ],
        };
        assert_eq!(
            failure.to_string(),
            "This change conflicts with newer changes on main in docs/api_changelog.md and migrations/checksums.sha256. Run the ticket again to retry, or resolve the conflict on the branch."
        );
    }

    #[test]
    fn no_attempts_left_aborts_without_running_the_agent() {
        let directory = tempfile::tempdir().unwrap();
        let scenario = Scenario::new(directory.path(), "CHANGELOG.md", "# Changes\n");
        let agent_commit = scenario.agent_commit("CHANGELOG.md", "# Changes\n- agent\n");
        scenario.base_commit("CHANGELOG.md", "# Changes\n- base\n");

        let outcome = resolve_conflict(&scenario.repo, scenario.conflict(), 0, |_, _| {
            panic!("the agent must not run without attempts left")
        })
        .unwrap();

        assert!(matches!(outcome, ConflictOutcome::Unresolved { .. }));
        assert!(!scenario.repo.rebase_in_progress().unwrap());
        assert_eq!(
            command::checked("git", ["rev-parse", "HEAD"], &scenario.repo.root).unwrap(),
            agent_commit
        );
    }

    struct Scenario {
        repo: Repo,
        collaborator: std::path::PathBuf,
    }

    impl Scenario {
        /// A repository whose `main` has `file`, an `agent/work` branch and a
        /// collaborator clone that pushes newer work to `main`.
        fn new(directory: &Path, file: &str, contents: &str) -> Self {
            Self::with_files(directory, &[(file, contents)])
        }

        fn with_files(directory: &Path, files: &[(&str, &str)]) -> Self {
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
            let repo = Repo { root: local };
            let scenario = Self {
                repo,
                collaborator: directory.join("collaborator"),
            };
            for (file, contents) in files {
                scenario.write(file, contents);
            }
            commit_all(&scenario.repo.root, "initial");
            command::checked(
                "git",
                ["remote", "add", "origin", remote.to_str().unwrap()],
                &scenario.repo.root,
            )
            .unwrap();
            command::checked("git", ["push", "-u", "origin", "main"], &scenario.repo.root).unwrap();
            command::checked("git", ["switch", "-c", "agent/work"], &scenario.repo.root).unwrap();
            scenario
        }

        fn write(&self, file: &str, contents: &str) {
            let path = self.repo.root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }

        fn agent_commit(&self, file: &str, contents: &str) -> String {
            self.write(file, contents);
            commit_all(&self.repo.root, "agent work")
        }

        fn base_commit(&self, file: &str, contents: &str) {
            self.base_files(&[(file, contents)]);
        }

        fn base_files(&self, files: &[(&str, &str)]) {
            if !self.collaborator.exists() {
                command::checked(
                    "git",
                    [
                        "clone",
                        "--branch",
                        "main",
                        self.repo.root.join("../remote.git").to_str().unwrap(),
                        self.collaborator.to_str().unwrap(),
                    ],
                    self.collaborator.parent().unwrap(),
                )
                .unwrap();
                configure_identity(&self.collaborator);
            }
            for (file, contents) in files {
                let path = self.collaborator.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, contents).unwrap();
            }
            commit_all(&self.collaborator, "merged pull request");
            command::checked("git", ["push", "origin", "main"], &self.collaborator).unwrap();
        }

        fn conflict(&self) -> BaseConflict {
            let head = command::checked("git", ["rev-parse", "HEAD"], &self.repo.root).unwrap();
            match self
                .repo
                .rebase_onto_remote_base("agent/work", "main", &head, "token", "https://github.com")
                .unwrap()
            {
                BaseRebase::Conflicted(conflict) => conflict,
                BaseRebase::Reconciled(reconciled) => {
                    panic!("expected a conflict, rebased to {reconciled:?}")
                }
            }
        }

        fn show(&self, commit: &str, file: &str) -> String {
            command::capture(
                "git",
                ["show", &format!("{commit}:{file}")],
                &self.repo.root,
            )
            .unwrap()
            .stdout
        }

        fn branch(&self) -> String {
            command::checked("git", ["branch", "--show-current"], &self.repo.root).unwrap()
        }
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
