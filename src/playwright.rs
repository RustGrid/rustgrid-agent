//! Worker-owned Playwright browser provisioning.
//!
//! When a repository's lockfile resolves `@playwright/test` or `playwright`,
//! the worker installs the matching Chromium build with the repository's own
//! CLI before the agent starts, so the agent never writes outside the clone.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::browser_cache::{BrowserCache, CacheKey, Stored};

pub(crate) const BROWSERS_PATH_ENV: &str = "PLAYWRIGHT_BROWSERS_PATH";
/// No `--with-deps`: system libraries come from the VM image.
pub(crate) const INSTALL_COMMAND: &str = "node_modules/.bin/playwright install chromium";
pub(crate) const UNAVAILABLE_NOTE: &str = "Playwright browser tests could not run: the worker could not install the repository's Playwright Chromium browser.";

const PACKAGES: [&str; 2] = ["@playwright/test", "playwright"];

/// The Playwright version the repository's lockfile resolves, if any.
pub(crate) fn locked_version(root: &Path) -> Option<String> {
    if !root.join("package.json").is_file() {
        return None;
    }
    let read = |name: &str| std::fs::read_to_string(root.join(name)).ok();
    // Same lockfile precedence as the dependency bootstrap.
    let version = if let Some(text) = read("pnpm-lock.yaml") {
        pnpm_version(&text)
    } else if let Some(text) = read("yarn.lock") {
        yarn_version(&text)
    } else if let Some(text) = read("package-lock.json").or_else(|| read("npm-shrinkwrap.json")) {
        npm_version(&text)
    } else {
        None
    }?;
    is_safe_version(&version).then_some(version)
}

/// Worker-owned browser cache shared across runs, keyed by Playwright version.
pub(crate) fn browsers_path(workspace_root: &Path, version: &str) -> PathBuf {
    workspace_root
        .join(".cache")
        .join("ms-playwright")
        .join(version)
}

/// `PLAYWRIGHT_BROWSERS_PATH` when the repository locks Playwright. A
/// host-run executor uses the worker's cache directory for that version. A
/// Docker Sandbox uses the cache entry mounted into it, and only once this
/// run's preparation verified that entry inside the sandbox; otherwise it
/// keeps its own default location.
pub(crate) fn environment(
    workspace_root: &Path,
    runs_on_host: bool,
    root: &Path,
) -> Vec<(String, String)> {
    if !runs_on_host {
        return SandboxPlan::read(root)
            .and_then(|plan| plan.verified_browsers(workspace_root))
            .map(|path| vec![(BROWSERS_PATH_ENV.to_owned(), path)])
            .unwrap_or_default();
    }
    locked_version(root)
        .map(|version| {
            vec![(
                BROWSERS_PATH_ENV.to_owned(),
                browsers_path(workspace_root, &version)
                    .display()
                    .to_string(),
            )]
        })
        .unwrap_or_default()
}

/// The time one run may spend installing Chromium when it is not there yet,
/// over all attempts. It is separate from the run timeout and from the coding
/// agent's time, and the run's own deadline still ends the run first.
pub(crate) const DEFAULT_INSTALL_BUDGET_SECONDS: u64 = 1800;
pub(crate) const MIN_INSTALL_BUDGET_SECONDS: u64 = 60;
pub(crate) const MAX_INSTALL_BUDGET_SECONDS: u64 = 7200;
pub(crate) const INSTALL_ATTEMPTS: u32 = 3;

pub(crate) fn install_budget(configured: Option<u64>) -> Duration {
    Duration::from_secs(
        configured
            .unwrap_or(DEFAULT_INSTALL_BUDGET_SECONDS)
            .clamp(MIN_INSTALL_BUDGET_SECONDS, MAX_INSTALL_BUDGET_SECONDS),
    )
}

/// What the runner decided about the browser cache when it prepared the
/// run's Docker Sandbox, kept beside the clone for the preparation steps.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct SandboxPlan {
    pub key: CacheKey,
    pub run_id: String,
    /// The sandbox was created for this run and nothing but the worker's
    /// own preparation has run in it, so its browsers may be stored.
    pub may_store: bool,
    /// The mounted entry's browsers, once verified inside the sandbox.
    #[serde(default)]
    pub browsers_path: Option<String>,
}

const SANDBOX_PLAN_FILE: &str = "playwright-cache.json";

impl SandboxPlan {
    fn path(repo_root: &Path) -> Option<PathBuf> {
        Some(repo_root.parent()?.join(SANDBOX_PLAN_FILE))
    }

    pub(crate) fn read(repo_root: &Path) -> Option<Self> {
        let bytes = std::fs::read(Self::path(repo_root)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub(crate) fn write(&self, repo_root: &Path) -> std::io::Result<()> {
        let path = Self::path(repo_root)
            .ok_or_else(|| std::io::Error::other("the run clone has no parent directory"))?;
        std::fs::write(path, serde_json::to_vec_pretty(self)?)
    }

    pub(crate) fn clear(repo_root: &Path) {
        if let Some(path) = Self::path(repo_root) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// The verified browsers path, if it is still this plan's cache entry.
    fn verified_browsers(&self, workspace_root: &Path) -> Option<String> {
        let path = self.browsers_path.as_ref()?;
        let entry = BrowserCache::new(workspace_root).lookup(&self.key).ok()?;
        (entry.browsers == Path::new(path)).then(|| path.clone())
    }
}

/// Time as provisioning sees it, so a slow install can be simulated.
pub(crate) trait Clock {
    fn now(&self) -> Duration;
    fn sleep(&self, duration: Duration);
}

pub(crate) struct SystemClock(std::time::Instant);

impl SystemClock {
    pub(crate) fn start() -> Self {
        Self(std::time::Instant::now())
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

pub(crate) enum InstallAttempt {
    Installed,
    Failed {
        output: String,
    },
    /// The attempt used all the time it was given.
    TimedOut,
}

/// Where the browser runs: a Docker Sandbox or the worker host. An `Err`
/// from any of these ends the run (it was cancelled or lost its executor).
pub(crate) trait BrowserHost {
    /// Whether the cache entry's directory is visible there.
    fn sees(&self, entry: &Path) -> Result<bool>;
    /// `ID VERSION_ID machine` of the environment.
    fn identity(&self) -> Result<String>;
    /// Whether the repository's Playwright can launch Chromium from
    /// `browsers`, or from the default location when `None`.
    fn launches(&self, browsers: Option<&Path>) -> Result<bool>;
    fn install(&self, timeout: Duration, progress: &dyn Fn()) -> Result<InstallAttempt>;
    /// Copies the installed browsers to `to` on the worker.
    fn export(&self, to: &Path) -> Result<()>;
}

/// Where the run's Chromium came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    /// The mounted cache entry, verified by launching from it.
    CacheHit { browsers: PathBuf },
    /// Already in the environment and verified by launching; nothing was
    /// downloaded.
    AlreadyInstalled,
    /// Installed by this run after `attempts` tries.
    Installed { attempts: u32 },
}

/// Why no Chromium is available after provisioning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Unavailable {
    /// The budget ran out. `attempts` tries were started.
    BudgetExhausted { attempts: u32 },
    /// The install failed. `transient` says whether the last failure was a
    /// download failure that was retried until the attempts ran out.
    Failed {
        attempts: u32,
        transient: bool,
        output: String,
    },
}

/// What happened to the cache entry after an install.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StoreOutcome {
    Stored,
    /// Another run stored the entry first.
    AlreadyPresent,
    /// Nothing was stored, for this reason.
    NotStored(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Provisioned {
    pub result: std::result::Result<Source, Unavailable>,
    /// `None` when no cache applies; otherwise why the cache was not used,
    /// or `None` inside for a hit.
    pub cache_miss: Option<Option<&'static str>>,
    /// Whether launching Chromium was verified after an install. `None`
    /// when it was not checked.
    pub launch_verified: Option<bool>,
    pub store: Option<StoreOutcome>,
    /// Time spent in install attempts and the pauses between them.
    pub install_time: Duration,
}

/// The cache as one run uses it.
pub(crate) struct CacheUse<'a> {
    pub cache: &'a BrowserCache,
    pub plan: &'a SandboxPlan,
}

/// Makes Chromium available: from the verified cache entry, from what the
/// environment already has, or by installing it within `budget`.
///
/// A download is skipped only after Chromium was launched from where it will
/// be used. Only a failure that looks like a download failure is tried
/// again, at most [`INSTALL_ATTEMPTS`] times and never past the budget. The
/// outcome reports what was established and nothing more: an install whose
/// launch could not be verified is not stored and says so.
pub(crate) fn provision(
    host: &dyn BrowserHost,
    cache: Option<CacheUse<'_>>,
    budget: Duration,
    clock: &dyn Clock,
    progress: &dyn Fn(Progress),
) -> Result<Provisioned> {
    let mut cache_miss = None;
    if let Some(cache) = &cache {
        let miss = match cache.cache.lookup(&cache.plan.key) {
            Err(miss) => miss.as_str(),
            Ok(entry) => {
                if !host.sees(&entry.mount)? {
                    "not_mounted"
                } else if !same_environment(&host.identity()?, &entry.manifest.sandbox_identity) {
                    "incompatible_sandbox"
                } else if !host.launches(Some(&entry.browsers))? {
                    "not_ready"
                } else {
                    return Ok(Provisioned {
                        result: Ok(Source::CacheHit {
                            browsers: entry.browsers,
                        }),
                        cache_miss: Some(None),
                        launch_verified: Some(true),
                        store: None,
                        install_time: Duration::ZERO,
                    });
                }
            }
        };
        cache_miss = Some(Some(miss));
        if host.launches(None)? {
            return Ok(Provisioned {
                result: Ok(Source::AlreadyInstalled),
                cache_miss,
                launch_verified: Some(true),
                store: None,
                install_time: Duration::ZERO,
            });
        }
    }
    let started = clock.now();
    let deadline = started + budget;
    let mut attempt = 0;
    let unavailable = loop {
        let remaining = deadline.saturating_sub(clock.now());
        if remaining.is_zero() {
            break Unavailable::BudgetExhausted { attempts: attempt };
        }
        attempt += 1;
        progress(Progress::Attempt {
            attempt,
            remaining,
            miss: cache_miss.flatten(),
        });
        let quiet = || {
            progress(Progress::StillInstalling {
                attempt,
                elapsed: clock.now().saturating_sub(started),
                budget,
            });
        };
        match host.install(remaining, &quiet)? {
            InstallAttempt::Installed => {
                let install_time = clock.now().saturating_sub(started);
                let launch_verified = match &cache {
                    Some(_) => Some(host.launches(None)?),
                    None => None,
                };
                let store = cache
                    .as_ref()
                    .map(|cache| store(host, cache, cache_miss.flatten(), launch_verified));
                return Ok(Provisioned {
                    result: Ok(Source::Installed { attempts: attempt }),
                    cache_miss,
                    launch_verified,
                    store,
                    install_time,
                });
            }
            InstallAttempt::TimedOut => break Unavailable::BudgetExhausted { attempts: attempt },
            InstallAttempt::Failed { output } => {
                let transient = is_transient_download_failure(&output);
                if !transient || attempt >= INSTALL_ATTEMPTS {
                    break Unavailable::Failed {
                        attempts: attempt,
                        transient,
                        output,
                    };
                }
                let pause = Duration::from_secs(u64::from(attempt) * 2);
                if pause >= deadline.saturating_sub(clock.now()) {
                    break Unavailable::BudgetExhausted { attempts: attempt };
                }
                progress(Progress::Retrying {
                    next_attempt: attempt + 1,
                    pause,
                });
                clock.sleep(pause);
            }
        }
    };
    Ok(Provisioned {
        result: Err(unavailable),
        cache_miss,
        launch_verified: None,
        store: None,
        install_time: clock.now().saturating_sub(started),
    })
}

/// Whether a sandbox is the environment an entry was made in. An identity
/// that could not be read matches nothing.
fn same_environment(sandbox: &str, entry: &str) -> bool {
    !sandbox.trim().is_empty() && sandbox == entry
}

/// Stores this run's install as the cache entry, when that is safe: there
/// is no entry yet, the sandbox was created for this run, and Chromium was
/// launched from the install.
fn store(
    host: &dyn BrowserHost,
    cache: &CacheUse<'_>,
    miss: Option<&'static str>,
    launch_verified: Option<bool>,
) -> StoreOutcome {
    let not = |reason: &str| StoreOutcome::NotStored(reason.to_owned());
    if miss != Some("absent") {
        return not(
            "an entry already exists for this environment and was not usable; remove its directory to replace it",
        );
    }
    if !cache.plan.may_store {
        return not("the sandbox was not created for this run");
    }
    if launch_verified != Some(true) {
        return not("launching Chromium from the install could not be verified");
    }
    let staging = match cache.cache.stage(&cache.plan.key, &cache.plan.run_id) {
        Ok(staging) => staging,
        Err(error) => {
            return not(&format!(
                "the worker could not prepare the copy: {}",
                error.kind()
            ));
        }
    };
    let copied = host
        .export(&BrowserCache::staged_browsers(&staging))
        .and_then(|()| host.identity());
    let identity = match copied {
        Ok(identity) if identity.trim().is_empty() => {
            let _ = std::fs::remove_dir_all(&staging);
            return not("the sandbox did not say which system it runs");
        }
        Ok(identity) => identity,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            return not(&format!(
                "the browsers could not be copied out of the sandbox: {error:#}"
            ));
        }
    };
    match cache.cache.store(&cache.plan.key, &staging, &identity) {
        Ok(Stored::Stored) => StoreOutcome::Stored,
        Ok(Stored::AlreadyPresent) => StoreOutcome::AlreadyPresent,
        Err(error) => StoreOutcome::NotStored(error.to_string()),
    }
}

/// What provisioning reports while it works.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Progress {
    Attempt {
        attempt: u32,
        remaining: Duration,
        miss: Option<&'static str>,
    },
    StillInstalling {
        attempt: u32,
        elapsed: Duration,
        budget: Duration,
    },
    Retrying {
        next_attempt: u32,
        pause: Duration,
    },
}

/// Whether an install's output shows a download that failed for a reason
/// that may pass: a dropped or reset connection, a timeout or a name lookup
/// failure. Anything else is not tried again.
pub(crate) fn is_transient_download_failure(output: &str) -> bool {
    let output = output.to_ascii_lowercase();
    [
        "eai_again",
        "econnreset",
        "econnrefused",
        "etimedout",
        "socket hang up",
        "temporary failure in name resolution",
        "could not resolve host",
        "network is unreachable",
        "download failed: server returned code 5",
        "download failure, code=",
        "premature close",
    ]
    .iter()
    .any(|signature| output.contains(signature))
}

/// Tells the agent when browser tests cannot run.
pub(crate) fn with_agent_notice(prompt: &str, unavailable: Option<&str>) -> String {
    match unavailable {
        Some(note) => format!(
            "{prompt}\n\n{note} Do not try to install browsers yourself; leave browser tests to human review, and say so in your final summary.\n"
        ),
        None => prompt.to_owned(),
    }
}

/// Adds the unavailable-browser note to the run summary and PR description.
pub(crate) fn with_summary_note(
    validation_note: Option<String>,
    unavailable: Option<&str>,
) -> Option<String> {
    match (validation_note, unavailable) {
        (Some(note), Some(unavailable)) => Some(format!("{note} {unavailable}")),
        (note, unavailable) => note.or_else(|| unavailable.map(str::to_owned)),
    }
}

fn is_safe_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 64
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

fn npm_version(text: &str) -> Option<String> {
    let lock: serde_json::Value = serde_json::from_str(text).ok()?;
    PACKAGES.iter().find_map(|package| {
        lock.pointer(&format!(
            "/packages/node_modules~1{}/version",
            package.replace('/', "~1")
        ))
        .or_else(|| {
            lock.get("dependencies")
                .and_then(|dependencies| dependencies.get(*package))
                .and_then(|dependency| dependency.get("version"))
        })
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    })
}

fn pnpm_version(text: &str) -> Option<String> {
    PACKAGES.iter().find_map(|package| {
        text.lines().find_map(|line| {
            let key = line
                .trim()
                .strip_suffix(':')?
                .trim_matches(|c| c == '\'' || c == '"');
            let key = key.strip_prefix('/').unwrap_or(key);
            let rest = key.strip_prefix(package)?.strip_prefix(['@', '/'])?;
            let version = rest.split(['(', '_']).next()?;
            version
                .starts_with(|c: char| c.is_ascii_digit())
                .then(|| version.to_owned())
        })
    })
}

fn yarn_version(text: &str) -> Option<String> {
    PACKAGES.iter().find_map(|package| {
        let prefix = format!("{package}@");
        let mut in_entry = false;
        for line in text.lines() {
            if !line.starts_with([' ', '\t']) {
                in_entry = line
                    .trim_end_matches(':')
                    .split(',')
                    .any(|spec| spec.trim().trim_matches('"').starts_with(prefix.as_str()));
            } else if in_entry && let Some(value) = line.trim().strip_prefix("version") {
                return Some(
                    value
                        .trim_start_matches(':')
                        .trim()
                        .trim_matches('"')
                        .to_owned(),
                );
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::{Cell, RefCell};

    use crate::browser_cache::test_support::{install_into, key};

    const IDENTITY: &str = "ubuntu 26.04 aarch64";

    /// Time that only moves when something says it took time.
    #[derive(Default)]
    struct FakeClock(Cell<Duration>);

    impl FakeClock {
        fn advance(&self, by: Duration) {
            self.0.set(self.0.get() + by);
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            self.0.get()
        }

        fn sleep(&self, duration: Duration) {
            self.advance(duration);
        }
    }

    /// What one scripted install attempt does.
    #[derive(Clone)]
    enum Attempt {
        /// Takes this long and succeeds.
        Succeeds(u64),
        /// Takes this long and fails with this output.
        Fails(u64, &'static str),
    }

    /// A sandbox whose installs follow a script on a fake clock. An attempt
    /// that needs more time than it is given times out after exactly that
    /// time, without installing anything.
    struct FakeSandbox<'a> {
        clock: &'a FakeClock,
        script: RefCell<Vec<Attempt>>,
        /// Cache entries visible inside the sandbox.
        mounted: bool,
        identity: &'static str,
        /// Whether Chromium launches from a mounted entry.
        entry_launches: bool,
        /// Whether Chromium is in the sandbox's own location and launches.
        installed: Cell<bool>,
        export_fails: bool,
        installs: Cell<u32>,
        timeouts_given: RefCell<Vec<u64>>,
        exports: Cell<u32>,
        probes: RefCell<Vec<Option<PathBuf>>>,
    }

    impl<'a> FakeSandbox<'a> {
        fn new(clock: &'a FakeClock, script: &[Attempt]) -> Self {
            Self {
                clock,
                script: RefCell::new(script.to_vec()),
                mounted: false,
                identity: IDENTITY,
                entry_launches: true,
                installed: Cell::new(false),
                export_fails: false,
                installs: Cell::new(0),
                timeouts_given: RefCell::new(Vec::new()),
                exports: Cell::new(0),
                probes: RefCell::new(Vec::new()),
            }
        }
    }

    impl BrowserHost for FakeSandbox<'_> {
        fn sees(&self, _entry: &Path) -> Result<bool> {
            Ok(self.mounted)
        }

        fn identity(&self) -> Result<String> {
            Ok(self.identity.to_owned())
        }

        fn launches(&self, browsers: Option<&Path>) -> Result<bool> {
            self.probes
                .borrow_mut()
                .push(browsers.map(Path::to_path_buf));
            Ok(match browsers {
                Some(_) => self.mounted && self.entry_launches,
                None => self.installed.get(),
            })
        }

        fn install(&self, timeout: Duration, progress: &dyn Fn()) -> Result<InstallAttempt> {
            self.installs.set(self.installs.get() + 1);
            self.timeouts_given.borrow_mut().push(timeout.as_secs());
            let attempt = self.script.borrow_mut().remove(0);
            let (seconds, failure) = match attempt {
                Attempt::Succeeds(seconds) => (seconds, None),
                Attempt::Fails(seconds, output) => (seconds, Some(output)),
            };
            let needed = Duration::from_secs(seconds);
            if needed > timeout {
                self.clock.advance(timeout);
                return Ok(InstallAttempt::TimedOut);
            }
            self.clock.advance(needed);
            progress();
            match failure {
                Some(output) => Ok(InstallAttempt::Failed {
                    output: output.to_owned(),
                }),
                None => {
                    self.installed.set(true);
                    Ok(InstallAttempt::Installed)
                }
            }
        }

        fn export(&self, to: &Path) -> Result<()> {
            self.exports.set(self.exports.get() + 1);
            if self.export_fails {
                anyhow::bail!("sbx cp exited with exit status: 1");
            }
            install_into(to);
            Ok(())
        }
    }

    fn plan(run: &str, may_store: bool) -> SandboxPlan {
        SandboxPlan {
            key: key("1.56.1"),
            run_id: run.to_owned(),
            may_store,
            browsers_path: None,
        }
    }

    fn provision_with(
        sandbox: &FakeSandbox<'_>,
        cache: &BrowserCache,
        plan: &SandboxPlan,
        budget: u64,
    ) -> (Provisioned, Vec<Progress>) {
        let events = RefCell::new(Vec::new());
        let provisioned = provision(
            sandbox,
            Some(CacheUse { cache, plan }),
            Duration::from_secs(budget),
            sandbox.clock,
            &|event| events.borrow_mut().push(event),
        )
        .unwrap();
        (provisioned, events.into_inner())
    }

    const BUDGET: u64 = DEFAULT_INSTALL_BUDGET_SECONDS;

    #[test]
    fn a_cold_install_slower_than_the_old_cap_finishes_within_its_own_budget_and_is_stored() {
        let directory = tempfile::tempdir().unwrap();
        let cache = BrowserCache::new(directory.path());
        let clock = FakeClock::default();
        // 1200 s: past the 900 s cap that failed ADD-697's first run.
        let sandbox = FakeSandbox::new(&clock, &[Attempt::Succeeds(1200)]);
        let plan = plan("run-1", true);

        let (provisioned, events) = provision_with(&sandbox, &cache, &plan, BUDGET);

        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        assert_eq!(provisioned.cache_miss, Some(Some("absent")));
        assert_eq!(provisioned.launch_verified, Some(true));
        assert_eq!(provisioned.store, Some(StoreOutcome::Stored));
        assert_eq!(provisioned.install_time, Duration::from_secs(1200));
        assert_eq!(*sandbox.timeouts_given.borrow(), [1800]);
        assert_eq!(
            events[0],
            Progress::Attempt {
                attempt: 1,
                remaining: Duration::from_secs(1800),
                miss: Some("absent"),
            }
        );
        assert!(events.contains(&Progress::StillInstalling {
            attempt: 1,
            elapsed: Duration::from_secs(1200),
            budget: Duration::from_secs(1800),
        }));
        let entry = cache.lookup(&plan.key).unwrap();
        assert_eq!(entry.manifest.sandbox_identity, IDENTITY);
    }

    #[test]
    fn a_warm_sandbox_reuses_the_verified_entry_without_installing() {
        let directory = tempfile::tempdir().unwrap();
        let cache = BrowserCache::new(directory.path());
        let clock = FakeClock::default();
        let first = FakeSandbox::new(&clock, &[Attempt::Succeeds(1200)]);
        provision_with(&first, &cache, &plan("run-1", true), BUDGET);
        let entry = cache.lookup(&key("1.56.1")).unwrap();

        let mut second = FakeSandbox::new(&clock, &[]);
        second.mounted = true;
        let before = clock.now();
        let (provisioned, events) = provision_with(&second, &cache, &plan("run-2", true), BUDGET);

        assert_eq!(
            provisioned.result,
            Ok(Source::CacheHit {
                browsers: entry.browsers.clone()
            })
        );
        assert_eq!(provisioned.cache_miss, Some(None));
        assert_eq!(provisioned.launch_verified, Some(true));
        assert_eq!(provisioned.store, None);
        assert_eq!(provisioned.install_time, Duration::ZERO);
        assert_eq!(second.installs.get(), 0);
        assert_eq!(second.exports.get(), 0);
        assert_eq!(clock.now(), before);
        assert!(events.is_empty());
        // The download was skipped only after launching from the entry.
        assert_eq!(*second.probes.borrow(), [Some(entry.browsers)]);
    }

    #[test]
    fn an_entry_is_not_used_unless_it_is_mounted_compatible_and_launches() {
        let directory = tempfile::tempdir().unwrap();
        let cache = BrowserCache::new(directory.path());
        let clock = FakeClock::default();
        provision_with(
            &FakeSandbox::new(&clock, &[Attempt::Succeeds(10)]),
            &cache,
            &plan("run-1", true),
            BUDGET,
        );

        // A sandbox created before the entry existed does not have it.
        let unmounted = FakeSandbox::new(&clock, &[Attempt::Succeeds(10)]);
        let (provisioned, _) = provision_with(&unmounted, &cache, &plan("run-2", true), BUDGET);
        assert_eq!(provisioned.cache_miss, Some(Some("not_mounted")));
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));

        // The same template name now gives another system.
        let mut other_system = FakeSandbox::new(&clock, &[Attempt::Succeeds(10)]);
        other_system.mounted = true;
        other_system.identity = "ubuntu 24.04 aarch64";
        let (provisioned, _) = provision_with(&other_system, &cache, &plan("run-3", true), BUDGET);
        assert_eq!(provisioned.cache_miss, Some(Some("incompatible_sandbox")));
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        assert!(other_system.probes.borrow().iter().all(Option::is_none));

        // Mounted and compatible, but Chromium does not start from it.
        let mut broken = FakeSandbox::new(&clock, &[Attempt::Succeeds(10)]);
        broken.mounted = true;
        broken.entry_launches = false;
        let (provisioned, _) = provision_with(&broken, &cache, &plan("run-4", true), BUDGET);
        assert_eq!(provisioned.cache_miss, Some(Some("not_ready")));
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        assert_eq!(broken.installs.get(), 1);

        // None of them replaced the entry that exists.
        for sandbox in [&unmounted, &other_system, &broken] {
            assert_eq!(sandbox.exports.get(), 0);
        }
        assert!(matches!(
            provision_with(
                &unmounted_again(&clock),
                &cache,
                &plan("run-5", true),
                BUDGET
            )
            .0
            .store,
            Some(StoreOutcome::NotStored(_))
        ));
        cache.lookup(&key("1.56.1")).unwrap();
    }

    fn unmounted_again(clock: &FakeClock) -> FakeSandbox<'_> {
        FakeSandbox::new(clock, &[Attempt::Succeeds(10)])
    }

    #[test]
    fn a_sandbox_that_already_has_a_launching_chromium_downloads_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let cache = BrowserCache::new(directory.path());
        let clock = FakeClock::default();
        let sandbox = FakeSandbox::new(&clock, &[]);
        sandbox.installed.set(true);

        let (provisioned, events) = provision_with(&sandbox, &cache, &plan("run-1", false), BUDGET);

        assert_eq!(provisioned.result, Ok(Source::AlreadyInstalled));
        assert_eq!(provisioned.cache_miss, Some(Some("absent")));
        assert_eq!(provisioned.store, None);
        assert_eq!(sandbox.installs.get(), 0);
        assert!(events.is_empty());
        assert_eq!(
            cache.lookup(&key("1.56.1")),
            Err(crate::browser_cache::Miss::Absent)
        );
    }

    #[test]
    fn only_a_transient_download_failure_is_tried_again_and_at_most_three_times() {
        let directory = tempfile::tempdir().unwrap();
        let cache = BrowserCache::new(directory.path());
        const RESET: &str = "Error: read ECONNRESET";

        // Two transient failures, then success.
        let clock = FakeClock::default();
        let sandbox = FakeSandbox::new(
            &clock,
            &[
                Attempt::Fails(30, RESET),
                Attempt::Fails(30, RESET),
                Attempt::Succeeds(100),
            ],
        );
        let (provisioned, events) = provision_with(&sandbox, &cache, &plan("run-1", false), BUDGET);
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 3 }));
        // 30 + 2 + 30 + 4 + 100: the pauses count against the budget.
        assert_eq!(provisioned.install_time, Duration::from_secs(166));
        assert_eq!(*sandbox.timeouts_given.borrow(), [1800, 1768, 1734]);
        assert!(events.contains(&Progress::Retrying {
            next_attempt: 2,
            pause: Duration::from_secs(2)
        }));

        // Three transient failures: given up, and said to be transient.
        let clock = FakeClock::default();
        let sandbox = FakeSandbox::new(
            &clock,
            &[
                Attempt::Fails(1, RESET),
                Attempt::Fails(1, RESET),
                Attempt::Fails(1, RESET),
            ],
        );
        let (provisioned, _) = provision_with(&sandbox, &cache, &plan("run-2", false), BUDGET);
        assert_eq!(
            provisioned.result,
            Err(Unavailable::Failed {
                attempts: 3,
                transient: true,
                output: RESET.to_owned()
            })
        );
        assert_eq!(sandbox.installs.get(), 3);
        assert_eq!(provisioned.store, None);

        // A failure that is not a download failure is not tried again.
        let clock = FakeClock::default();
        let sandbox = FakeSandbox::new(
            &clock,
            &[Attempt::Fails(
                1,
                "Playwright does not support chromium on ubuntu26.04",
            )],
        );
        let (provisioned, _) = provision_with(&sandbox, &cache, &plan("run-3", false), BUDGET);
        assert!(matches!(
            provisioned.result,
            Err(Unavailable::Failed {
                attempts: 1,
                transient: false,
                ..
            })
        ));
        assert_eq!(sandbox.installs.get(), 1);
        assert_eq!(
            cache.lookup(&key("1.56.1")),
            Err(crate::browser_cache::Miss::Absent)
        );
    }

    #[test]
    fn the_budget_bounds_all_attempts_together_and_running_out_installs_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let cache = BrowserCache::new(directory.path());

        // One attempt that would need longer than the whole budget.
        let clock = FakeClock::default();
        let sandbox = FakeSandbox::new(&clock, &[Attempt::Succeeds(4000)]);
        let (provisioned, _) = provision_with(&sandbox, &cache, &plan("run-1", true), BUDGET);
        assert_eq!(
            provisioned.result,
            Err(Unavailable::BudgetExhausted { attempts: 1 })
        );
        assert_eq!(provisioned.install_time, Duration::from_secs(1800));
        assert_eq!(provisioned.launch_verified, None);
        assert_eq!(provisioned.store, None);
        assert_eq!(sandbox.exports.get(), 0);

        // A transient failure late in the budget: the second attempt only
        // gets what is left, and when that runs out nothing is tried again.
        let clock = FakeClock::default();
        let sandbox = FakeSandbox::new(
            &clock,
            &[Attempt::Fails(1500, "ETIMEDOUT"), Attempt::Succeeds(1200)],
        );
        let (provisioned, _) = provision_with(&sandbox, &cache, &plan("run-2", true), BUDGET);
        assert_eq!(*sandbox.timeouts_given.borrow(), [1800, 298]);
        assert_eq!(
            provisioned.result,
            Err(Unavailable::BudgetExhausted { attempts: 2 })
        );
        assert_eq!(clock.now(), Duration::from_secs(1800));

        // A failure that leaves less than the pause: no attempt is started.
        let clock = FakeClock::default();
        let sandbox = FakeSandbox::new(&clock, &[Attempt::Fails(1799, "ETIMEDOUT")]);
        let (provisioned, _) = provision_with(&sandbox, &cache, &plan("run-3", true), BUDGET);
        assert_eq!(
            provisioned.result,
            Err(Unavailable::BudgetExhausted { attempts: 1 })
        );
        assert_eq!(sandbox.installs.get(), 1);
        assert_eq!(
            cache.lookup(&key("1.56.1")),
            Err(crate::browser_cache::Miss::Absent)
        );
    }

    #[test]
    fn an_install_is_stored_only_from_a_fresh_sandbox_with_a_verified_launch_and_a_good_copy() {
        let directory = tempfile::tempdir().unwrap();
        let cache = BrowserCache::new(directory.path());
        let clock = FakeClock::default();
        let absent = || {
            assert_eq!(
                cache.lookup(&key("1.56.1")),
                Err(crate::browser_cache::Miss::Absent)
            )
        };

        // A sandbox an earlier attempt worked in.
        let reused = FakeSandbox::new(&clock, &[Attempt::Succeeds(10)]);
        let (provisioned, _) = provision_with(&reused, &cache, &plan("run-1", false), BUDGET);
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        assert_eq!(
            provisioned.store,
            Some(StoreOutcome::NotStored(
                "the sandbox was not created for this run".into()
            ))
        );
        assert_eq!(reused.exports.get(), 0);
        absent();

        // The copy out of the sandbox fails.
        let mut uncopyable = FakeSandbox::new(&clock, &[Attempt::Succeeds(10)]);
        uncopyable.export_fails = true;
        let (provisioned, _) = provision_with(&uncopyable, &cache, &plan("run-2", true), BUDGET);
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        let Some(StoreOutcome::NotStored(reason)) = &provisioned.store else {
            panic!("{:?}", provisioned.store);
        };
        assert!(
            reason.starts_with("the browsers could not be copied out of the sandbox"),
            "{reason}"
        );
        absent();
        assert_eq!(
            std::fs::read_dir(cache.root().join("staging"))
                .unwrap()
                .count(),
            0
        );

        // The install reports success but Chromium does not launch: the run
        // keeps its install, says the launch is unverified, stores nothing.
        struct NeverLaunches<'a>(FakeSandbox<'a>);
        impl BrowserHost for NeverLaunches<'_> {
            fn sees(&self, entry: &Path) -> Result<bool> {
                self.0.sees(entry)
            }
            fn identity(&self) -> Result<String> {
                self.0.identity()
            }
            fn launches(&self, _browsers: Option<&Path>) -> Result<bool> {
                Ok(false)
            }
            fn install(&self, timeout: Duration, progress: &dyn Fn()) -> Result<InstallAttempt> {
                self.0.install(timeout, progress)
            }
            fn export(&self, to: &Path) -> Result<()> {
                self.0.export(to)
            }
        }
        let unverified = NeverLaunches(FakeSandbox::new(&clock, &[Attempt::Succeeds(10)]));
        let provisioned = provision(
            &unverified,
            Some(CacheUse {
                cache: &cache,
                plan: &plan("run-3", true),
            }),
            Duration::from_secs(BUDGET),
            &clock,
            &|_| {},
        )
        .unwrap();
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        assert_eq!(provisioned.launch_verified, Some(false));
        assert_eq!(
            provisioned.store,
            Some(StoreOutcome::NotStored(
                "launching Chromium from the install could not be verified".into()
            ))
        );
        assert_eq!(unverified.0.exports.get(), 0);
        absent();
    }

    #[test]
    fn two_cold_runs_at_once_both_get_a_browser_and_leave_one_entry() {
        let directory = tempfile::tempdir().unwrap();
        let cache = BrowserCache::new(directory.path());
        let outcomes: Vec<_> = ["run-1", "run-2"]
            .map(|run| {
                let cache = cache.clone();
                std::thread::spawn(move || {
                    let clock = FakeClock::default();
                    let sandbox = FakeSandbox::new(&clock, &[Attempt::Succeeds(600)]);
                    provision_with(&sandbox, &cache, &plan(run, true), BUDGET).0
                })
            })
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();

        for provisioned in &outcomes {
            assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        }
        let mut stores: Vec<_> = outcomes
            .iter()
            .map(|outcome| outcome.store.clone().unwrap())
            .collect();
        stores.sort_by_key(|store| *store != StoreOutcome::Stored);
        assert_eq!(stores, [StoreOutcome::Stored, StoreOutcome::AlreadyPresent]);
        cache.lookup(&key("1.56.1")).unwrap();
    }

    #[test]
    fn without_a_cache_the_host_install_keeps_its_budget_and_claims_no_verification() {
        let clock = FakeClock::default();
        let sandbox = FakeSandbox::new(&clock, &[Attempt::Succeeds(1200)]);

        let provisioned =
            provision(&sandbox, None, Duration::from_secs(BUDGET), &clock, &|_| {}).unwrap();

        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        assert_eq!(provisioned.cache_miss, None);
        assert_eq!(provisioned.launch_verified, None);
        assert_eq!(provisioned.store, None);
        assert!(sandbox.probes.borrow().is_empty());
    }

    #[test]
    fn the_install_budget_has_a_default_a_floor_and_a_cap() {
        assert_eq!(install_budget(None), Duration::from_secs(1800));
        assert_eq!(install_budget(Some(2400)), Duration::from_secs(2400));
        assert_eq!(install_budget(Some(1)), Duration::from_secs(60));
        assert_eq!(install_budget(Some(u64::MAX)), Duration::from_secs(7200));
        assert!(install_budget(None) > Duration::from_secs(900));
    }

    #[test]
    fn a_sandbox_gets_the_browsers_path_only_for_an_entry_this_run_verified() {
        let workspaces = tempfile::tempdir().unwrap();
        let cache = BrowserCache::new(workspaces.path());
        let root = workspaces.path().join("run-1").join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let sandbox = |root: &Path| environment(workspaces.path(), false, root);

        // No plan, and a plan with nothing verified: the sandbox's default.
        assert!(sandbox(&root).is_empty());
        let mut plan = plan("run-1", true);
        plan.write(&root).unwrap();
        assert!(sandbox(&root).is_empty());

        // A path that is not the plan's entry is not handed on.
        plan.browsers_path = Some("/somewhere/else".into());
        plan.write(&root).unwrap();
        assert!(sandbox(&root).is_empty());

        // The verified entry.
        let clock = FakeClock::default();
        provision_with(
            &FakeSandbox::new(&clock, &[Attempt::Succeeds(1)]),
            &cache,
            &plan,
            BUDGET,
        );
        let entry = cache.lookup(&plan.key).unwrap();
        plan.browsers_path = Some(entry.browsers.display().to_string());
        plan.write(&root).unwrap();
        assert_eq!(
            sandbox(&root),
            [(
                BROWSERS_PATH_ENV.to_owned(),
                entry.browsers.display().to_string()
            )]
        );

        // The entry disappears: the path is no longer handed on.
        std::fs::remove_dir_all(&entry.mount).unwrap();
        assert!(sandbox(&root).is_empty());
        SandboxPlan::clear(&root);
        assert_eq!(SandboxPlan::read(&root), None);
    }

    #[test]
    fn download_failures_are_told_from_other_install_failures() {
        for transient in [
            "Error: getaddrinfo EAI_AGAIN cdn.playwright.dev",
            "Error: read ECONNRESET",
            "Error: connect ETIMEDOUT 13.107.246.38:443",
            "Error: socket hang up",
            "Error: Download failed: server returned code 503",
            "Download failure, code=1",
        ] {
            assert!(is_transient_download_failure(transient), "{transient}");
        }
        for persistent in [
            "Error: Download failed: server returned code 404",
            "Playwright does not support chromium on ubuntu26.04-arm64",
            "Error: EACCES: permission denied, mkdir '/home/agent/.cache/ms-playwright'",
            "Error: ENOSPC: no space left on device",
            "sh: 1: node_modules/.bin/playwright: not found",
        ] {
            assert!(!is_transient_download_failure(persistent), "{persistent}");
        }
    }

    fn repo(lockfile: &str, contents: &str) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("package.json"), "{}").unwrap();
        std::fs::write(directory.path().join(lockfile), contents).unwrap();
        directory
    }

    #[test]
    fn detects_playwright_from_package_lock() {
        let directory = repo(
            "package-lock.json",
            r#"{"lockfileVersion":3,"packages":{"":{},"node_modules/@playwright/test":{"version":"1.57.0"},"node_modules/playwright":{"version":"1.57.0"}}}"#,
        );
        assert_eq!(locked_version(directory.path()).as_deref(), Some("1.57.0"));
        let legacy = repo(
            "package-lock.json",
            r#"{"lockfileVersion":1,"dependencies":{"playwright":{"version":"1.40.1"}}}"#,
        );
        assert_eq!(locked_version(legacy.path()).as_deref(), Some("1.40.1"));
    }

    #[test]
    fn detects_playwright_from_pnpm_lock() {
        let v9 = repo(
            "pnpm-lock.yaml",
            "lockfileVersion: '9.0'\n\npackages:\n\n  '@playwright/test@1.56.1':\n    resolution: {integrity: sha512-x}\n",
        );
        assert_eq!(locked_version(v9.path()).as_deref(), Some("1.56.1"));
        let v6 = repo(
            "pnpm-lock.yaml",
            "packages:\n\n  /playwright@1.44.0(foo@1.0.0):\n    resolution: {integrity: sha512-x}\n",
        );
        assert_eq!(locked_version(v6.path()).as_deref(), Some("1.44.0"));
    }

    #[test]
    fn detects_playwright_from_yarn_lock() {
        let classic = repo(
            "yarn.lock",
            "\"@playwright/test@^1.50.0\", \"@playwright/test@^1.50.1\":\n  version \"1.50.1\"\n  resolved \"https://x\"\n",
        );
        assert_eq!(locked_version(classic.path()).as_deref(), Some("1.50.1"));
        let berry = repo(
            "yarn.lock",
            "\"playwright@npm:^1.52.0\":\n  version: 1.52.0\n  resolution: \"playwright@npm:1.52.0\"\n",
        );
        assert_eq!(locked_version(berry.path()).as_deref(), Some("1.52.0"));
    }

    #[test]
    fn repositories_without_playwright_are_unaffected() {
        let npm = repo(
            "package-lock.json",
            r#"{"packages":{"node_modules/playwright-core":{"version":"1.57.0"}}}"#,
        );
        assert_eq!(locked_version(npm.path()), None);
        let yarn = repo(
            "yarn.lock",
            "playwright-core@^1.0.0:\n  version \"1.57.0\"\n",
        );
        assert_eq!(locked_version(yarn.path()), None);
        let unsafe_version = repo(
            "package-lock.json",
            r#"{"packages":{"node_modules/playwright":{"version":"1.0.0/../../x"}}}"#,
        );
        assert_eq!(locked_version(unsafe_version.path()), None);
    }

    #[test]
    fn browsers_path_reaches_host_run_agents_only_for_playwright_repositories() {
        let directory = repo(
            "package-lock.json",
            r#"{"packages":{"node_modules/@playwright/test":{"version":"1.57.0"}}}"#,
        );
        assert_eq!(
            environment(Path::new("/work"), true, directory.path()),
            vec![(
                BROWSERS_PATH_ENV.to_owned(),
                "/work/.cache/ms-playwright/1.57.0".to_owned()
            )]
        );
        assert!(environment(Path::new("/work"), false, directory.path()).is_empty());
        let plain = repo("package-lock.json", r#"{"packages":{}}"#);
        assert!(environment(Path::new("/work"), true, plain.path()).is_empty());
    }

    #[test]
    fn unavailable_browser_is_reported_to_agent_summary_and_pull_request() {
        assert_eq!(with_agent_notice("Do it.", None), "Do it.");
        assert!(with_agent_notice("Do it.", Some(UNAVAILABLE_NOTE)).contains(UNAVAILABLE_NOTE));
        assert_eq!(with_summary_note(None, None), None);
        assert_eq!(
            with_summary_note(None, Some(UNAVAILABLE_NOTE)).as_deref(),
            Some(UNAVAILABLE_NOTE)
        );
        let combined =
            with_summary_note(Some("Not validated.".into()), Some(UNAVAILABLE_NOTE)).unwrap();
        assert!(combined.starts_with("Not validated.") && combined.ends_with(UNAVAILABLE_NOTE));
    }

    #[test]
    fn browsers_path_is_outside_the_repository_and_keyed_by_version() {
        assert_eq!(
            browsers_path(Path::new("/work"), "1.57.0"),
            Path::new("/work/.cache/ms-playwright/1.57.0")
        );
    }
}
