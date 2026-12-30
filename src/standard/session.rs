//! The site step of a delivered Standard run: the run's own agent session,
//! working in the private site folder and nowhere else.
//!
//! It is the session every run has ([`execution::run_site_session`] is the
//! implementation session of a repository run): the same command from the
//! validated policy, the same run-scoped model gateway token, the same run
//! user, limits, trace and stop handling. It is given the folder, the
//! ticket's words and the run's instructions. It is never given the worker
//! credential, and it has no route to the site but the files in the folder.
//!
//! That session tells what an agent changed by asking Git, so the folder
//! gets a scratch index for as long as the session lasts. The index is the
//! session's change detection and nothing else: it is deleted before the
//! folder is read back, it is never sent, and a site is stored and exchanged
//! as its files.
use std::{fs, path::Path, sync::atomic::AtomicBool};

use anyhow::{Context, Result};

use super::{MAX_SUMMARY_CHARS, SCRATCH};
use crate::{
    api::{RustGridClient, Ticket},
    command,
    config::AppContext,
    execution::{self, AgentContext},
    executor::Executor,
    git::Repo,
    manifest::ExecutionManifest,
    mission::MissionClass,
    reporting::Reporter,
    workspace::git_hooks_disabled,
};

/// What the session of one delivered run works with.
pub(crate) struct SiteSession<'a> {
    pub app: &'a AppContext,
    pub api: &'a RustGridClient,
    pub reporter: &'a Reporter<'a>,
    pub running: &'a AtomicBool,
    pub manifest: &'a ExecutionManifest,
    pub executor: &'a Executor,
    pub ticket: &'a Ticket,
}

impl SiteSession<'_> {
    /// Lets the run's agent change the site in `folder`. The summary of the
    /// change, or `None` when the agent verifiably changed nothing.
    pub(crate) fn edit(&self, folder: &Path) -> Result<Option<String>> {
        let policy = self.manifest.policy()?;
        start_tracking(folder).context(SCRATCH)?;
        let repo = Repo {
            root: folder.to_path_buf(),
        };
        let baseline = repo.dirty_paths().context(SCRATCH)?;
        // A disposable VM is its own sandbox: preparing it starts nothing.
        let handle = self.executor.prepare(
            policy.agent.provider,
            &[],
            &self.manifest.run.id,
            folder,
            false,
            None,
            self.running,
        )?;
        let class = MissionClass::MultiFile;
        let changed = execution::run_site_session(
            &AgentContext {
                app: self.app,
                api: self.api,
                reporter: self.reporter,
                repo: &repo,
                running: self.running,
                manifest: self.manifest,
                executor: self.executor,
                executor_handle: &handle,
                mission_class: class,
                budget: class.budget(),
                baseline: &baseline,
                ticket: self.ticket,
            },
            &prompt(self.ticket, &self.manifest.run.input_prompt),
        )?;
        stop_tracking(folder).context(SCRATCH)?;
        Ok(changed.then(|| summary(self.ticket)))
    }
}

/// The scratch index the session's change detection needs, holding the tree
/// as RustGrid served it. Its identity and settings are its own: nothing of
/// the worker account's Git configuration is needed or signs anything.
fn start_tracking(folder: &Path) -> Result<()> {
    let git = |args: &[&str]| command::checked("git", args, folder).map(drop);
    git(&["-c", git_hooks_disabled(), "init", "--quiet"])?;
    for (name, value) in [
        ("user.name", "RustGrid site step"),
        ("user.email", "site-step@rustgrid.invalid"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        git(&["config", "--local", name, value])?;
    }
    git(&["add", "--all"])?;
    git(&[
        "-c",
        git_hooks_disabled(),
        "commit",
        "--quiet",
        "--allow-empty",
        "--no-verify",
        "--message",
        "The site as served",
    ])
}

/// Deletes the scratch index, whatever the session left in its place.
fn stop_tracking(folder: &Path) -> Result<()> {
    let index = folder.join(".git");
    match fs::symlink_metadata(&index) {
        Ok(found) if found.is_dir() => fs::remove_dir_all(&index)?,
        Ok(_) => fs::remove_file(&index)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// The change as a person named it: the ticket's title, as a repository
/// run's commit is named after it.
fn summary(ticket: &Ticket) -> String {
    ticket
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_SUMMARY_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// What the agent is asked: the ticket, the run's instructions and the rules
/// of a site folder. The declaration lines are the ones every session ends
/// with; RustGrid builds the site, so validation is deferred to it.
fn prompt(ticket: &Ticket, run_prompt: &str) -> String {
    format!(
        r#"You are changing a website for RustGrid ticket {key}. The site's whole source is the folder at the current working directory.

Ticket title:
{title}

Ticket description:
{description}

Run-specific instructions:
{run_prompt}

How a site folder works:
- `rustgrid-site.json` at the top of the folder is the build recipe: `{{"format":1,"builder":"static","output":"<folder>"}}`. The files under the output folder are published as they are; files outside it are kept with the source and not published. Create the recipe if the folder has none.
- RustGrid builds and previews the site from this folder after you finish. Nothing from it is run: do not add build scripts, package installs or server code, and do not try to build, serve or deploy the site yourself.
- Use plain files only: no symbolic links, no empty folders that matter, and no file or folder named `.git`. Name files with ASCII letters, digits, `.`, `-` and `_`, in folders separated by `/`.
- Do not put passwords, keys, tokens or other secrets in the site.

Change only files in this folder. Do not read or modify anything outside it, do not run Git commands, and do not expose environment variables or credentials. Make the smallest set of changes that fulfils the ticket, then look at the result once more before you finish.

Use `BLOCKED` only when the work cannot continue without a person's decision. End your final update with exactly:
RUSTGRID_AGENT_STATUS: BLOCKED
HUMAN_ACTION_REQUIRED: <the specific action a human must take>

Only if the site already is what the ticket asks for and you changed nothing: say what in the site already fulfils each point, run one check that shows it (for example `test -f <file>` or `grep -q <text> <file>`), and end your final update with exactly these lines instead. Do not invent a change.
RUSTGRID_NO_CHANGE: ALREADY_SATISFIED
RUSTGRID_FOCUSED_VALIDATION: PASSED
RUSTGRID_AGENT_STATUS: COMPLETED

When the site is changed as the ticket asks, end your final update with exactly:
RUSTGRID_IMPLEMENTATION_COMPLETE: YES
RUSTGRID_FOCUSED_VALIDATION: DEFERRED_TO_WORKER
RUSTGRID_VALIDATION_REASON: RustGrid builds and previews the site after this session
RUSTGRID_AGENT_STATUS: COMPLETED
"#,
        key = ticket.key,
        title = ticket.title,
        description = ticket.description.as_deref().unwrap_or("(none provided)"),
        run_prompt = if run_prompt.trim().is_empty() {
            "(none)"
        } else {
            run_prompt
        },
    )
}
