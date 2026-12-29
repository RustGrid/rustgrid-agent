use std::{
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    lifecycle::RunPhase, optimization::DependencyState, telemetry::AgentsApiUsageCheckpoint,
    token_consumption::TokenConsumption,
};

pub type JournalResult<T> = std::result::Result<T, JournalError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JournalOperation {
    Load,
    Persist,
    Validate,
    AdoptRecovery,
}

/// The filesystem step of a journal read or atomic replacement that failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JournalStep {
    Read,
    CreateDirectory,
    OpenTemporary,
    WriteTemporary,
    SyncTemporary,
    Replace,
    SyncDirectory,
}

impl JournalStep {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::CreateDirectory => "create_directory",
            Self::OpenTemporary => "open_temporary",
            Self::WriteTemporary => "write_temporary",
            Self::SyncTemporary => "sync_temporary",
            Self::Replace => "replace",
            Self::SyncDirectory => "sync_directory",
        }
    }

    const fn describe(self) -> &'static str {
        match self {
            Self::Read => "read the recovery journal journal.json",
            Self::CreateDirectory => "create the recovery journal's directory",
            Self::OpenTemporary => "open the recovery journal's temporary file journal.json.tmp",
            Self::WriteTemporary => "write the recovery journal's temporary file journal.json.tmp",
            Self::SyncTemporary => "sync the recovery journal's temporary file journal.json.tmp",
            Self::Replace => "replace journal.json with its temporary file journal.json.tmp",
            Self::SyncDirectory => {
                "sync the recovery journal's directory after journal.json was replaced"
            }
        }
    }
}

/// What the operating system answered to one journal filesystem step.
///
/// It keeps the step, the I/O error kind and the OS error code, and nothing
/// else: no path and none of the operating system's message text, so it is
/// safe to report to RustGrid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JournalIoFailure {
    pub step: JournalStep,
    pub kind: io::ErrorKind,
    pub os_error_code: Option<i32>,
}

impl JournalIoFailure {
    pub fn new(step: JournalStep, error: &io::Error) -> Self {
        Self {
            step,
            kind: error.kind(),
            os_error_code: error.raw_os_error(),
        }
    }

    /// Whether the failed step came after the rename. `journal.json` then
    /// already holds the new checkpoint, but the host did not confirm that
    /// the rename is durable: after a crash or power loss the file may hold
    /// either the new checkpoint or the one before it. A failure at any
    /// earlier step leaves `journal.json` as it was.
    pub const fn journal_replaced(&self) -> bool {
        matches!(self.step, JournalStep::SyncDirectory)
    }

    /// Whether repeating the step may succeed without anyone changing the
    /// host: an interrupted or timed-out call, a busy resource, or a
    /// momentary lack of file descriptors. Everything else, including every
    /// error this list does not name, is persistent.
    pub fn transient(&self) -> bool {
        matches!(
            self.kind,
            io::ErrorKind::Interrupted
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::TimedOut
                | io::ErrorKind::ResourceBusy
        ) || self.os_error_code.is_some_and(transient_os_error)
    }
}

#[cfg(unix)]
fn transient_os_error(code: i32) -> bool {
    [
        libc::EINTR,
        libc::EAGAIN,
        libc::EBUSY,
        libc::ETIMEDOUT,
        libc::ENFILE,
        libc::EMFILE,
    ]
    .contains(&code)
}

#[cfg(not(unix))]
fn transient_os_error(_code: i32) -> bool {
    false
}

impl fmt::Display for JournalIoFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "could not {}: {}",
            self.step.describe(),
            self.kind
        )?;
        match self.os_error_code {
            Some(code) => write!(formatter, " (os error {code})"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for JournalIoFailure {}

/// What `journal.json` holds after a journal operation failed. It is decided
/// by every attempt of the write and by the writes before it, not by the
/// step the last attempt stopped at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckpointState {
    /// No attempt got past the rename, and no earlier write is unconfirmed:
    /// the file holds the last checkpoint that was saved.
    PreviousKept,
    /// At least one attempt of this write renamed its contents over the
    /// file, and none after it was confirmed: the file holds this write, but
    /// the host did not confirm that it is durable.
    ReplacedUnconfirmed,
    /// No attempt of this write got past the rename, but an earlier write
    /// did without ever being confirmed: the file holds that earlier write,
    /// and the host did not confirm that it is durable.
    PreviousUnconfirmed,
}

impl CheckpointState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreviousKept => "previous_kept",
            Self::ReplacedUnconfirmed => "replaced_unconfirmed",
            Self::PreviousUnconfirmed => "previous_unconfirmed",
        }
    }
}

#[derive(Debug)]
pub struct JournalError {
    pub operation: JournalOperation,
    message: String,
    source: Option<JournalDiagnostic>,
    io: Option<JournalIoFailure>,
    attempts: u32,
    checkpoint: CheckpointState,
}

#[derive(Debug)]
struct JournalDiagnostic(String);

impl std::fmt::Display for JournalDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for JournalDiagnostic {}

impl JournalError {
    fn validation(message: impl Into<String>) -> Self {
        Self {
            operation: JournalOperation::Validate,
            message: message.into(),
            source: None,
            io: None,
            attempts: 1,
            checkpoint: CheckpointState::PreviousKept,
        }
    }

    fn from_anyhow(operation: JournalOperation, error: anyhow::Error) -> Self {
        Self::after_attempts(operation, error, 1)
    }

    fn after_attempts(operation: JournalOperation, error: anyhow::Error, attempts: u32) -> Self {
        let io = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<JournalIoFailure>())
            .copied();
        let message = match io {
            Some(io) if attempts > 1 => format!("{io}, after {attempts} attempts"),
            Some(io) => io.to_string(),
            None => error.to_string(),
        };
        Self {
            operation,
            // An I/O failure is its own whole message; repeating it as the
            // source would print it twice in a `{:#}` chain.
            source: io.is_none().then(|| JournalDiagnostic(message.clone())),
            message,
            io,
            attempts,
            // One attempt: the step it stopped at decides. A write of
            // several attempts sets this from all of them.
            checkpoint: if io.is_some_and(|io| io.journal_replaced()) {
                CheckpointState::ReplacedUnconfirmed
            } else {
                CheckpointState::PreviousKept
            },
        }
    }

    /// What `journal.json` holds after this failure. Unlike
    /// [`Self::io_failure`], which is the last attempt's, this accounts for
    /// every attempt of the write and for earlier unconfirmed writes.
    pub const fn checkpoint(&self) -> CheckpointState {
        self.checkpoint
    }

    /// The filesystem failure behind this error, when the operating system
    /// refused a journal read or write.
    pub const fn io_failure(&self) -> Option<&JournalIoFailure> {
        self.io.as_ref()
    }

    /// How many times the operation was tried before it was given up.
    pub const fn attempts(&self) -> u32 {
        self.attempts
    }
}

impl From<anyhow::Error> for JournalError {
    fn from(error: anyhow::Error) -> Self {
        Self::from_anyhow(JournalOperation::Persist, error)
    }
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for JournalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|source| source as &dyn std::error::Error)
    }
}

/// Durable event/checkpoint storage consumed by recovery journaling.
pub trait EventStore: fmt::Debug + Send + Sync {
    type Error: Into<anyhow::Error>;

    fn load(&self, path: &Path) -> std::result::Result<Option<Vec<u8>>, Self::Error>;
    fn persist_atomic(&self, path: &Path, contents: &[u8]) -> std::result::Result<(), Self::Error>;
}

#[derive(Debug, Default)]
pub struct FilesystemEventStore;

impl EventStore for FilesystemEventStore {
    type Error = anyhow::Error;

    fn load(&self, path: &Path) -> Result<Option<Vec<u8>>> {
        path.is_file()
            .then(|| fs::read(path).map_err(|error| io_failure(JournalStep::Read, &error)))
            .transpose()
    }

    fn persist_atomic(&self, path: &Path, contents: &[u8]) -> Result<()> {
        replace_atomically(path, contents, &sync_directory)
    }
}

/// Writes `contents` to the temporary file, syncs it, renames it over `path`
/// and syncs the directory. Up to the rename a failure leaves `path` as it
/// was. A failure of the directory sync comes after the rename: `path` then
/// already has the new contents, without the host's word that they last.
fn replace_atomically(
    path: &Path,
    contents: &[u8],
    sync_directory: &dyn Fn(&Path) -> io::Result<()>,
) -> Result<()> {
    let parent = path
        .parent()
        .context("recovery journal path has no parent")?;
    fs::create_dir_all(parent).map_err(|error| io_failure(JournalStep::CreateDirectory, &error))?;
    let temporary = path.with_extension("json.tmp");
    let mut file = temporary_options()
        .open(&temporary)
        .map_err(|error| io_failure(JournalStep::OpenTemporary, &error))?;
    file.write_all(contents)
        .map_err(|error| io_failure(JournalStep::WriteTemporary, &error))?;
    file.sync_all()
        .map_err(|error| io_failure(JournalStep::SyncTemporary, &error))?;
    fs::rename(&temporary, path).map_err(|error| io_failure(JournalStep::Replace, &error))?;
    sync_directory(parent).map_err(|error| io_failure(JournalStep::SyncDirectory, &error))
}

fn io_failure(step: JournalStep, error: &io::Error) -> anyhow::Error {
    anyhow::Error::new(JournalIoFailure::new(step, error))
}

/// The temporary file is created or truncated, never followed: a symbolic
/// link in its place is refused instead of truncating whatever it points at.
fn temporary_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options
}

/// How often one journal write is tried when the failure is transient.
const PERSIST_ATTEMPTS: u32 = 3;
/// The pause before the second and the third try.
const PERSIST_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(25), Duration::from_millis(100)];

/// Keeps nothing. It backs [`RunJournal::report_only`].
#[derive(Debug)]
struct DiscardingEventStore;

impl EventStore for DiscardingEventStore {
    type Error = anyhow::Error;

    fn load(&self, _path: &Path) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }

    fn persist_atomic(&self, _path: &Path, _contents: &[u8]) -> Result<()> {
        Ok(())
    }
}

fn filesystem_event_store() -> Arc<dyn EventStore<Error = anyhow::Error>> {
    Arc::new(FilesystemEventStore)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecoveryPlan {
    Fresh,
    ResumeFromCommit {
        commit: String,
    },
    ResumeFromPullRequest {
        commit: String,
        url: String,
        number: u64,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExecutorCheckpoint {
    pub kind: String,
    pub id: String,
    pub state: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RunJournal {
    pub schema_version: u8,
    pub run_id: String,
    pub ticket_id: String,
    pub phase: RunPhase,
    pub last_sequence: u64,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub pull_request_url: Option<String>,
    #[serde(default)]
    pub pull_request_number: Option<u64>,
    #[serde(default)]
    pub progress_sequence: u64,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub executor: Option<ExecutorCheckpoint>,
    #[serde(default)]
    pub recovery_source_run_id: Option<String>,
    #[serde(default)]
    pub token_consumption: TokenConsumption,
    /// Optional, version-1-compatible reservation for the one Agents API
    /// root aggregate. No provider payload, prompt, or credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) agents_api_usage: Option<AgentsApiUsageCheckpoint>,
    #[serde(default)]
    pub dependency_state: Option<DependencyState>,
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip, default = "filesystem_event_store")]
    store: Arc<dyn EventStore<Error = anyhow::Error>>,
    /// Set once a write renamed its contents over the file without the host
    /// confirming it, and cleared only by a write that completes. While it
    /// is set, no failure may be reported as having kept the last saved
    /// checkpoint.
    #[serde(skip)]
    unconfirmed: AtomicBool,
}

impl RunJournal {
    pub fn recovery_plan(&self) -> JournalResult<RecoveryPlan> {
        match (
            self.commit.as_ref(),
            self.pull_request_url.as_ref(),
            self.pull_request_number,
        ) {
            (None, None, None) => Ok(RecoveryPlan::Fresh),
            (Some(commit), None, None) => Ok(RecoveryPlan::ResumeFromCommit {
                commit: commit.clone(),
            }),
            (Some(commit), Some(url), Some(number)) => Ok(RecoveryPlan::ResumeFromPullRequest {
                commit: commit.clone(),
                url: url.clone(),
                number,
            }),
            _ => Err(JournalError::validation(
                "recovery journal contains an incomplete publication checkpoint",
            )),
        }
    }

    /// A journal that is never written to disk, for reporting to RustGrid
    /// that a run stopped because its real journal could not be opened or
    /// written. It touches no file, so whatever `journal.json` holds stays.
    /// Nothing is kept locally of what is reported through it: the report
    /// reaches RustGrid only if the run still holds its lease and RustGrid
    /// answers, and is not repeated after a restart.
    pub fn report_only(run_id: &str, ticket_id: &str) -> Self {
        Self {
            schema_version: 1,
            run_id: run_id.to_owned(),
            ticket_id: ticket_id.to_owned(),
            phase: RunPhase::Claimed,
            last_sequence: 0,
            branch: None,
            commit: None,
            pull_request_url: None,
            pull_request_number: None,
            progress_sequence: 0,
            last_error: None,
            executor: None,
            recovery_source_run_id: None,
            token_consumption: TokenConsumption::default(),
            agents_api_usage: None,
            dependency_state: None,
            path: PathBuf::new(),
            store: Arc::new(DiscardingEventStore),
            unconfirmed: AtomicBool::new(false),
        }
    }

    pub fn create(path: &Path, run_id: &str, ticket_id: &str) -> JournalResult<Self> {
        Self::create_with_store(path, run_id, ticket_id, filesystem_event_store())
    }

    pub fn create_with_store(
        path: &Path,
        run_id: &str,
        ticket_id: &str,
        store: Arc<dyn EventStore<Error = anyhow::Error>>,
    ) -> JournalResult<Self> {
        let path = path.to_path_buf();
        if let Some(bytes) = store
            .load(&path)
            .map_err(|error| JournalError::from_anyhow(JournalOperation::Load, error))?
        {
            let mut journal: Self = serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid recovery journal {}", path.display()))
                .map_err(|error| JournalError::from_anyhow(JournalOperation::Validate, error))?;
            if journal.run_id != run_id || journal.ticket_id != ticket_id {
                return Err(JournalError::validation(
                    "recovery journal identity does not match claimed run",
                ));
            }
            if journal.schema_version != 1 {
                return Err(JournalError::validation(format!(
                    "unsupported recovery journal schema version {}",
                    journal.schema_version
                )));
            }
            journal.path = path;
            journal.store = store;
            return Ok(journal);
        }
        let journal = Self {
            schema_version: 1,
            run_id: run_id.to_owned(),
            ticket_id: ticket_id.to_owned(),
            phase: RunPhase::Claimed,
            last_sequence: 0,
            branch: None,
            commit: None,
            pull_request_url: None,
            pull_request_number: None,
            progress_sequence: 0,
            last_error: None,
            executor: None,
            recovery_source_run_id: None,
            token_consumption: TokenConsumption::default(),
            agents_api_usage: None,
            dependency_state: None,
            path,
            store,
            unconfirmed: AtomicBool::new(false),
        };
        journal.persist()?;
        Ok(journal)
    }

    pub fn checkpoint(&mut self, phase: RunPhase, sequence: u64) -> JournalResult<()> {
        self.phase = phase;
        self.last_sequence = sequence;
        self.persist()
    }

    pub fn resume_active_run(&mut self) -> JournalResult<()> {
        if self.phase.is_terminal() {
            self.phase = RunPhase::Claimed;
            self.last_error = None;
            self.persist()?;
        }
        Ok(())
    }

    pub fn adopt_recovery(
        path: &Path,
        run_id: &str,
        ticket_id: &str,
        source_run_id: &str,
    ) -> JournalResult<Self> {
        let bytes = fs::read(path)
            .map_err(|error| io_failure(JournalStep::Read, &error))
            .map_err(|error| JournalError::from_anyhow(JournalOperation::AdoptRecovery, error))?;
        let mut journal: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid recovery journal {}", path.display()))
            .map_err(|error| JournalError::from_anyhow(JournalOperation::Validate, error))?;
        if journal.schema_version != 1 || journal.ticket_id != ticket_id {
            return Err(JournalError::validation(
                "recovery journal identity does not match the retrying run",
            ));
        }
        if journal.run_id == run_id
            && journal.recovery_source_run_id.as_deref() == Some(source_run_id)
        {
            journal.path = path.to_path_buf();
            return Ok(journal);
        }
        if journal.run_id != source_run_id {
            return Err(JournalError::validation(
                "recovery journal does not belong to the requested source run",
            ));
        }
        if !journal.phase.is_terminal() || journal.phase == RunPhase::Succeeded {
            return Err(JournalError::validation(
                "recovery source run is not an unsuccessful terminal run",
            ));
        }
        if journal
            .executor
            .as_ref()
            .is_none_or(|executor| executor.state != "retained")
        {
            return Err(JournalError::validation(
                "recovery source run has no successfully retained executor",
            ));
        }
        journal.run_id = run_id.to_owned();
        journal.phase = RunPhase::Claimed;
        journal.last_sequence = 0;
        journal.progress_sequence = 0;
        journal.last_error = None;
        journal.token_consumption = TokenConsumption::default();
        journal.agents_api_usage = None;
        journal.recovery_source_run_id = Some(source_run_id.to_owned());
        journal.path = path.to_path_buf();
        journal.store = filesystem_event_store();
        journal.persist()?;
        Ok(journal)
    }

    pub fn recoverable_executor_id(&self) -> Option<&str> {
        self.executor
            .as_ref()
            .filter(|executor| executor.state != "destroyed")
            .map(|executor| executor.id.as_str())
    }

    pub fn record_branch(&mut self, branch: &str) -> JournalResult<()> {
        self.branch = Some(branch.to_owned());
        self.persist()
    }

    pub fn record_commit(&mut self, commit: &str) -> JournalResult<()> {
        self.commit = Some(commit.to_owned());
        self.persist()
    }

    pub fn record_pull_request(&mut self, url: &str, number: u64) -> JournalResult<()> {
        self.pull_request_url = Some(url.to_owned());
        self.pull_request_number = Some(number);
        self.persist()
    }

    pub fn record_progress_sequence(&mut self, sequence: u64) -> JournalResult<()> {
        self.progress_sequence = sequence;
        self.persist()
    }

    pub fn record_error(&mut self, error: &str) -> JournalResult<()> {
        self.last_error = Some(error.to_owned());
        self.persist()
    }

    pub fn record_token_consumption(&mut self, consumption: TokenConsumption) -> JournalResult<()> {
        self.token_consumption = consumption;
        self.persist()
    }

    /// Reserve a revision durably before any corresponding telemetry event
    /// can leave this worker. A failed reservation never authorizes emission.
    pub(crate) fn record_agents_api_usage(
        &mut self,
        state: AgentsApiUsageCheckpoint,
    ) -> JournalResult<()> {
        if self
            .agents_api_usage
            .as_ref()
            .is_some_and(|prior| state.revision <= prior.revision)
        {
            return Err(JournalError::validation(
                "Agents API usage revision did not advance",
            ));
        }
        let previous = self.agents_api_usage.replace(state);
        if let Err(error) = self.persist() {
            self.agents_api_usage = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn record_dependency_state(&mut self, state: DependencyState) -> JournalResult<()> {
        self.dependency_state = Some(state);
        self.persist()
    }

    pub fn record_executor(&mut self, kind: &str, id: &str, state: &str) -> JournalResult<()> {
        self.executor = Some(ExecutorCheckpoint {
            kind: kind.into(),
            id: id.into(),
            state: state.into(),
        });
        self.persist()
    }

    /// Replaces the journal atomically. A transient filesystem failure is
    /// tried again, at most [`PERSIST_ATTEMPTS`] times in all; any other
    /// failure is returned at once. Every try writes the whole temporary file
    /// again and only a completed one is renamed over `journal.json`.
    ///
    /// The error returned is the last attempt's, but what it says of the
    /// checkpoint is not: once any attempt got past the rename, the file no
    /// longer holds the last saved checkpoint, whatever step a later attempt
    /// stopped at. That fact is kept across attempts and across writes until
    /// a write completes. See [`CheckpointState`].
    fn persist(&self) -> JournalResult<()> {
        let contents = serde_json::to_vec_pretty(self)
            .map_err(|error| JournalError::from_anyhow(JournalOperation::Persist, error.into()))?;
        let mut replaced = false;
        let mut attempt = 1;
        loop {
            let mut error = match self.store.persist_atomic(&self.path, &contents) {
                Ok(()) => {
                    self.unconfirmed.store(false, Ordering::SeqCst);
                    return Ok(());
                }
                Err(error) => {
                    JournalError::after_attempts(JournalOperation::Persist, error, attempt)
                }
            };
            replaced |= error.checkpoint == CheckpointState::ReplacedUnconfirmed;
            let transient = error.io_failure().is_some_and(JournalIoFailure::transient);
            if !transient || attempt >= PERSIST_ATTEMPTS {
                error.checkpoint = if replaced {
                    self.unconfirmed.store(true, Ordering::SeqCst);
                    CheckpointState::ReplacedUnconfirmed
                } else if self.unconfirmed.load(Ordering::SeqCst) {
                    CheckpointState::PreviousUnconfirmed
                } else {
                    CheckpointState::PreviousKept
                };
                return Err(error);
            }
            std::thread::sleep(PERSIST_RETRY_DELAYS[(attempt - 1) as usize]);
            attempt += 1;
        }
    }
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    fs::File::open(path).and_then(|directory| directory.sync_all())
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) mod test_support {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A filesystem store whose directory sync, after the rename, is refused
    /// with `EIO` once `successes` writes went through.
    #[derive(Debug)]
    struct UnsyncedDirectoryStore {
        successes: usize,
        writes: AtomicUsize,
    }

    impl EventStore for UnsyncedDirectoryStore {
        type Error = anyhow::Error;

        fn load(&self, path: &Path) -> Result<Option<Vec<u8>>> {
            FilesystemEventStore.load(path)
        }

        fn persist_atomic(&self, path: &Path, contents: &[u8]) -> Result<()> {
            if self.writes.fetch_add(1, Ordering::SeqCst) < self.successes {
                return FilesystemEventStore.persist_atomic(path, contents);
            }
            replace_atomically(path, contents, &|_| {
                Err(io::Error::from_raw_os_error(libc::EIO))
            })
        }
    }

    /// What one scripted write does.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Write {
        /// Completes: renamed and confirmed.
        Complete,
        /// Renames the contents over the file, then the directory sync is
        /// refused with this OS error.
        SyncRefused(i32),
        /// Refused with this OS error before anything is written.
        OpenRefused(i32),
    }

    /// A real filesystem store whose writes follow a script, one entry per
    /// attempt; attempts past the script complete.
    #[derive(Debug)]
    struct ScriptedStore {
        script: Vec<Write>,
        writes: AtomicUsize,
    }

    impl EventStore for ScriptedStore {
        type Error = anyhow::Error;

        fn load(&self, path: &Path) -> Result<Option<Vec<u8>>> {
            FilesystemEventStore.load(path)
        }

        fn persist_atomic(&self, path: &Path, contents: &[u8]) -> Result<()> {
            let attempt = self.writes.fetch_add(1, Ordering::SeqCst);
            match self.script.get(attempt).copied().unwrap_or(Write::Complete) {
                Write::Complete => FilesystemEventStore.persist_atomic(path, contents),
                Write::SyncRefused(code) => {
                    replace_atomically(path, contents, &|_| Err(io::Error::from_raw_os_error(code)))
                }
                Write::OpenRefused(code) => Err(io_failure(
                    JournalStep::OpenTemporary,
                    &io::Error::from_raw_os_error(code),
                )),
            }
        }
    }

    pub(crate) fn scripted(script: &[Write]) -> Arc<dyn EventStore<Error = anyhow::Error>> {
        Arc::new(ScriptedStore {
            script: script.to_vec(),
            writes: AtomicUsize::new(0),
        })
    }

    pub(crate) fn unsynced_after(successes: usize) -> Arc<dyn EventStore<Error = anyhow::Error>> {
        Arc::new(UnsyncedDirectoryStore {
            successes,
            writes: AtomicUsize::new(0),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Debug, Default)]
    struct FailOnceEventStore {
        writes: AtomicUsize,
        contents: std::sync::Mutex<Option<Vec<u8>>>,
    }

    impl EventStore for FailOnceEventStore {
        type Error = anyhow::Error;

        fn load(&self, _path: &Path) -> Result<Option<Vec<u8>>> {
            Ok(self.contents.lock().unwrap().clone())
        }

        fn persist_atomic(&self, _path: &Path, contents: &[u8]) -> Result<()> {
            let attempt = self.writes.fetch_add(1, Ordering::SeqCst);
            if attempt == 1 {
                anyhow::bail!("injected journal write failure");
            }
            *self.contents.lock().unwrap() = Some(contents.to_vec());
            Ok(())
        }
    }

    #[test]
    fn retries_a_failed_journal_write_without_losing_the_checkpoint() {
        let store = Arc::new(FailOnceEventStore::default());
        let mut journal = RunJournal::create_with_store(
            Path::new("memory/journal.json"),
            "run-1",
            "ticket-1",
            store.clone(),
        )
        .unwrap();
        assert!(journal.checkpoint(RunPhase::Executing, 4).is_err());
        journal.checkpoint(RunPhase::Executing, 4).unwrap();

        assert_eq!(store.writes.load(Ordering::SeqCst), 3);
        let persisted: RunJournal =
            serde_json::from_slice(store.contents.lock().unwrap().as_deref().unwrap()).unwrap();
        assert_eq!(persisted.run_id, journal.run_id);
        assert_eq!(persisted.phase, RunPhase::Executing);
        assert_eq!(persisted.last_sequence, 4);
    }

    /// Fails the first `failures` writes after the journal was created with
    /// the given OS error, then stores.
    #[derive(Debug)]
    struct RefusingEventStore {
        os_error: i32,
        failures: usize,
        writes: AtomicUsize,
        contents: std::sync::Mutex<Option<Vec<u8>>>,
    }

    impl RefusingEventStore {
        fn new(os_error: i32, failures: usize) -> Arc<Self> {
            Arc::new(Self {
                os_error,
                failures,
                writes: AtomicUsize::new(0),
                contents: std::sync::Mutex::new(None),
            })
        }

        fn stored(&self) -> RunJournal {
            serde_json::from_slice(self.contents.lock().unwrap().as_deref().unwrap()).unwrap()
        }
    }

    impl EventStore for RefusingEventStore {
        type Error = anyhow::Error;

        fn load(&self, _path: &Path) -> Result<Option<Vec<u8>>> {
            Ok(self.contents.lock().unwrap().clone())
        }

        fn persist_atomic(&self, _path: &Path, contents: &[u8]) -> Result<()> {
            let attempt = self.writes.fetch_add(1, Ordering::SeqCst);
            if (1..=self.failures).contains(&attempt) {
                return Err(io_failure(
                    JournalStep::OpenTemporary,
                    &io::Error::from_raw_os_error(self.os_error),
                ));
            }
            *self.contents.lock().unwrap() = Some(contents.to_vec());
            Ok(())
        }
    }

    fn journal_on(store: Arc<RefusingEventStore>) -> RunJournal {
        RunJournal::create_with_store(Path::new("memory/journal.json"), "run-1", "ticket-1", store)
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn a_transient_write_failure_is_retried_within_the_bound_and_then_saved() {
        let store = RefusingEventStore::new(libc::EAGAIN, 2);
        let mut journal = journal_on(store.clone());

        journal.checkpoint(RunPhase::Executing, 4).unwrap();

        // One write created the journal; the checkpoint took three tries.
        assert_eq!(store.writes.load(Ordering::SeqCst), 4);
        assert_eq!(store.stored().phase, RunPhase::Executing);
        assert_eq!(store.stored().last_sequence, 4);
    }

    #[cfg(unix)]
    #[test]
    fn a_transient_write_failure_that_outlasts_the_bound_stops_and_keeps_the_last_checkpoint() {
        let store = RefusingEventStore::new(libc::EAGAIN, usize::MAX);
        let mut journal = journal_on(store.clone());

        let error = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();

        assert_eq!(
            store.writes.load(Ordering::SeqCst),
            1 + PERSIST_ATTEMPTS as usize
        );
        assert_eq!(error.operation, JournalOperation::Persist);
        assert_eq!(error.attempts(), PERSIST_ATTEMPTS);
        let io = error.io_failure().unwrap();
        assert!(io.transient());
        assert_eq!(io.step, JournalStep::OpenTemporary);
        assert_eq!(io.os_error_code, Some(libc::EAGAIN));
        assert!(error.to_string().ends_with("after 3 attempts"), "{error}");
        // What was saved before the failure is what is still saved.
        assert_eq!(store.stored().phase, RunPhase::Claimed);
        assert_eq!(store.stored().last_sequence, 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_persistent_write_failure_is_not_retried() {
        for code in [
            libc::EACCES,
            libc::ENOSPC,
            libc::EROFS,
            libc::EIO,
            libc::ELOOP,
        ] {
            let store = RefusingEventStore::new(code, usize::MAX);
            let mut journal = journal_on(store.clone());

            let error = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();

            assert_eq!(store.writes.load(Ordering::SeqCst), 2, "os error {code}");
            assert_eq!(error.attempts(), 1);
            let io = error.io_failure().unwrap();
            assert!(!io.transient(), "os error {code}");
            assert_eq!(io.os_error_code, Some(code));
            assert_eq!(store.stored().phase, RunPhase::Claimed);
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_named_errors_are_transient() {
        let failure = |error: io::Error| JournalIoFailure::new(JournalStep::Replace, &error);
        for code in [
            libc::EINTR,
            libc::EAGAIN,
            libc::EBUSY,
            libc::ETIMEDOUT,
            libc::ENFILE,
            libc::EMFILE,
        ] {
            assert!(
                failure(io::Error::from_raw_os_error(code)).transient(),
                "{code}"
            );
        }
        for code in [
            libc::EACCES,
            libc::EPERM,
            libc::ENOENT,
            libc::ENOSPC,
            libc::EDQUOT,
            libc::EROFS,
            libc::EIO,
            libc::ELOOP,
            libc::ENOTDIR,
            libc::ENAMETOOLONG,
        ] {
            assert!(
                !failure(io::Error::from_raw_os_error(code)).transient(),
                "{code}"
            );
        }
        // An error with no OS code is judged by its kind alone.
        assert!(failure(io::ErrorKind::Interrupted.into()).transient());
        assert!(!failure(io::ErrorKind::Other.into()).transient());
        assert!(!failure(io::ErrorKind::UnexpectedEof.into()).transient());
    }

    #[cfg(unix)]
    fn running_as_root() -> bool {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_write_reports_the_step_the_error_kind_and_the_os_error_code() {
        use std::os::unix::fs::PermissionsExt;

        if running_as_root() {
            // Root ignores directory permissions, so nothing would be refused.
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        journal.checkpoint(RunPhase::Preparing, 2).unwrap();
        let saved = fs::read(&path).unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o555)).unwrap();

        let error = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();

        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(error.operation, JournalOperation::Persist);
        assert_eq!(error.attempts(), 1);
        assert_eq!(
            error.io_failure(),
            Some(&JournalIoFailure {
                step: JournalStep::OpenTemporary,
                kind: io::ErrorKind::PermissionDenied,
                os_error_code: Some(libc::EACCES),
            })
        );
        assert_eq!(
            error.to_string(),
            format!(
                "could not open the recovery journal's temporary file journal.json.tmp: permission denied (os error {})",
                libc::EACCES
            )
        );
        assert!(
            !error
                .to_string()
                .contains(directory.path().to_str().unwrap())
        );
        // The last saved checkpoint is untouched, and once the directory is
        // writable again the next write carries everything.
        assert_eq!(fs::read(&path).unwrap(), saved);
        journal.record_commit("abc123").unwrap();
        let restored = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        assert_eq!(restored.phase, RunPhase::Executing);
        assert_eq!(restored.last_sequence, 4);
        assert_eq!(restored.commit.as_deref(), Some("abc123"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_in_place_of_the_temporary_file_is_refused_not_followed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        let saved = fs::read(&path).unwrap();
        let elsewhere = directory.path().join("elsewhere");
        fs::write(&elsewhere, b"not the journal").unwrap();
        std::os::unix::fs::symlink(&elsewhere, directory.path().join("journal.json.tmp")).unwrap();

        let error = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();

        let io = error.io_failure().unwrap();
        assert_eq!(io.step, JournalStep::OpenTemporary);
        assert_eq!(io.os_error_code, Some(libc::ELOOP));
        assert!(!io.transient());
        assert_eq!(error.attempts(), 1);
        assert_eq!(fs::read(&elsewhere).unwrap(), b"not the journal");
        assert_eq!(fs::read(&path).unwrap(), saved);
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_sync_refused_after_the_rename_reports_a_replaced_unconfirmed_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        journal.checkpoint(RunPhase::Preparing, 2).unwrap();
        journal.store = test_support::unsynced_after(0);

        let error = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();

        let io = error.io_failure().unwrap();
        assert_eq!(io.step, JournalStep::SyncDirectory);
        assert_eq!(io.os_error_code, Some(libc::EIO));
        assert!(io.journal_replaced());
        assert_eq!(error.checkpoint(), CheckpointState::ReplacedUnconfirmed);
        assert_eq!(error.attempts(), 1);
        assert_eq!(
            error.to_string(),
            format!(
                "could not sync the recovery journal's directory after journal.json was replaced: {} (os error {})",
                io.kind,
                libc::EIO
            )
        );
        // The rename happened: the file already holds the new checkpoint and
        // the temporary file is gone. Only its durability is unconfirmed.
        let visible: RunJournal = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(visible.phase, RunPhase::Executing);
        assert_eq!(visible.last_sequence, 4);
        assert!(!directory.path().join("journal.json.tmp").exists());
    }

    /// A journal created through a completed write, then moved onto a
    /// scripted store. Returns it with its path and directory.
    #[cfg(unix)]
    fn scripted_journal(
        script: &[test_support::Write],
    ) -> (RunJournal, PathBuf, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        journal.checkpoint(RunPhase::Preparing, 2).unwrap();
        journal.store = test_support::scripted(script);
        (journal, path, directory)
    }

    #[cfg(unix)]
    fn on_disk(path: &Path) -> RunJournal {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn a_rename_in_an_earlier_attempt_is_not_forgotten_when_a_later_attempt_stops_before_it() {
        use test_support::Write;

        // Attempt 1 replaces the file and its directory sync fails
        // transiently; attempt 2 is refused before anything is written.
        let (mut journal, path, _directory) = scripted_journal(&[
            Write::SyncRefused(libc::EINTR),
            Write::OpenRefused(libc::EACCES),
        ]);

        let error = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();

        // The last operation and code are the second attempt's.
        assert_eq!(error.attempts(), 2);
        let io = error.io_failure().unwrap();
        assert_eq!(io.step, JournalStep::OpenTemporary);
        assert_eq!(io.os_error_code, Some(libc::EACCES));
        assert!(!io.journal_replaced());
        // The checkpoint is not: the first attempt already replaced it.
        assert_eq!(error.checkpoint(), CheckpointState::ReplacedUnconfirmed);
        assert_eq!(on_disk(&path).phase, RunPhase::Executing);
        assert_eq!(on_disk(&path).last_sequence, 4);
    }

    #[cfg(unix)]
    #[test]
    fn a_rename_in_a_later_attempt_is_reported_after_an_earlier_attempt_stopped_before_it() {
        use test_support::Write;

        let (mut journal, path, _directory) = scripted_journal(&[
            Write::OpenRefused(libc::EAGAIN),
            Write::SyncRefused(libc::EIO),
        ]);

        let error = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();

        assert_eq!(error.attempts(), 2);
        assert_eq!(error.io_failure().unwrap().step, JournalStep::SyncDirectory);
        assert_eq!(error.checkpoint(), CheckpointState::ReplacedUnconfirmed);
        assert_eq!(on_disk(&path).phase, RunPhase::Executing);
    }

    #[cfg(unix)]
    #[test]
    fn a_rename_between_two_refused_attempts_is_still_reported() {
        use test_support::Write;

        let (mut journal, path, _directory) = scripted_journal(&[
            Write::OpenRefused(libc::EAGAIN),
            Write::SyncRefused(libc::EINTR),
            Write::OpenRefused(libc::EAGAIN),
        ]);

        let error = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();

        assert_eq!(error.attempts(), 3);
        assert_eq!(error.io_failure().unwrap().step, JournalStep::OpenTemporary);
        assert_eq!(error.checkpoint(), CheckpointState::ReplacedUnconfirmed);
        assert_eq!(on_disk(&path).phase, RunPhase::Executing);
    }

    #[cfg(unix)]
    #[test]
    fn attempts_that_all_stop_before_the_rename_keep_the_previous_checkpoint() {
        use test_support::Write;

        let (mut journal, path, _directory) = scripted_journal(&[
            Write::OpenRefused(libc::EAGAIN),
            Write::OpenRefused(libc::EACCES),
        ]);

        let error = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();

        assert_eq!(error.attempts(), 2);
        assert_eq!(error.checkpoint(), CheckpointState::PreviousKept);
        assert_eq!(on_disk(&path).phase, RunPhase::Preparing);
        assert_eq!(on_disk(&path).last_sequence, 2);
    }

    #[cfg(unix)]
    #[test]
    fn an_unconfirmed_replacement_stays_known_to_later_writes_until_one_completes() {
        use test_support::Write;

        // Write 1: replaced, unconfirmed. Write 2: refused before the rename.
        // Write 3: completes. Write 4: refused before the rename.
        let (mut journal, path, _directory) = scripted_journal(&[
            Write::SyncRefused(libc::EIO),
            Write::OpenRefused(libc::EACCES),
            Write::Complete,
            Write::OpenRefused(libc::EACCES),
        ]);

        let first = journal.checkpoint(RunPhase::Executing, 4).unwrap_err();
        assert_eq!(first.checkpoint(), CheckpointState::ReplacedUnconfirmed);

        // The file holds write 1, not this one, and write 1 was never
        // confirmed: this is not "the previous checkpoint was kept".
        let second = journal.record_commit("abc123").unwrap_err();
        assert_eq!(
            second.io_failure().unwrap().step,
            JournalStep::OpenTemporary
        );
        assert_eq!(second.checkpoint(), CheckpointState::PreviousUnconfirmed);
        assert_eq!(on_disk(&path).phase, RunPhase::Executing);
        assert_eq!(on_disk(&path).commit, None);

        // A write that completes confirms everything up to it.
        journal.record_branch("agent/rg-1").unwrap();
        assert_eq!(on_disk(&path).commit.as_deref(), Some("abc123"));

        let fourth = journal.checkpoint(RunPhase::Verifying, 9).unwrap_err();
        assert_eq!(fourth.checkpoint(), CheckpointState::PreviousKept);
        assert_eq!(on_disk(&path).phase, RunPhase::Executing);
        assert_eq!(on_disk(&path).branch.as_deref(), Some("agent/rg-1"));
    }

    #[cfg(unix)]
    #[test]
    fn a_transient_sync_failure_followed_by_a_completed_attempt_leaves_nothing_unconfirmed() {
        use test_support::Write;

        let (mut journal, path, _directory) = scripted_journal(&[
            Write::SyncRefused(libc::EINTR),
            Write::Complete,
            Write::OpenRefused(libc::EACCES),
        ]);

        journal.checkpoint(RunPhase::Executing, 4).unwrap();
        assert_eq!(on_disk(&path).phase, RunPhase::Executing);

        let later = journal.checkpoint(RunPhase::Verifying, 9).unwrap_err();
        assert_eq!(later.checkpoint(), CheckpointState::PreviousKept);
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_before_the_rename_is_not_reported_as_a_replaced_checkpoint() {
        // The rename itself is refused: journal.json is a directory here.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("kept"), b"previous").unwrap();

        let error = replace_atomically(&path, b"{}", &|_| {
            panic!("the directory is not synced when the rename failed")
        })
        .unwrap_err();

        let io = error.downcast_ref::<JournalIoFailure>().unwrap();
        assert_eq!(io.step, JournalStep::Replace);
        assert!(!io.journal_replaced());
        assert_eq!(fs::read(path.join("kept")).unwrap(), b"previous");
        for step in [
            JournalStep::Read,
            JournalStep::CreateDirectory,
            JournalStep::OpenTemporary,
            JournalStep::WriteTemporary,
            JournalStep::SyncTemporary,
            JournalStep::Replace,
        ] {
            let failure = JournalIoFailure::new(step, &io::Error::from_raw_os_error(libc::EIO));
            assert!(!failure.journal_replaced(), "{step:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_recovery_source_reports_the_read_that_failed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");

        let error = RunJournal::adopt_recovery(&path, "run-2", "ticket-1", "run-1").unwrap_err();

        assert_eq!(error.operation, JournalOperation::AdoptRecovery);
        assert_eq!(
            error.io_failure(),
            Some(&JournalIoFailure {
                step: JournalStep::Read,
                kind: io::ErrorKind::NotFound,
                os_error_code: Some(libc::ENOENT),
            })
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_report_only_journal_accepts_records_and_claims_no_checkpoint() {
        let mut journal = RunJournal::report_only("run-1", "ticket-1");

        journal
            .record_error("the real journal could not be written")
            .unwrap();
        journal.checkpoint(RunPhase::Blocked, 1).unwrap();

        assert_eq!(journal.recovery_plan().unwrap(), RecoveryPlan::Fresh);
        assert_eq!(journal.recoverable_executor_id(), None);
    }

    #[test]
    fn persists_recovery_checkpoint_outside_worktree_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        journal.checkpoint(RunPhase::Executing, 4).unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("\"executing\""));
        assert!(text.contains("\"last_sequence\": 4"));
    }

    #[test]
    fn rejects_unknown_journal_schema() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        fs::write(
            &path,
            r#"{"schema_version":2,"run_id":"run-1","ticket_id":"ticket-1","phase":"claimed","last_sequence":0,"branch":null,"commit":null,"pull_request_url":null}"#,
        )
        .unwrap();
        assert!(RunJournal::create(&path, "run-1", "ticket-1").is_err());
    }

    #[test]
    fn derives_recovery_plan_from_durable_checkpoints() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        assert_eq!(journal.recovery_plan().unwrap(), RecoveryPlan::Fresh);
        journal.record_commit("abc123").unwrap();
        assert!(matches!(
            journal.recovery_plan().unwrap(),
            RecoveryPlan::ResumeFromCommit { .. }
        ));
        journal
            .record_pull_request("https://github.com/o/r/pull/1", 1)
            .unwrap();
        assert!(matches!(
            journal.recovery_plan().unwrap(),
            RecoveryPlan::ResumeFromPullRequest { .. }
        ));
    }

    #[test]
    fn active_recovery_reopens_a_terminal_local_phase_without_losing_progress() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        journal.checkpoint(RunPhase::Cancelled, 17).unwrap();
        journal.record_commit("abc123").unwrap();

        journal.resume_active_run().unwrap();

        assert_eq!(journal.phase, RunPhase::Claimed);
        assert_eq!(journal.last_sequence, 17);
        assert_eq!(journal.commit.as_deref(), Some("abc123"));
    }

    #[test]
    fn cross_attempt_adoption_resets_attempt_state_and_preserves_artifacts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut source = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        source.checkpoint(RunPhase::Failed, 17).unwrap();
        source.record_progress_sequence(23).unwrap();
        source.record_branch("agent/rg-1").unwrap();
        source.record_commit("abc123").unwrap();
        source
            .record_executor(
                "docker_sandbox",
                "rustgrid-0123456789abcdef0123456789abcdef",
                "retained",
            )
            .unwrap();

        let adopted = RunJournal::adopt_recovery(&path, "run-2", "ticket-1", "run-1").unwrap();

        assert_eq!(adopted.run_id, "run-2");
        assert_eq!(adopted.recovery_source_run_id.as_deref(), Some("run-1"));
        assert_eq!(adopted.phase, RunPhase::Claimed);
        assert_eq!(adopted.last_sequence, 0);
        assert_eq!(adopted.progress_sequence, 0);
        assert_eq!(adopted.branch.as_deref(), Some("agent/rg-1"));
        assert_eq!(adopted.commit.as_deref(), Some("abc123"));
        assert_eq!(
            adopted.recoverable_executor_id(),
            Some("rustgrid-0123456789abcdef0123456789abcdef")
        );
        assert!(RunJournal::adopt_recovery(&path, "run-2", "ticket-1", "run-1").is_ok());
    }

    #[test]
    fn rerun_after_a_github_outage_resumes_from_the_kept_commit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut source = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        source.record_branch("agent/rg-1").unwrap();
        source.record_commit("abc123").unwrap();
        source
            .record_error(
                "GitHub was unavailable while publishing: git push exited with exit status: 1: remote: fatal error in commit_refs_rules. The commits are kept; the next run publishes them.",
            )
            .unwrap();
        source.checkpoint(RunPhase::Failed, 9).unwrap();
        source
            .record_executor(
                "docker_sandbox",
                "rustgrid-0123456789abcdef0123456789abcdef",
                "retained",
            )
            .unwrap();

        let adopted = RunJournal::adopt_recovery(&path, "run-2", "ticket-1", "run-1").unwrap();

        // The runner skips the coding agent for a commit checkpoint and only publishes.
        assert_eq!(
            adopted.recovery_plan().unwrap(),
            RecoveryPlan::ResumeFromCommit {
                commit: "abc123".into()
            }
        );
        assert_eq!(adopted.branch.as_deref(), Some("agent/rg-1"));
    }

    #[test]
    fn cross_attempt_adoption_rejects_live_or_unretained_sources() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut source = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        source
            .record_executor(
                "docker_sandbox",
                "rustgrid-0123456789abcdef0123456789abcdef",
                "created",
            )
            .unwrap();
        assert!(RunJournal::adopt_recovery(&path, "run-2", "ticket-1", "run-1").is_err());

        source.checkpoint(RunPhase::Failed, 1).unwrap();
        assert!(RunJournal::adopt_recovery(&path, "run-2", "ticket-1", "run-1").is_err());
    }

    #[test]
    fn restores_the_persisted_run_phase() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        journal.checkpoint(RunPhase::Publishing, 7).unwrap();

        let restored = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        assert_eq!(restored.phase, RunPhase::Publishing);
        assert_eq!(restored.last_sequence, 7);
    }

    #[test]
    fn persists_executor_identity_for_orphan_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        journal
            .record_executor("docker_sandbox", "rustgrid-run-1", "created")
            .unwrap();

        let restored = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        assert_eq!(
            restored.executor,
            Some(ExecutorCheckpoint {
                kind: "docker_sandbox".into(),
                id: "rustgrid-run-1".into(),
                state: "created".into(),
            })
        );
    }

    #[test]
    fn rejects_truncated_journal_without_overwriting_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        fs::write(&path, br#"{"schema_version":1,"run_id":"run-1""#).unwrap();

        assert!(RunJournal::create(&path, "run-1", "ticket-1").is_err());
        assert_eq!(
            fs::read(&path).unwrap(),
            br#"{"schema_version":1,"run_id":"run-1""#
        );
    }

    #[test]
    fn rejects_incomplete_publication_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("journal.json");
        let mut journal = RunJournal::create(&path, "run-1", "ticket-1").unwrap();
        journal.pull_request_url = Some("https://github.com/o/r/pull/1".into());

        assert!(journal.recovery_plan().is_err());
    }
}
