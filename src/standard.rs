//! Standard source mode (AGENT-114): a run's site source, read from and
//! handed back to RustGrid on the one managed route of ADD-731,
//! `GET` and `POST /agent-runs/{run_id}/standard-source`.
//!
//! RustGrid decides who may reach a site: the run was admitted to it when it
//! was handed over (ADD-739), and only the run's own managed worker is bound
//! to it. The worker learns the answer on the wire. A read that is refused
//! ends the run before any site data exists on this machine, and nothing in
//! the hand-over can grant what the route refuses.
//!
//! The source is a whole file tree, and RustGrid builds it: no site code
//! runs here. What changes the tree between the read and the submission is
//! the [`SiteStep`], which is given the folder holding the tree and nothing
//! else: no client, no credential, no configuration.
//!
//! An incomplete hand-over must never fall through to repository execution.
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    api::RustGridClient,
    config::{Config, ExecutorConfig},
    manifest::{ExecutionManifest, ExecutionPolicy},
};

pub(crate) type Step<T> = Result<T, &'static str>;

const DISABLED: &str = "Standard builds are disabled on this worker";
const POLICY: &str = "Standard requires a dedicated build policy";
const NOT_HOSTED: &str = "Standard requires a disposable hosted VM";
const NOT_BOUND_HERE: &str = "Standard requires this run's hosted gateway binding";
const NOT_SELECTED: &str = "Standard source mode is not set by the run's validated policy";
pub(crate) const SESSION: &str = "The run's agent session on the Standard site did not finish";
/// What a run reports when its agent verifiably left an existing site as it
/// is: nothing new was delivered, and what the site already had stands.
pub(crate) const UNTOUCHED: &str = "The agent session left the Standard site unchanged; its existing source and preview stand, and nothing was submitted";
/// A site with no source yet, and a session that added none: there is no
/// site, so the run delivered nothing.
const NO_OUTPUT: &str = "The Standard site has no source yet and the agent session added none; nothing was built (standard_no_output)";
const SCRATCH: &str = "Standard site folder could not be set up for the agent session";
const STOPPED: &str = "The run stopped before its Standard site source was submitted";
const SOURCE: &str = "Standard source could not be read";
const SOURCE_INVALID: &str = "Standard source answer was not a valid site tree";
const WORKSPACE: &str = "Standard site folder could not be prepared";
const TREE: &str = "Standard site folder holds something that is not a site file";
const TREE_LIMIT: &str = "Standard site is larger than this worker submits";
const SUMMARY: &str = "Standard site step gave no usable summary of its change";
const CREDENTIAL: &str = "Standard site holds this worker's credential; nothing was submitted";
const SUBMIT: &str = "Standard source could not be submitted";
const RECEIPT: &str = "Standard source route answered a submission with an invalid receipt";
const REDIRECT: &str = "Standard source route answered with a redirect, which is never followed";
const UNAUTHORIZED: &str = "Standard source route did not accept the worker credential";
const NOT_BOUND: &str = "Standard source refused: this worker is not the run's managed worker, or the run is not running on an approved model (standard_source_not_bound)";
const NOT_ADMITTED: &str =
    "Standard source refused: the run was not admitted to its site (standard_run_not_admitted)";
const LINEAGE_UNKNOWN: &str = "Standard source refused: the site's current version must be rebuilt by its owner first (standard_source_lineage_unknown)";
const INPUT_ERASED: &str =
    "Standard build refused: a file this build was made from was erased (build_input_erased)";
const HEAD_MOVED: &str =
    "Standard build refused: the site's source moved since this run read it (source_head_moved)";
const KEY_REUSED: &str = "Standard build refused: its idempotency key was already used for another request (idempotency_key_reused)";
const INVALID: &str = "Standard source route refused the request as invalid (validation_failed)";
const NOT_FOUND: &str = "Standard source route knows no such run, or Standard workspaces are off";
const TOO_LARGE: &str = "Standard site is larger than the server accepts in one request";
const RATE_LIMITED: &str = "Standard source route is rate limited";
const UNAVAILABLE: &str = "Standard site builds are not set up (standard_builds_unavailable)";

/// The contract's own bounds (rustgrid `standard_sites/site.rs`).
const MAX_FILES: usize = 10_000;
const MAX_PATH_BYTES: usize = 900;
/// The most source this worker holds and submits. The contract allows 250 MB;
/// the tree travels as hexadecimal inside one JSON body, twice in memory, so
/// the worker stops far below that.
const MAX_TREE_BYTES: u64 = 32 * 1024 * 1024;
/// A whole tree as hexadecimal, with room for its paths and punctuation.
const MAX_SOURCE_RESPONSE_BYTES: u64 = 2 * MAX_TREE_BYTES + 16 * 1024 * 1024;
const MAX_ANSWER_BYTES: u64 = 64 * 1024;
const MAX_SUMMARY_CHARS: usize = 300;

/// Whether the hand-over asks for Standard source mode. Only the validated
/// policy grants it ([`run`] checks that); run metadata that names it selects
/// this path too, so that it is refused here and not run as repository work.
pub(crate) fn selected(policy: &Value, metadata: &Value) -> bool {
    [policy, metadata]
        .into_iter()
        .any(|value| value.get("source_mode").and_then(Value::as_str) == Some("standard"))
}

/// One file of a site's source, as it travels: `StandardSourceFileDto`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct WireFile {
    path: String,
    /// The file's bytes, as lowercase hexadecimal.
    content_hex: String,
}

/// `StandardSourceResponse`.
#[derive(Debug, Deserialize)]
struct SourceResponse {
    /// The revision the run builds on; null before the site's first build.
    #[serde(default)]
    head: Option<String>,
    files: Vec<WireFile>,
    /// The bound run's own accepted submission; absent on legacy servers.
    #[serde(default)]
    submission: Option<AcceptedSubmission>,
}

/// The accepted submission from GET is not a POST replay.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct AcceptedSubmission {
    revision: String,
    release_id: String,
    pub outcome: BuildOutcome,
    version_id: Option<Uuid>,
    submitted_at: String,
}

impl AcceptedSubmission {
    fn valid(&self, head: Option<&str>) -> bool {
        is_revision(&self.revision)
            && head != Some(self.revision.as_str())
            && self.release_id.strip_prefix("rel_").is_some_and(|id| {
                id.len() == 64
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            && match self.outcome {
                BuildOutcome::Built => self.version_id.is_some_and(|id| !id.is_nil()),
                BuildOutcome::Unchanged => self.version_id.is_none(),
            }
            && valid_submission_timestamp(&self.submitted_at)
    }

    pub(crate) fn message(&self) -> &'static str {
        match self.outcome {
            BuildOutcome::Built => {
                "RustGrid previously accepted this run's Standard site source and built a preview version"
            }
            BuildOutcome::Unchanged => {
                "RustGrid previously accepted this run's Standard site source without creating a new preview version"
            }
        }
    }
}

/// Chrono's UTC wire form for the submission time. Validate the shape before
/// the shared parser (which intentionally ignores the fractional seconds).
fn valid_submission_timestamp(value: &str) -> bool {
    let shape = regex::Regex::new(
        r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]{1,9})?(Z|\+00:00)$",
    )
    .expect("static timestamp pattern");
    shape.is_match(value) && crate::token::parse_rfc3339_utc(value).is_ok()
}

/// `SubmitStandardSourceRequest`: the whole tree, not a patch.
#[derive(Debug, Serialize)]
struct SubmitRequest<'a> {
    expected_head: Option<&'a str>,
    files: &'a [WireFile],
    summary: &'a str,
    idempotency_key: &'a str,
}

/// `StandardBuildOutcomeDto`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BuildOutcome {
    /// A new preview version serves the new release.
    Built,
    /// The latest preview already serves exactly this release.
    Unchanged,
}

/// `SubmitStandardSourceResponse`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct Receipt {
    /// The site's new head.
    pub revision: String,
    pub release_id: String,
    pub outcome: BuildOutcome,
    /// The preview version the build made, when it made one.
    #[serde(default)]
    pub version_id: Option<Uuid>,
    /// RustGrid had already answered this very submission.
    pub replayed: bool,
}

impl Receipt {
    /// What the run reports, in fixed words.
    pub(crate) fn message(&self) -> &'static str {
        match (self.outcome, self.replayed) {
            (BuildOutcome::Built, false) => {
                "Submitted the Standard site source; a new preview version was built"
            }
            (BuildOutcome::Built, true) => {
                "The Standard site source was already submitted; its preview version stands"
            }
            (BuildOutcome::Unchanged, false) => {
                "Submitted the Standard site source; the latest preview already serves this release"
            }
            (BuildOutcome::Unchanged, true) => {
                "The Standard site source was already submitted; the latest preview already serves this release"
            }
        }
    }
}

/// A site's source as files: paths sorted, each unique.
type Tree = Vec<(String, Vec<u8>)>;

/// Proof that a run's session verifiably left an existing site unchanged.
/// Only [`run`] makes one, and only in that case.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct LeftUnchanged(());

/// How a Standard run that was not refused ended.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Delivery {
    /// The folder was submitted, and RustGrid answered.
    Submitted(Receipt),
    /// RustGrid already accepted this run's source; no new session or POST.
    Recovered(AcceptedSubmission),
    /// Nothing was submitted: the site RustGrid served stands as it is.
    Unchanged(LeftUnchanged),
}

/// What changes the tree: it is given the folder and returns the summary of
/// its change, or `None` when it changed nothing and nothing is to be sent.
/// A delivered run's step is the run's model session ([`session`]).
pub(crate) type SiteStep<'a> = &'a mut dyn FnMut(&Path) -> Step<Option<String>>;

/// Whether this worker was started with Standard builds on. Off by default.
fn enabled() -> bool {
    #[cfg(test)]
    if tests::ENABLED.with(std::cell::Cell::get) {
        return true;
    }
    std::env::var_os("RUSTGRID_STANDARD_ENABLED").as_deref() == Some("1".as_ref())
}

/// Runs a delivered Standard run: `site_step` changes the site in a private
/// folder inside `workspace`, the run's own directory, and the folder is
/// submitted for RustGrid to build. [`Delivery::Unchanged`] when the step
/// left an existing site unchanged: nothing is submitted then.
pub(crate) fn execute(
    api: &RustGridClient,
    config: &Config,
    manifest: &ExecutionManifest,
    policy: &ExecutionPolicy,
    running: &AtomicBool,
    workspace: &Path,
    site_step: SiteStep<'_>,
) -> Step<Delivery> {
    run(
        api,
        config,
        manifest,
        policy,
        running,
        enabled(),
        workspace,
        site_step,
    )
}

/// The run's private site folder, removed with everything in it when the
/// attempt ends, however it ends.
struct SiteFolder(PathBuf);

impl SiteFolder {
    /// A new, empty folder: what an earlier attempt of the run left is gone.
    fn create(workspace: &Path) -> std::io::Result<Self> {
        let path = workspace.join("site");
        match fs::symlink_metadata(&path) {
            Ok(found) if found.is_dir() => fs::remove_dir_all(&path)?,
            Ok(_) => fs::remove_file(&path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::create_dir_all(workspace)?;
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for SiteFolder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    api: &RustGridClient,
    config: &Config,
    manifest: &ExecutionManifest,
    execution: &ExecutionPolicy,
    running: &AtomicBool,
    enabled: bool,
    workspace: &Path,
    site_step: SiteStep<'_>,
) -> Step<Delivery> {
    if !enabled {
        return Err(DISABLED);
    }
    if execution.uses_agents_api()
        || execution.quality_gate_policy.is_some()
        || !execution.quality_gates.is_empty()
        || !manifest.required_workflows.is_empty()
    {
        return Err(POLICY);
    }
    let id = manifest.run.id.as_str();
    let ExecutorConfig::DisposableVm { .. } = &config.executor else {
        return Err(NOT_HOSTED);
    };
    if config.hosted_run_id.as_deref() != Some(id) || !execution.uses_model_gateway() {
        return Err(NOT_BOUND_HERE);
    }
    let run = Uuid::parse_str(id).map_err(|_| NOT_BOUND_HERE)?;
    // Only the policy the manifest's hash covers selects the mode.
    if manifest.execution_policy["source_mode"] != "standard"
        || manifest
            .run
            .metadata
            .get("source_mode")
            .is_some_and(|mode| mode != "standard")
    {
        return Err(NOT_SELECTED);
    }
    let live = || {
        if running.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(STOPPED)
        }
    };
    live()?;

    // The read is where RustGrid admits or refuses this worker for this run.
    let (head, tree, submission) = read_source(api, run)?;
    live()?;
    // The route, not a local journal or model message, attests that this
    // admitted run already submitted. Do not spend or submit a second time.
    if let Some(submission) = submission {
        return Ok(Delivery::Recovered(submission));
    }
    let folder = SiteFolder::create(workspace).map_err(|_| WORKSPACE)?;
    write_tree(&folder.0, &tree).map_err(|_| WORKSPACE)?;
    // Without a single file there is no site yet, and no preview of one.
    let unbuilt = tree.is_empty();
    drop(tree);
    live()?;

    let Some(summary) = site_step(&folder.0)? else {
        // Leaving an existing site as it is delivers nothing new but takes
        // nothing away. Leaving no site as it is delivers nothing at all.
        return if unbuilt {
            Err(NO_OUTPUT)
        } else {
            Ok(Delivery::Unchanged(LeftUnchanged(())))
        };
    };
    let summary = summary.trim();
    if summary.is_empty()
        || summary.chars().count() > MAX_SUMMARY_CHARS
        || summary.chars().any(char::is_control)
    {
        return Err(SUMMARY);
    }
    let tree = collect_tree(&folder.0)?;
    let leaked = |bytes: &[u8]| api.credential_appears_in(bytes);
    if leaked(summary.as_bytes())
        || tree
            .iter()
            .any(|(path, bytes)| leaked(path.as_bytes()) || leaked(bytes))
    {
        return Err(CREDENTIAL);
    }
    live()?;
    submit(api, run, head.as_deref(), &tree, summary).map(Delivery::Submitted)
}

/// `GET`: the head the run builds on and the tree at it.
fn read_source(
    api: &RustGridClient,
    run: Uuid,
) -> Step<(Option<String>, Tree, Option<AcceptedSubmission>)> {
    let (status, body) = api
        .standard_source_call(run, None, MAX_SOURCE_RESPONSE_BYTES)
        .map_err(|_| SOURCE)?;
    if status != StatusCode::OK {
        return Err(refusal(status, &body, SOURCE));
    }
    let source: SourceResponse = serde_json::from_slice(&body).map_err(|_| SOURCE_INVALID)?;
    drop(body);
    if source
        .head
        .as_deref()
        .is_some_and(|head| !is_revision(head))
    {
        return Err(SOURCE_INVALID);
    }
    let mut tree = Tree::with_capacity(source.files.len());
    let mut total = 0u64;
    for file in source.files {
        let bytes = hex::decode(&file.content_hex).map_err(|_| SOURCE_INVALID)?;
        total = total.saturating_add(bytes.len() as u64);
        if !is_site_path(&file.path) || total > MAX_TREE_BYTES {
            return Err(SOURCE_INVALID);
        }
        tree.push((file.path, bytes));
    }
    tree.sort();
    if tree.len() > MAX_FILES || !is_consistent(&tree) {
        return Err(SOURCE_INVALID);
    }
    if source
        .submission
        .as_ref()
        .is_some_and(|submission| !submission.valid(source.head.as_deref()))
    {
        return Err(SOURCE_INVALID);
    }
    Ok((source.head, tree, source.submission))
}

/// `POST`: the whole tree, on the head the run read.
fn submit(
    api: &RustGridClient,
    run: Uuid,
    head: Option<&str>,
    tree: &Tree,
    summary: &str,
) -> Step<Receipt> {
    let key = idempotency_key(run, head, tree, summary);
    let files: Vec<WireFile> = tree
        .iter()
        .map(|(path, bytes)| WireFile {
            path: path.clone(),
            content_hex: hex::encode(bytes),
        })
        .collect();
    post(
        api,
        run,
        &SubmitRequest {
            expected_head: head,
            files: &files,
            summary,
            idempotency_key: &key,
        },
    )
}

fn post(api: &RustGridClient, run: Uuid, request: &SubmitRequest<'_>) -> Step<Receipt> {
    let body = serde_json::to_vec(request).map_err(|_| SUBMIT)?;
    let (status, answer) = api
        .standard_source_call(run, Some(&body), MAX_ANSWER_BYTES)
        .map_err(|_| SUBMIT)?;
    if status != StatusCode::OK {
        return Err(refusal(status, &answer, SUBMIT));
    }
    let receipt: Receipt = serde_json::from_slice(&answer).map_err(|_| RECEIPT)?;
    if !is_revision(&receipt.revision) || receipt.release_id.is_empty() {
        return Err(RECEIPT);
    }
    Ok(receipt)
}

/// The key of one submission: the run, the head it read, every file's path
/// and digest, and the summary, which is what RustGrid compares a repeat by.
/// The same work sent again (after a lost answer, or by a worker that started
/// over) therefore replays the first build, and different work never meets
/// an old key.
fn idempotency_key(run: Uuid, head: Option<&str>, tree: &Tree, summary: &str) -> String {
    let mut digest = Sha256::new();
    for part in [head.unwrap_or("-"), summary] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    for (path, bytes) in tree {
        digest.update((path.len() as u64).to_be_bytes());
        digest.update(path.as_bytes());
        digest.update(Sha256::digest(bytes));
    }
    format!("standard-source-{run}-{}", hex::encode(digest.finalize()))
}

/// What a refusal means, in fixed words: nothing RustGrid wrote in the body
/// is repeated, only its code is read.
fn refusal(status: StatusCode, body: &[u8], stage: &'static str) -> &'static str {
    // `ErrorEnvelope`: `code` and `details` beside a human `message` (and
    // its deprecated alias `error`, a string). Older bodies nest them.
    let envelope: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let field = |name: &str| {
        envelope
            .get(name)
            .or_else(|| envelope.get("error").and_then(|error| error.get(name)))
    };
    let code = field("code").and_then(Value::as_str).unwrap_or_default();
    match (status.as_u16(), code) {
        (300..=399, _) => REDIRECT,
        (_, "standard_source_not_bound") => NOT_BOUND,
        (_, "standard_run_not_admitted") => NOT_ADMITTED,
        (_, "standard_source_lineage_unknown") => LINEAGE_UNKNOWN,
        (_, "build_input_erased") => INPUT_ERASED,
        (_, "source_head_moved") => HEAD_MOVED,
        (_, "idempotency_key_reused") => KEY_REUSED,
        (_, "site_build_refused") => build_refusal(
            field("details")
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        (_, "validation_failed") => INVALID,
        (_, "standard_builds_unavailable") => UNAVAILABLE,
        (401, _) => UNAUTHORIZED,
        (403, _) => NOT_BOUND,
        (404, _) => NOT_FOUND,
        (413, _) => TOO_LARGE,
        (429, _) => RATE_LIMITED,
        _ => stage,
    }
}

/// `400 site_build_refused`, by the builder's own reason (rustgrid
/// `standard_sites/site.rs`, `RefusalReason`).
fn build_refusal(reason: &str) -> &'static str {
    match reason {
        "invalid_path" => "Standard build refused: a file path is not allowed (invalid_path)",
        "too_many_files" => "Standard build refused: the site has too many files (too_many_files)",
        "too_large" => "Standard build refused: the site is too large (too_large)",
        "duplicate_path" => "Standard build refused: a file path appears twice (duplicate_path)",
        "forbidden_file" => {
            "Standard build refused: credentials, keys, logs and dependency folders are not kept in a site (forbidden_file)"
        }
        "reserved_path" => {
            "Standard build refused: the site holds a file RustGrid generates (reserved_path)"
        }
        "recipe_invalid" => {
            "Standard build refused: rustgrid-site.json is not a valid recipe (recipe_invalid)"
        }
        "recipe_missing" => {
            "Standard build refused: the site has no rustgrid-site.json recipe (recipe_missing)"
        }
        "empty_output" => {
            "Standard build refused: the recipe's output folder is empty (empty_output)"
        }
        "artifact_rejected" => {
            "Standard build refused: the built site was rejected (artifact_rejected)"
        }
        "no_page" => "Standard build refused: the built site has no HTML page (no_page)",
        "manifest_invalid" => {
            "Standard build refused: the release manifest is invalid (manifest_invalid)"
        }
        _ => "Standard build refused by the site builder (site_build_refused)",
    }
}

/// A source revision: forty lowercase hexadecimal digits.
fn is_revision(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The contract's path rule (rustgrid `SitePath::new`): relative,
/// `/`-separated printable ASCII, no empty, `.`, `..` or `.git` segment.
/// It is also what keeps a served path inside the site's folder.
fn is_site_path(path: &str) -> bool {
    let allowed = |b: u8| {
        (b.is_ascii_graphic() || b == b' ')
            && !matches!(
                b,
                b'\\' | b'"' | b'*' | b':' | b'<' | b'>' | b'?' | b'|' | b'%' | b'#'
            )
    };
    !path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && path.bytes().all(allowed)
        && path.split('/').all(|segment| {
            !(segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.starts_with(' ')
                || segment.ends_with(' ')
                || segment.eq_ignore_ascii_case(".git"))
        })
}

/// No path twice, and none that is also a folder of another.
fn is_consistent(tree: &Tree) -> bool {
    let paths: BTreeSet<&str> = tree.iter().map(|(path, _)| path.as_str()).collect();
    paths.len() == tree.len()
        && paths.iter().all(|path| {
            path.match_indices('/')
                .all(|(at, _)| !paths.contains(&path[..at]))
        })
}

fn write_tree(root: &Path, tree: &Tree) -> std::io::Result<()> {
    for (path, bytes) in tree {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .and_then(|mut file| std::io::Write::write_all(&mut file, bytes))?;
    }
    Ok(())
}

/// The folder as a tree: regular files only, sorted by path. A link, a
/// device or a name the contract does not allow refuses the whole tree; it
/// is never left out silently.
fn collect_tree(root: &Path) -> Step<Tree> {
    fn walk(dir: &Path, prefix: &str, tree: &mut Tree, total: &mut u64) -> Step<()> {
        for entry in fs::read_dir(dir).map_err(|_| TREE)? {
            let entry = entry.map_err(|_| TREE)?;
            let name = entry.file_name();
            let name = name.to_str().ok_or(TREE)?;
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            let kind = fs::symlink_metadata(entry.path()).map_err(|_| TREE)?;
            if !is_site_path(&path) {
                return Err(TREE);
            }
            if kind.is_dir() {
                walk(&entry.path(), &path, tree, total)?;
            } else if kind.is_file() {
                *total = total.saturating_add(kind.len());
                if tree.len() >= MAX_FILES || *total > MAX_TREE_BYTES {
                    return Err(TREE_LIMIT);
                }
                tree.push((path, fs::read(entry.path()).map_err(|_| TREE)?));
            } else {
                return Err(TREE);
            }
        }
        Ok(())
    }
    let mut tree = Tree::new();
    walk(root, "", &mut tree, &mut 0)?;
    tree.sort();
    Ok(tree)
}

#[cfg(test)]
mod readback_contract;
pub(crate) mod session;
#[cfg(test)]
pub(crate) mod tests;
