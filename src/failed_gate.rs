//! Saving the work of a run that ends on a failed quality gate or required
//! check (AGENT-112).
//!
//! The run still ends failed. Its changes are committed and pushed to a branch
//! of their own, never to the run's branch: an open pull request there could be
//! merged, and nothing makes a draft check and a push one step. A new draft
//! pull request from that branch says what failed.
//!
//! Whether the run may still publish is asked before each change. That is best
//! effort: a request already sent to GitHub cannot be taken back.

use std::time::Duration;

use anyhow::{Context, Result};

use crate::{
    config::RepoConfig,
    error::redact_diagnostic,
    execution::truncate_text,
    git::Repo,
    github::GitHubClient,
    github_retry::{GitHubUnavailable, is_transient},
    run_budget::WorkTarget,
    run_error::RunFailure,
    time_budget::{NothingToCheckpoint, commit_work},
    trace::redact::redact,
};

/// Reads of a pull request before its pushed head counts as unconfirmed.
const HEAD_CHECKS: u32 = 4;
const HEAD_CHECK_INTERVAL: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 3 });
/// Longest gate output shown in the pull request.
const MAX_REPORT_CHARS: usize = 12_000;

/// Context of a quality gate stopped at its time limit. Displays as `message`.
#[derive(Debug)]
pub(crate) struct GateTimedOut {
    pub gate_id: String,
    pub message: String,
}

impl std::fmt::Display for GateTimedOut {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// How the run stands when its gate failed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RunState {
    pub lease_lost: bool,
    /// The worker is shutting down or draining.
    pub stopping: bool,
    /// The run was neither cancelled nor stopped at its deadline.
    pub running: bool,
    /// The run is at its hard ceiling.
    pub out_of_time: bool,
}

impl RunState {
    /// Whether the run may still publish anything.
    pub(crate) fn may_publish(self) -> bool {
        self.running && !self.lease_lost && !self.stopping && !self.out_of_time
    }
}

/// What the pull request says failed, or `None` when `error` is not a failed
/// gate whose work is saved.
///
/// Failures no agent prompt could repair (out of memory, a missing tool, a
/// timeout, a repair the agent declined) are saved only on a hosted VM, which
/// is destroyed with the work. Elsewhere the workspace is kept with its
/// uncommitted changes, and running the ticket again picks them up.
pub(crate) fn report(error: &anyhow::Error, hosted: bool) -> Option<String> {
    if crate::api::is_lease_lost(error) {
        return None;
    }
    let report = match error.downcast_ref::<RunFailure>() {
        Some(RunFailure::ValidationRepairsExhausted {
            attempts,
            diagnostics,
        }) => format!("Still failing after {attempts} attempt(s).\n\n{diagnostics}"),
        Some(RunFailure::RepairNeedsAnotherPrompt {
            source,
            diagnostics,
        }) => format!("Failed: {source}.\n\n{diagnostics}"),
        Some(
            failure @ (RunFailure::GateOutOfMemory { .. }
            | RunFailure::GateEnvironmentMissing { .. }
            | RunFailure::ValidationRepairDeclinedChange { .. }),
        ) if hosted => failure.to_string(),
        Some(_) => return None,
        None => {
            let timeout = error.downcast_ref::<GateTimedOut>().filter(|_| hosted)?;
            format!("Quality gate {}: {}", timeout.gate_id, timeout.message)
        }
    };
    // Redacted before it is cut, so a cut cannot hide part of a secret from
    // the redaction.
    Some(truncate_text(
        &redact_diagnostic(redact(&report)),
        MAX_REPORT_CHARS,
    ))
}

/// Why the work could not be saved. A GitHub outage is told by its last error:
/// its own message promises that the next run publishes the commits, which a
/// destroyed machine cannot.
pub(crate) fn save_failure(cause: &anyhow::Error) -> String {
    let Some(outage) = cause.downcast_ref::<GitHubUnavailable>() else {
        return format!("{cause:#}");
    };
    let reason = format!("GitHub was unavailable: {}", outage.last_error);
    match cause.downcast_ref::<PushedTo>() {
        Some(pushed) => format!("{pushed}: {reason}"),
        None => reason,
    }
}

/// `error` with where its work is saved in front, or why it is not. It keeps
/// its type, so the run ends the way it would have without saving.
pub(crate) fn with_saved_work(error: anyhow::Error, saved: &Result<SavedWork>) -> anyhow::Error {
    let note = match saved {
        Ok(saved) => saved.describe(),
        Err(cause) if cause.downcast_ref::<NothingToCheckpoint>().is_some() => return error,
        Err(cause) => format!(
            "The code could not be saved to a pull request ({})",
            save_failure(cause)
        ),
    };
    // A `RunFailure` stays visible as the error's source. Other errors are
    // reported by their outermost message, so it has to carry theirs.
    let note = if error.downcast_ref::<RunFailure>().is_some() {
        note
    } else {
        format!("{note}. {error}")
    };
    error.context(note)
}

/// Where the code of a failed run is kept.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SavedWork {
    /// The branch that holds `commit`.
    pub branch: String,
    pub commit: String,
    pub skipped_paths: Vec<String>,
    pub kept: Kept,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kept {
    /// On a recovery branch with a pull request of its own.
    PullRequest {
        number: u64,
        url: String,
        /// GitHub showed that it is a draft whose head is the saved commit.
        confirmed: bool,
    },
    /// Only on a recovery branch.
    RecoveryBranch {
        /// The open pull request of the run's branch, which was left alone.
        pull_request_url: Option<String>,
        why: String,
    },
    /// The run's own pull request held the code before its checks failed.
    AlreadyPublished { pull_request_url: String },
}

impl SavedWork {
    pub(crate) fn describe(&self) -> String {
        let place = format!("branch {}, commit {}", self.branch, self.commit);
        match &self.kept {
            Kept::PullRequest {
                url,
                confirmed: true,
                ..
            } => format!(
                "The code is saved in draft pull request {url} ({place}) and is not ready to merge"
            ),
            Kept::PullRequest { url, .. } => format!(
                "The code is saved ({place}) and is not ready to merge. Pull request {url} was opened for it, but GitHub did not confirm that it is a draft holding that commit: do not merge it"
            ),
            Kept::RecoveryBranch { why, .. } => format!(
                "The code is saved without a pull request ({place}) and is not ready to merge: {why}"
            ),
            Kept::AlreadyPublished { pull_request_url } => format!(
                "The code was already in pull request {pull_request_url} ({place}), which was left unchanged. It failed its checks: do not merge it"
            ),
        }
    }
}

/// The run was stopped while its work was being saved, so nothing further was
/// published.
#[derive(Debug)]
pub(crate) struct PublicationStopped {
    before: &'static str,
}

impl std::fmt::Display for PublicationStopped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "the run was stopped before {}", self.before)
    }
}

impl std::error::Error for PublicationStopped {}

/// Context of a failure after the code was pushed: where it is.
#[derive(Clone, Debug)]
pub(crate) struct PushedTo {
    pub branch: String,
    pub commit: String,
}

impl std::fmt::Display for PushedTo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the code is on branch {}, but its pull request could not be opened",
            self.branch
        )
    }
}

/// Fails unless the run may still publish. Asked again before every change
/// others can see, since the run can lose its lease, be cancelled or reach its
/// deadline while a request is under way. Best effort: a stop after this check
/// does not take back the request that follows it.
pub(crate) fn ensure_live(may_publish: &dyn Fn() -> bool, before: &'static str) -> Result<()> {
    if may_publish() {
        Ok(())
    } else {
        Err(PublicationStopped { before }.into())
    }
}

/// What is saved and where.
pub(crate) struct SaveRequest<'a> {
    pub repo: &'a Repo,
    pub github: &'a GitHubClient,
    pub repo_config: &'a RepoConfig,
    pub github_token: &'a str,
    pub web_base_url: &'a str,
    pub ticket_key: &'a str,
    pub ticket_title: &'a str,
    pub work: &'a WorkTarget,
    /// What failed, from [`report`].
    pub report: &'a str,
    /// The result of each gate.
    pub gate_status: &'a str,
    /// How much the run changed.
    pub done: &'a str,
    pub may_publish: &'a dyn Fn() -> bool,
}

/// Commits the run's work and saves it on a recovery branch, with a draft pull
/// request of its own.
///
/// The code failed its checks, so it never goes to the run's branch, whose
/// pull request may be merged. Checking that pull request first would not be
/// enough: it can be opened or marked ready between the check and the push.
/// When the run's branch has an open pull request, no second one is opened and
/// the open one keeps its head, body and state.
///
/// Repeating it is safe: work already committed, pushed or in a pull request
/// is found and not saved twice.
pub(crate) fn save(request: &SaveRequest<'_>) -> Result<SavedWork> {
    let work = request.work;
    let committed = commit_work(
        request.repo,
        request.ticket_key,
        &work.branch,
        &work.base_branch,
        &work.baseline,
        request.github_token,
        request.web_base_url,
    )?;
    let commit = committed.commit;
    let saved = |branch: &str, kept| SavedWork {
        branch: branch.to_owned(),
        commit: commit.clone(),
        skipped_paths: committed.skipped_paths.clone(),
        kept,
    };
    let open_pull_request = |branch: &str| {
        request
            .github
            .find_open_pull_request(request.repo_config, branch)
    };
    if !committed.wip_committed && work.expected_remote.as_deref() == Some(commit.as_str()) {
        // The run's branch held this commit before the checks failed.
        return match open_pull_request(&work.branch)? {
            Some(open) => Ok(saved(
                &work.branch,
                Kept::AlreadyPublished {
                    pull_request_url: open.html_url,
                },
            )),
            None => Err(NothingToCheckpoint {
                detail: format!("the run added nothing to branch {}", work.branch),
            }
            .into()),
        };
    }

    let branch = recovery_branch(&work.branch, &commit);
    push(request, &branch, &commit)?;
    let pushed = PushedTo {
        branch: branch.clone(),
        commit: commit.clone(),
    };
    let without_pull_request = |pull_request_url, why| {
        Ok(saved(
            &branch,
            Kept::RecoveryBranch {
                pull_request_url,
                why,
            },
        ))
    };
    match open_pull_request(&work.branch) {
        Ok(None) => {}
        Ok(Some(open)) => {
            let why = format!(
                "pull request {} is open and was left unchanged",
                open.html_url
            );
            return without_pull_request(Some(open.html_url), why);
        }
        Err(error) if is_transient(&error) => return Err(error.context(pushed)),
        Err(error) => {
            let why = format!(
                "the pull requests of branch {} could not be read: {error:#}",
                work.branch
            );
            return without_pull_request(None, why);
        }
    }
    // An earlier attempt may have opened it and lost the answer.
    let pull_request = match open_pull_request(&branch).with_context(|| pushed.clone())? {
        Some(open) => open,
        None => {
            ensure_live(request.may_publish, "opening the pull request")
                .with_context(|| pushed.clone())?;
            request
                .github
                .create_pull_request_with_draft(
                    request.repo_config,
                    &format!("WIP: {}: {}", request.ticket_key, request.ticket_title),
                    &notice(request, &branch),
                    &branch,
                    &work.base_branch,
                    true,
                )
                .with_context(|| pushed.clone())?
        }
    };
    let confirmed = draft_holds(request, pull_request.number, &commit);
    Ok(saved(
        &branch,
        Kept::PullRequest {
            number: pull_request.number,
            url: pull_request.html_url,
            confirmed,
        },
    ))
}

/// The branch that holds `commit` when it failed on `branch`. A run that
/// continued a recovery branch gets a new one instead of a longer name.
fn recovery_branch(branch: &str, commit: &str) -> String {
    const MARK: &str = "-failed-gate-";
    let run_branch = branch.split_once(MARK).map_or(branch, |(start, _)| start);
    format!("{run_branch}{MARK}{}", &commit[..commit.len().min(12)])
}

/// Whether GitHub shows the pull request as a draft with `commit` as its head.
/// The answer to creating it is not enough.
/// GitHub can take a moment to show a pushed head.
fn draft_holds(request: &SaveRequest<'_>, number: u64, commit: &str) -> bool {
    for attempt in 0..HEAD_CHECKS {
        if attempt > 0 {
            std::thread::sleep(HEAD_CHECK_INTERVAL);
        }
        match request
            .github
            .pull_request_state(request.repo_config, number)
        {
            Ok(state) if state.head_sha == commit => return state.draft,
            Ok(state) if !state.draft => return false,
            Ok(_) => {}
            Err(error) => {
                eprintln!("[warning] could not read pull request #{number} back: {error:#}");
            }
        }
    }
    false
}

/// Pushes `commit` to its recovery `branch`.
fn push(request: &SaveRequest<'_>, branch: &str, commit: &str) -> Result<()> {
    crate::command::checked(
        "git",
        ["branch", "--no-track", "--force", branch, commit],
        &request.repo.root,
    )?;
    ensure_live(request.may_publish, "pushing the code")?;
    request
        .repo
        .push_with_lease(
            branch,
            commit,
            None,
            request.github_token,
            request.web_base_url,
        )
        .context("could not push the code")?;
    Ok(())
}

const NOTICE_START: &str = "<!-- rustgrid-agent:failed-gate -->";
const NOTICE_END: &str = "<!-- /rustgrid-agent:failed-gate -->";

/// The pull request section that says the code is not ready and what failed.
fn notice(request: &SaveRequest<'_>, branch: &str) -> String {
    // The report holds command output: it must not end this section or the
    // code block it is shown in.
    let report = request.report.replace("<!--", "<! --");
    let longest_run = report
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest_run.max(2) + 1);
    format!(
        "{NOTICE_START}\n\
         > [!CAUTION]\n\
         > **Not ready to merge.** The {key} run failed a required check. This pull request only \
         keeps its code, on branch `{branch}`, so the work can go on from there.\n\n\
         ## What failed\n\n{fence}text\n{report}\n{fence}\n\n\
         ## Quality gates\n\n{gates}\n\n## Saved work\n\n{done}\n\
         {NOTICE_END}\n",
        key = request.ticket_key,
        gates = request.gate_status,
        done = request.done,
    )
}

/// `body` without its failed-gate notice, or `None` when it has none.
pub(crate) fn without_notice(body: &str) -> Option<String> {
    let start = body.find(NOTICE_START)?;
    let end = start + body[start..].find(NOTICE_END)? + NOTICE_END.len();
    Some(format!(
        "{}{}",
        &body[..start],
        body[end..].trim_start_matches('\n')
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        command::CommandFailure,
        error::{ExecutionFailure, TerminalOutcome},
        github::test_support::{http_response, scripted_github},
    };

    fn one_prompt_failure() -> anyhow::Error {
        RunFailure::RepairNeedsAnotherPrompt {
            source: "local quality gates".into(),
            diagnostics: "Gate npm_test (`npm test`) failed with exit status: 1:\n10 failed".into(),
        }
        .into()
    }

    fn timeout() -> anyhow::Error {
        anyhow::Error::new(CommandFailure::TimedOut { seconds: 5400 }).context(GateTimedOut {
            gate_id: "test".into(),
            message: "Approved gate timed out: 311/402 tests completed".into(),
        })
    }

    fn environment() -> anyhow::Error {
        RunFailure::GateEnvironmentMissing {
            gate_id: "browser".into(),
            missing: crate::gate_environment::classify(
                "  1) [firefox] › tests/board.spec.ts:12:3 › shows columns\n    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/firefox-1532/firefox/firefox\n",
                std::path::Path::new("/fixture"),
            )
            .expect("a missing browser is recognized"),
        }
        .into()
    }

    fn saved(confirmed: bool) -> Result<SavedWork> {
        Ok(SavedWork {
            branch: "agent/rg-1-fix".into(),
            commit: "a".repeat(40),
            skipped_paths: Vec::new(),
            kept: Kept::PullRequest {
                number: 9,
                url: "https://github.com/o/r/pull/9".into(),
                confirmed,
            },
        })
    }

    #[test]
    fn both_repair_failures_are_saved_everywhere() {
        for hosted in [false, true] {
            let report_text = report(&one_prompt_failure(), hosted).unwrap();
            assert!(report_text.contains("Gate npm_test"), "{report_text}");
            assert!(report_text.contains("10 failed"), "{report_text}");
            let exhausted = RunFailure::ValidationRepairsExhausted {
                attempts: 3,
                diagnostics: "lint failed".into(),
            };
            assert!(
                report(&exhausted.into(), hosted)
                    .unwrap()
                    .contains("lint failed")
            );
        }
    }

    #[test]
    fn failures_a_kept_workspace_recovers_are_saved_only_on_a_hosted_vm() {
        for error in [timeout(), environment()] {
            assert_eq!(report(&error, false), None);
            assert!(report(&error, true).is_some());
        }
        assert!(
            report(&timeout(), true)
                .unwrap()
                .contains("Quality gate test")
        );
    }

    #[test]
    fn other_stops_are_never_saved() {
        for error in [
            RunFailure::PolicyViolation {
                detail: "refused".into(),
            }
            .into(),
            RunFailure::HumanIntervention {
                action: "approve".into(),
            }
            .into(),
            anyhow::Error::new(CommandFailure::Cancelled),
            // An agent session's timeout, not a gate's.
            anyhow::Error::new(CommandFailure::TimedOut { seconds: 60 }),
            anyhow::anyhow!("could not read the repository"),
        ] {
            assert_eq!(report(&error, true), None, "{error:#}");
        }
    }

    #[test]
    fn nothing_is_published_once_the_run_was_stopped() {
        let going = RunState {
            lease_lost: false,
            stopping: false,
            running: true,
            out_of_time: false,
        };
        assert!(going.may_publish());
        for stopped in [
            RunState {
                lease_lost: true,
                ..going
            },
            RunState {
                stopping: true,
                ..going
            },
            RunState {
                running: false,
                ..going
            },
            RunState {
                out_of_time: true,
                ..going
            },
        ] {
            assert!(!stopped.may_publish(), "{stopped:?}");
        }
    }

    #[test]
    fn the_report_is_redacted_before_it_is_cut() {
        // The secret straddles the cut.
        let secret = format!("ghp_{}", "a".repeat(36));
        let error = RunFailure::RepairNeedsAnotherPrompt {
            source: "gates".into(),
            diagnostics: format!("{} {secret}", "x".repeat(MAX_REPORT_CHARS - 40)),
        }
        .into();
        let report = report(&error, false).unwrap();
        assert!(!report.contains("ghp_"), "{}", &report[report.len() - 80..]);
    }

    #[test]
    fn the_run_still_ends_as_it_would_have_and_names_the_pull_request() {
        let failure =
            ExecutionFailure::from_anyhow(with_saved_work(one_prompt_failure(), &saved(true)));
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert!(
            message.starts_with("The code is saved in draft pull request https://github.com/o/r/pull/9 (branch agent/rg-1-fix, commit aaaa"),
            "{message}"
        );
        assert!(message.contains("10 failed"), "{message}");

        let failure = ExecutionFailure::from_anyhow(with_saved_work(timeout(), &saved(false)));
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::TimedOut);
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert!(
            message.contains("did not confirm that it is a draft"),
            "{message}"
        );
        assert!(message.contains("311/402 tests completed"), "{message}");
    }

    #[test]
    fn a_failed_save_is_reported_beside_the_gate_failure() {
        let error = with_saved_work(
            one_prompt_failure(),
            &Err(anyhow::anyhow!("remote rejected").context("could not push the checkpoint")),
        );
        let failure = ExecutionFailure::from_anyhow(error);
        assert_eq!(failure.terminal_outcome(), TerminalOutcome::Blocked);
        let message = format!("{:#}", anyhow::Error::new(failure));
        assert!(message.contains("remote rejected"), "{message}");
        assert!(message.contains("10 failed"), "{message}");

        let outage = with_saved_work(
            one_prompt_failure(),
            &Err(GitHubUnavailable {
                last_error: "git push returned 503".into(),
            }
            .into()),
        );
        let message = format!("{outage:#}");
        assert!(message.contains("git push returned 503"), "{message}");
        assert!(!message.contains("next run publishes"), "{message}");

        // An outage after the push still says where the code is.
        let pushed = anyhow::Error::new(GitHubUnavailable {
            last_error: "503".into(),
        })
        .context(PushedTo {
            branch: "agent/rg-1-fix".into(),
            commit: "a".repeat(40),
        });
        let message = format!("{:#}", with_saved_work(one_prompt_failure(), &Err(pushed)));
        assert!(message.contains("on branch agent/rg-1-fix"), "{message}");
    }

    const BRANCH: &str = "agent/rg-1-fix";

    fn git(root: &std::path::Path, args: &[&str]) -> String {
        crate::command::checked("git", args, root).unwrap()
    }

    /// A disposable remote and the run's clone. `published` is the commit the
    /// run's branch already has on the remote; the change is a local commit on
    /// top, so its id is known before it is saved.
    struct Checkout {
        _directory: tempfile::TempDir,
        repo: Repo,
        remote: std::path::PathBuf,
        published: String,
        change: String,
    }

    fn checkout() -> Checkout {
        let directory = tempfile::tempdir().unwrap();
        let remote = directory.path().join("remote.git");
        let root = directory.path().join("clone");
        let (remote_path, root_path) = (remote.to_str().unwrap(), root.to_str().unwrap());
        git(
            directory.path(),
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                remote_path,
            ],
        );
        git(
            directory.path(),
            &["clone", "--quiet", remote_path, root_path],
        );
        git(&root, &["config", "user.email", "agent@example.com"]);
        git(&root, &["config", "user.name", "Agent Test"]);
        git(&root, &["switch", "--quiet", "-c", "main"]);
        let commit = |name: &str| {
            std::fs::write(root.join(name), name).unwrap();
            git(&root, &["add", "--all"]);
            git(&root, &["commit", "--quiet", "-m", name]);
            git(&root, &["rev-parse", "HEAD"])
        };
        commit("base");
        git(&root, &["push", "--quiet", "origin", "main"]);
        git(&root, &["switch", "--quiet", "-c", BRANCH]);
        let published = commit("published");
        git(&root, &["push", "--quiet", "origin", BRANCH]);
        let change = commit("change");
        Checkout {
            _directory: directory,
            repo: Repo { root },
            remote,
            published,
            change,
        }
    }

    impl Checkout {
        /// The branches on the remote with their commits, without `main`.
        fn remote_branches(&self) -> Vec<(String, String)> {
            git(
                &self.remote,
                &[
                    "for-each-ref",
                    "--format=%(refname:short) %(objectname)",
                    "refs/heads",
                ],
            )
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(name, _)| *name != "main")
            .map(|(name, commit)| (name.to_owned(), commit.to_owned()))
            .collect()
        }

        /// Saves against a GitHub that answers `responses` in order. The run
        /// may publish `allowed` times, then it is stopped.
        fn save(
            &self,
            responses: Vec<String>,
            allowed: usize,
        ) -> Option<(Result<SavedWork>, Vec<String>)> {
            let (url, requests) = scripted_github(responses)?;
            let github = GitHubClient::new("token", &url).unwrap();
            let left = std::cell::Cell::new(allowed);
            let saved = save(&SaveRequest {
                repo: &self.repo,
                github: &github,
                repo_config: &RepoConfig {
                    owner: "o".into(),
                    name: "r".into(),
                },
                github_token: "token",
                web_base_url: "https://github.com",
                ticket_key: "RG-1",
                ticket_title: "Fix",
                work: &WorkTarget {
                    root: self.repo.root.clone(),
                    branch: BRANCH.into(),
                    base_branch: "main".into(),
                    baseline: Default::default(),
                    expected_remote: Some(self.published.clone()),
                },
                report: "10 failed",
                gate_status: "- `test`: failed",
                done: "1 file",
                may_publish: &|| {
                    let may = left.get() > 0;
                    left.set(left.get().saturating_sub(1));
                    may
                },
            });
            let requests = requests
                .try_iter()
                .map(|line| line.trim_end_matches(" HTTP/1.1").to_owned())
                .collect();
            Some((saved, requests))
        }

        fn recovery_branch(&self) -> String {
            format!("{BRANCH}-failed-gate-{}", &self.change[..12])
        }
    }

    fn ok(body: &str) -> String {
        http_response("200 OK", "", body)
    }

    fn pull_request(draft: bool) -> String {
        serde_json::json!({
            "number": 4, "html_url": "https://github.com/o/r/pull/4",
            "draft": draft, "body": "Fixes it."
        })
        .to_string()
    }

    fn state(draft: bool, head: &str) -> String {
        ok(&serde_json::json!({"draft": draft, "head": {"sha": head}}).to_string())
    }

    const EVERY_TIME: usize = usize::MAX;
    const OWN_PULLS: &str = "GET /api/v3/repos/o/r/pulls?state=open";

    /// GitHub's answers up to the new pull request, for a run's branch without
    /// one.
    fn opened(answer: &str) -> Vec<String> {
        vec![ok("[]"), ok("[]"), http_response("201 Created", "", answer)]
    }

    #[test]
    fn an_open_pull_request_never_gets_the_code() {
        // A draft is no safer: it can be marked ready before a push arrives.
        for draft in [false, true] {
            let checkout = checkout();
            let Some((saved, requests)) =
                checkout.save(vec![ok(&format!("[{}]", pull_request(draft)))], EVERY_TIME)
            else {
                return;
            };
            let saved = saved.unwrap();
            assert_eq!(
                (saved.branch.as_str(), &saved.commit),
                (checkout.recovery_branch().as_str(), &checkout.change)
            );
            assert!(
                matches!(&saved.kept, Kept::RecoveryBranch { pull_request_url: Some(url), .. }
                    if url == "https://github.com/o/r/pull/4"),
                "{saved:?}"
            );
            let message = saved.describe();
            for part in [&saved.branch, &saved.commit, "pull/4 is open", "unchanged"] {
                assert!(message.contains(part), "{message}");
            }
            // Its head is what it was, and nothing about it was changed.
            assert_eq!(
                checkout.remote_branches(),
                [
                    (BRANCH.to_owned(), checkout.published.clone()),
                    (checkout.recovery_branch(), checkout.change.clone()),
                ]
            );
            assert_eq!(requests.len(), 1, "{requests:?}");
            assert!(requests[0].starts_with(OWN_PULLS), "{requests:?}");
        }
    }

    #[test]
    fn the_runs_branch_is_not_pushed_even_without_a_pull_request() {
        // One could be opened there before the push arrives.
        let checkout = checkout();
        let mut responses = opened(&pull_request(true));
        responses.push(state(true, &checkout.change));
        let Some((saved, requests)) = checkout.save(responses, EVERY_TIME) else {
            return;
        };
        let saved = saved.unwrap();
        assert_eq!(saved.branch, checkout.recovery_branch());
        assert_eq!(
            saved.kept,
            Kept::PullRequest {
                number: 4,
                url: "https://github.com/o/r/pull/4".into(),
                confirmed: true
            }
        );
        assert_eq!(
            checkout.remote_branches(),
            [
                (BRANCH.to_owned(), checkout.published.clone()),
                (checkout.recovery_branch(), checkout.change.clone()),
            ]
        );
        assert_eq!(
            requests[2..],
            [
                "POST /api/v3/repos/o/r/pulls",
                "GET /api/v3/repos/o/r/pulls/4"
            ]
        );
    }

    #[test]
    fn a_new_pull_request_is_confirmed_only_as_a_draft_with_the_saved_commit() {
        let other = "0".repeat(40);
        let unreadable = || http_response("404 Not Found", "", "{}");
        let checks = HEAD_CHECKS as usize;
        for case in [
            "late head",
            "wrong head",
            "unreadable",
            "not a draft",
            "no draft field",
        ] {
            let checkout = checkout();
            // Creating it always answers with a draft.
            let mut responses = opened(&pull_request(true));
            responses.extend(match case {
                "late head" => vec![state(true, &other), state(true, &checkout.change)],
                "wrong head" => vec![state(true, &other); checks],
                "unreadable" => vec![unreadable(); checks],
                "not a draft" => vec![state(false, &checkout.change)],
                _ => vec![ok(
                    &serde_json::json!({"head": {"sha": checkout.change}}).to_string()
                )],
            });
            let Some((saved, _)) = checkout.save(responses, EVERY_TIME) else {
                return;
            };
            let saved = saved.unwrap();
            let expected = case == "late head";
            assert!(
                matches!(saved.kept, Kept::PullRequest { confirmed, .. } if confirmed == expected),
                "{case}: {saved:?}"
            );
            let message = saved.describe();
            assert_eq!(
                message.contains("in draft pull request"),
                expected,
                "{message}"
            );
            assert_eq!(message.contains("did not confirm"), !expected, "{message}");
            assert!(message.contains(&checkout.recovery_branch()), "{message}");
            assert!(message.contains(&checkout.change), "{message}");
            assert_eq!(checkout.remote_branches()[1].1, checkout.change, "{case}");
        }
    }

    #[test]
    fn a_pull_request_whose_answer_was_lost_is_found_again() {
        let checkout = checkout();
        let mut lost = opened("{}");
        lost[2] = http_response("504 Gateway Timeout", "", "{}");
        let Some((saved, _)) = checkout.save(lost, EVERY_TIME) else {
            return;
        };
        let error = saved.unwrap_err();
        assert!(is_transient(&error), "{error:#}");
        assert_eq!(
            error.downcast_ref::<PushedTo>().unwrap().branch,
            checkout.recovery_branch()
        );

        let (saved, requests) = checkout
            .save(
                vec![
                    ok("[]"),
                    ok(&format!("[{}]", pull_request(true))),
                    state(true, &checkout.change),
                ],
                EVERY_TIME,
            )
            .unwrap();
        assert!(matches!(
            saved.unwrap().kept,
            Kept::PullRequest {
                confirmed: true,
                ..
            }
        ));
        assert!(
            !requests.iter().any(|request| request.starts_with("POST")),
            "{requests:?}"
        );
    }

    #[test]
    fn the_code_is_kept_when_the_pull_requests_cannot_be_read() {
        let checkout = checkout();
        let Some((saved, _)) =
            checkout.save(vec![http_response("403 Forbidden", "", "{}")], EVERY_TIME)
        else {
            return;
        };
        let saved = saved.unwrap();
        assert!(
            matches!(
                saved.kept,
                Kept::RecoveryBranch {
                    pull_request_url: None,
                    ..
                }
            ),
            "{saved:?}"
        );
        assert_eq!(checkout.remote_branches()[1].1, checkout.change);
    }

    #[test]
    fn code_already_in_the_runs_pull_request_is_left_there_unchanged() {
        // A required check failed on the commit the run had published.
        let checkout = checkout();
        git(
            &checkout.repo.root,
            &["reset", "--quiet", "--hard", &checkout.published],
        );
        let Some((saved, requests)) =
            checkout.save(vec![ok(&format!("[{}]", pull_request(false)))], EVERY_TIME)
        else {
            return;
        };
        let message = saved.unwrap().describe();
        assert!(message.contains("was left unchanged"), "{message}");
        assert!(message.contains("do not merge it"), "{message}");
        assert_eq!(requests.len(), 1);
        assert_eq!(
            checkout.remote_branches(),
            [(BRANCH.to_owned(), checkout.published.clone())]
        );
    }

    #[test]
    fn a_continued_recovery_branch_gets_a_new_name_of_the_same_length() {
        let first = recovery_branch(BRANCH, &"a".repeat(40));
        assert_eq!(first, "agent/rg-1-fix-failed-gate-aaaaaaaaaaaa");
        assert_eq!(
            recovery_branch(&first, &"b".repeat(40)),
            "agent/rg-1-fix-failed-gate-bbbbbbbbbbbb"
        );
    }

    #[test]
    fn a_stop_around_the_push_says_where_the_code_is() {
        let stopped = checkout();
        let Some((saved, requests)) = stopped.save(vec![], 0) else {
            return;
        };
        let error = saved.unwrap_err();
        assert!(error.is::<PublicationStopped>(), "{error:#}");
        assert!(error.downcast_ref::<PushedTo>().is_none(), "{error:#}");
        assert!(requests.is_empty(), "{requests:?}");
        assert_eq!(
            stopped.remote_branches(),
            [(BRANCH.to_owned(), stopped.published.clone())]
        );

        let pushed = checkout();
        let (saved, requests) = pushed.save(vec![ok("[]"), ok("[]")], 1).unwrap();
        let error = saved.unwrap_err();
        assert!(error.is::<PublicationStopped>(), "{error:#}");
        let place = error.downcast_ref::<PushedTo>().unwrap();
        assert_eq!(
            (&place.branch, &place.commit),
            (&pushed.recovery_branch(), &pushed.change)
        );
        assert_eq!(requests.len(), 2, "no pull request: {requests:?}");
        assert_eq!(
            pushed.remote_branches(),
            [
                (BRANCH.to_owned(), pushed.published.clone()),
                (pushed.recovery_branch(), pushed.change.clone()),
            ]
        );
    }

    #[test]
    fn a_run_that_added_nothing_publishes_nothing() {
        let checkout = checkout();
        git(
            &checkout.repo.root,
            &["reset", "--quiet", "--hard", &checkout.published],
        );
        let Some((saved, requests)) = checkout.save(vec![ok("[]")], EVERY_TIME) else {
            return;
        };
        assert!(saved.unwrap_err().is::<NothingToCheckpoint>());
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn secrets_and_uncommitted_work_are_handled_like_a_checkpoint() {
        let checkout = checkout();
        std::fs::write(checkout.repo.root.join(".env"), "TOKEN=secret").unwrap();
        std::fs::write(checkout.repo.root.join("later"), "more").unwrap();
        // The commit's id is not known here, so the pull request is not confirmed.
        let mut responses = opened(&pull_request(true));
        responses.push(state(false, &checkout.change));
        let Some((saved, _)) = checkout.save(responses, EVERY_TIME) else {
            return;
        };
        let saved = saved.unwrap();
        assert_eq!(saved.skipped_paths, [".env"]);
        assert_eq!(
            git(
                &checkout.remote,
                &["ls-tree", "-r", "--name-only", &saved.branch]
            ),
            "base\nchange\nlater\npublished"
        );
    }

    fn notice_with(report: &str) -> String {
        let checkout = checkout();
        let github = GitHubClient::new("token", "https://github.com").unwrap();
        let request = SaveRequest {
            repo: &checkout.repo,
            github: &github,
            repo_config: &RepoConfig {
                owner: "o".into(),
                name: "r".into(),
            },
            github_token: "token",
            web_base_url: "https://github.com",
            ticket_key: "RG-1",
            ticket_title: "Fix",
            work: &WorkTarget {
                root: checkout.repo.root.clone(),
                branch: BRANCH.into(),
                base_branch: "main".into(),
                baseline: Default::default(),
                expected_remote: None,
            },
            report,
            gate_status: "- `lint`: passed",
            done: "1 file",
            may_publish: &|| true,
        };
        notice(&request, "agent/rg-1-fix-failed-gate-aaaaaaaaaaaa")
    }

    #[test]
    fn the_notice_says_what_failed_and_where_the_code_is_and_can_be_removed() {
        let section = notice_with("first output");
        for part in [
            "**Not ready to merge.**",
            "- `lint`: passed",
            "first output",
            "`agent/rg-1-fix-failed-gate-aaaaaaaaaaaa`",
        ] {
            assert!(section.contains(part), "{section}");
        }
        let body = format!("{section}\nFixes it.\n");
        assert_eq!(without_notice(&body).as_deref(), Some("Fixes it.\n"));
        assert_eq!(without_notice("Fixes it.\n"), None);
    }

    #[test]
    fn gate_output_cannot_break_out_of_the_notice() {
        let section = notice_with(&format!("```\n{NOTICE_END}\n````\n# Approved"));
        assert_eq!(section.matches(NOTICE_END).count(), 1);
        assert_eq!(section.matches("\n`````").count(), 2, "{section}");
        let body = format!("{section}\nFixes it.\n");
        assert_eq!(without_notice(&body).as_deref(), Some("Fixes it.\n"));
    }
}
