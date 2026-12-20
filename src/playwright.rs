//! Worker-owned Playwright browser provisioning.
//!
//! When a repository's lockfile resolves `@playwright/test` or `playwright`,
//! the worker installs the matching Chromium build with the repository's own
//! CLI before the agent starts, so the agent never writes outside the clone.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Result;

pub(crate) const BROWSERS_PATH_ENV: &str = "PLAYWRIGHT_BROWSERS_PATH";
/// No `--with-deps`: system libraries come from the VM image.
pub(crate) const INSTALL_COMMAND: &str = "node_modules/.bin/playwright install chromium";
pub(crate) const UNAVAILABLE_NOTE: &str = "Playwright browser tests could not run: the worker could not install the repository's Playwright Chromium browser.";
/// The installer reported success and Chromium then did not launch.
pub(crate) const UNVERIFIED_NOTE: &str = "Playwright browser tests could not run: the worker installed the repository's Playwright Chromium browser but could not launch it, so it is not known to work.";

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

/// `PLAYWRIGHT_BROWSERS_PATH` for host-run executors when the repository
/// locks Playwright. Docker Sandboxes keep their own default cache because
/// only the run clone crosses into the sandbox.
pub(crate) fn environment(
    workspace_root: &Path,
    runs_on_host: bool,
    root: &Path,
) -> Vec<(String, String)> {
    if !runs_on_host {
        return Vec::new();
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

/// The time one attempt at a run may spend installing Chromium when it is
/// not there yet, over all install attempts. It is separate from the run
/// timeout and from the coding agent's time, and the run's own deadline
/// still ends the run first.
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

/// Time as provisioning sees it, so a slow install can be simulated.
pub(crate) trait Clock {
    fn now(&self) -> Duration;
    /// Waits. A run that is cancelled before, during or by the end of the
    /// wait makes it an error.
    fn sleep(&self, duration: Duration) -> Result<()>;
}

/// The wall clock, with waits that end when the run is cancelled.
pub(crate) struct SystemClock<'a> {
    started: std::time::Instant,
    running: &'a AtomicBool,
}

impl<'a> SystemClock<'a> {
    pub(crate) fn start(running: &'a AtomicBool) -> Self {
        Self {
            started: std::time::Instant::now(),
            running,
        }
    }
}

impl Clock for SystemClock<'_> {
    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    fn sleep(&self, duration: Duration) -> Result<()> {
        let until = std::time::Instant::now() + duration;
        // Cancellation is looked at before every slice of the wait and once
        // more when the wait is over.
        loop {
            if !self.running.load(Ordering::SeqCst) || crate::shutdown::requested() {
                return Err(crate::command::CommandFailure::Cancelled.into());
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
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

/// The executor a run's browser is provisioned in.
pub(crate) trait BrowserHost {
    /// Whether Chromium starts through the repository's own Playwright from
    /// where this executor keeps its browsers.
    fn launches(&self) -> Result<bool>;
    fn install(&self, timeout: Duration, progress: &dyn Fn()) -> Result<InstallAttempt>;
}

/// Where the run's Chromium came from. Either way it was launched.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    /// This executor already had a Chromium that launches, for example
    /// from an earlier attempt in the same sandbox. Nothing was downloaded.
    AlreadyInstalled,
    Installed {
        attempts: u32,
    },
}

/// Why the run has no browser.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Unavailable {
    /// The install did not finish within its budget.
    BudgetExhausted { attempts: u32 },
    /// The installer reported success, and Chromium then did not launch.
    LaunchFailed { attempts: u32 },
    /// The install failed. `transient` says whether the last failure was a
    /// download failure, which is the only kind that is tried again.
    Failed {
        attempts: u32,
        transient: bool,
        output: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Provisioned {
    pub result: Result<Source, Unavailable>,
    /// Time spent installing, pauses included.
    pub install_time: Duration,
}

/// Makes Chromium available in one executor. An executor whose Chromium
/// already launches downloads nothing. A fresh install counts only once
/// Chromium launched from it. The install gets `budget` in total: every
/// attempt, every pause and the time spent reporting count against it.
pub(crate) fn provision(
    host: &dyn BrowserHost,
    budget: Duration,
    clock: &dyn Clock,
    progress: &dyn Fn(Progress),
) -> Result<Provisioned> {
    if host.launches()? {
        return Ok(Provisioned {
            result: Ok(Source::AlreadyInstalled),
            install_time: Duration::ZERO,
        });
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
        progress(Progress::Attempt { attempt, remaining });
        // Reporting takes time too: the attempt gets what is left after it.
        let remaining = deadline.saturating_sub(clock.now());
        if remaining.is_zero() {
            break Unavailable::BudgetExhausted { attempts: attempt };
        }
        let quiet = || {
            progress(Progress::StillInstalling {
                attempt,
                elapsed: clock.now().saturating_sub(started),
                budget,
            });
        };
        match host.install(remaining, &quiet)? {
            InstallAttempt::Installed => {
                if !host.launches()? {
                    break Unavailable::LaunchFailed { attempts: attempt };
                }
                return Ok(Provisioned {
                    result: Ok(Source::Installed { attempts: attempt }),
                    install_time: clock.now().saturating_sub(started),
                });
            }
            // Not tried again here: the time is used up, and a Docker
            // Sandbox executor is stopped when a command times out.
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
                // Reporting takes time too: pause only if it still fits.
                if pause >= deadline.saturating_sub(clock.now()) {
                    break Unavailable::BudgetExhausted { attempts: attempt };
                }
                clock.sleep(pause)?;
            }
        }
    };
    Ok(Provisioned {
        result: Err(unavailable),
        install_time: clock.now().saturating_sub(started),
    })
}

/// What provisioning reports while it works.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Progress {
    Attempt {
        attempt: u32,
        remaining: Duration,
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

    /// Time that only moves when something says it took time.
    #[derive(Default)]
    struct FakeClock(Cell<Duration>, Cell<u32>);

    impl FakeClock {
        fn advance(&self, by: Duration) {
            self.0.set(self.0.get() + by);
        }

        fn pauses(&self) -> u32 {
            self.1.get()
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            self.0.get()
        }

        fn sleep(&self, duration: Duration) -> Result<()> {
            self.1.set(self.1.get() + 1);
            self.advance(duration);
            Ok(())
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

    /// An executor whose installs follow a script on a fake clock. An
    /// attempt that needs more time than it is given times out after exactly
    /// that time, without installing anything.
    struct FakeExecutor<'a> {
        clock: &'a FakeClock,
        script: RefCell<Vec<Attempt>>,
        /// Whether Chromium is installed here.
        installed: Cell<bool>,
        /// Whether an installed Chromium starts.
        launchable: bool,
        installs: Cell<u32>,
        timeouts_given: RefCell<Vec<u64>>,
        probes: Cell<u32>,
    }

    impl<'a> FakeExecutor<'a> {
        fn new(clock: &'a FakeClock, script: &[Attempt]) -> Self {
            Self {
                clock,
                script: RefCell::new(script.to_vec()),
                installed: Cell::new(false),
                launchable: true,
                installs: Cell::new(0),
                timeouts_given: RefCell::new(Vec::new()),
                probes: Cell::new(0),
            }
        }
    }

    impl BrowserHost for FakeExecutor<'_> {
        fn launches(&self) -> Result<bool> {
            self.probes.set(self.probes.get() + 1);
            Ok(self.installed.get() && self.launchable)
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
    }

    const BUDGET: u64 = DEFAULT_INSTALL_BUDGET_SECONDS;

    fn provision_in(executor: &FakeExecutor<'_>, budget: u64) -> (Provisioned, Vec<Progress>) {
        let events = RefCell::new(Vec::new());
        let provisioned = provision(
            executor,
            Duration::from_secs(budget),
            executor.clock,
            &|event| events.borrow_mut().push(event),
        )
        .unwrap();
        (provisioned, events.into_inner())
    }

    #[test]
    fn a_cold_install_slower_than_the_old_cap_finishes_within_its_own_budget() {
        let clock = FakeClock::default();
        // 1200 s: past the 900 s cap that failed ADD-697's first run.
        let executor = FakeExecutor::new(&clock, &[Attempt::Succeeds(1200)]);

        let (provisioned, events) = provision_in(&executor, BUDGET);

        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        assert_eq!(provisioned.install_time, Duration::from_secs(1200));
        assert_eq!(*executor.timeouts_given.borrow(), [1800]);
        assert_eq!(
            events,
            [
                Progress::Attempt {
                    attempt: 1,
                    remaining: Duration::from_secs(1800),
                },
                Progress::StillInstalling {
                    attempt: 1,
                    elapsed: Duration::from_secs(1200),
                    budget: Duration::from_secs(1800),
                },
            ]
        );
    }

    #[test]
    fn an_executor_whose_chromium_already_launches_downloads_nothing() {
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(&clock, &[]);
        executor.installed.set(true);

        let (provisioned, events) = provision_in(&executor, BUDGET);

        assert_eq!(provisioned.result, Ok(Source::AlreadyInstalled));
        assert_eq!(provisioned.install_time, Duration::ZERO);
        assert_eq!(executor.installs.get(), 0);
        assert!(events.is_empty());
        assert_eq!(clock.now(), Duration::ZERO);
    }

    #[test]
    fn an_install_that_exits_successfully_but_does_not_launch_is_not_available() {
        let clock = FakeClock::default();
        let mut executor = FakeExecutor::new(&clock, &[Attempt::Succeeds(10)]);
        executor.launchable = false;

        let (provisioned, _) = provision_in(&executor, BUDGET);

        assert_eq!(
            provisioned.result,
            Err(Unavailable::LaunchFailed { attempts: 1 })
        );
        // Not installed again: the installer already said it was done.
        assert_eq!(executor.installs.get(), 1);
        assert_eq!(executor.probes.get(), 2);
    }

    #[test]
    fn time_spent_reporting_is_taken_from_the_attempt() {
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(&clock, &[Attempt::Succeeds(100)]);

        // Reporting the attempt takes 40 s of a 300 s budget.
        let provisioned = provision(&executor, Duration::from_secs(300), &clock, &|event| {
            if matches!(event, Progress::Attempt { .. }) {
                clock.advance(Duration::from_secs(40));
            }
        })
        .unwrap();
        assert_eq!(*executor.timeouts_given.borrow(), [260]);
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 1 }));
        assert_eq!(provisioned.install_time, Duration::from_secs(140));

        // Reporting that uses the whole budget leaves no attempt to start.
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(&clock, &[Attempt::Succeeds(1)]);
        let provisioned = provision(&executor, Duration::from_secs(60), &clock, &|_| {
            clock.advance(Duration::from_secs(60));
        })
        .unwrap();
        assert_eq!(
            provisioned.result,
            Err(Unavailable::BudgetExhausted { attempts: 1 })
        );
        assert_eq!(executor.installs.get(), 0);

        // Reporting a retry uses up what was left: no pause is taken and no
        // further attempt is started.
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(
            &clock,
            &[Attempt::Fails(10, "ECONNRESET"), Attempt::Succeeds(1)],
        );
        let provisioned = provision(&executor, Duration::from_secs(50), &clock, &|event| {
            if matches!(event, Progress::Retrying { .. }) {
                clock.advance(Duration::from_secs(39));
            }
        })
        .unwrap();
        assert_eq!(
            provisioned.result,
            Err(Unavailable::BudgetExhausted { attempts: 1 })
        );
        assert_eq!(clock.pauses(), 0);
        assert_eq!(clock.now(), Duration::from_secs(49));
        assert_eq!(executor.installs.get(), 1);

        // A slow report that still leaves room: the pause is taken and the
        // next attempt gets what is left after report and pause.
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(
            &clock,
            &[Attempt::Fails(10, "ECONNRESET"), Attempt::Succeeds(1)],
        );
        let provisioned = provision(&executor, Duration::from_secs(50), &clock, &|event| {
            if matches!(event, Progress::Retrying { .. }) {
                clock.advance(Duration::from_secs(30));
            }
        })
        .unwrap();
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 2 }));
        assert_eq!(clock.pauses(), 1);
        assert_eq!(*executor.timeouts_given.borrow(), [50, 8]);
    }

    #[test]
    fn a_cancelled_run_does_not_sit_out_the_pause_before_a_retry() {
        // The fake clock: a cancelled pause ends provisioning with its error.
        struct Cancelled<'a>(&'a FakeClock);
        impl Clock for Cancelled<'_> {
            fn now(&self) -> Duration {
                self.0.now()
            }
            fn sleep(&self, _duration: Duration) -> Result<()> {
                Err(crate::command::CommandFailure::Cancelled.into())
            }
        }
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(
            &clock,
            &[Attempt::Fails(1, "ECONNRESET"), Attempt::Succeeds(1)],
        );
        let error = provision(
            &executor,
            Duration::from_secs(BUDGET),
            &Cancelled(&clock),
            &|_| {},
        )
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<crate::command::CommandFailure>(),
            Some(crate::command::CommandFailure::Cancelled)
        ));
        assert_eq!(executor.installs.get(), 1);

        // The real clock: a run that is no longer running ends a long pause
        // at once, and a running one waits it out.
        let running = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let error = SystemClock::start(&running)
            .sleep(Duration::from_secs(30))
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(
            error.downcast_ref::<crate::command::CommandFailure>(),
            Some(crate::command::CommandFailure::Cancelled)
        ));
        // Cancelled while it waits: it ends within a slice, as an error.
        let running = AtomicBool::new(true);
        let started = std::time::Instant::now();
        let error = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                running.store(false, Ordering::SeqCst);
            });
            SystemClock::start(&running)
                .sleep(Duration::from_secs(30))
                .unwrap_err()
        });
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(
            error.downcast_ref::<crate::command::CommandFailure>(),
            Some(crate::command::CommandFailure::Cancelled)
        ));
        let running = AtomicBool::new(true);
        let started = std::time::Instant::now();
        SystemClock::start(&running)
            .sleep(Duration::from_millis(150))
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(150));
    }

    #[test]
    fn only_a_transient_download_failure_is_tried_again_and_at_most_three_times() {
        const RESET: &str = "Error: read ECONNRESET";

        // Two transient failures, then success.
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(
            &clock,
            &[
                Attempt::Fails(30, RESET),
                Attempt::Fails(30, RESET),
                Attempt::Succeeds(100),
            ],
        );
        let (provisioned, events) = provision_in(&executor, BUDGET);
        assert_eq!(provisioned.result, Ok(Source::Installed { attempts: 3 }));
        // 30 + 2 + 30 + 4 + 100: the pauses count against the budget.
        assert_eq!(provisioned.install_time, Duration::from_secs(166));
        assert_eq!(*executor.timeouts_given.borrow(), [1800, 1768, 1734]);
        assert!(events.contains(&Progress::Retrying {
            next_attempt: 2,
            pause: Duration::from_secs(2)
        }));
        assert!(events.contains(&Progress::Retrying {
            next_attempt: 3,
            pause: Duration::from_secs(4)
        }));

        // Three transient failures: given up, and said to be transient.
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(
            &clock,
            &[
                Attempt::Fails(1, RESET),
                Attempt::Fails(1, RESET),
                Attempt::Fails(1, RESET),
            ],
        );
        let (provisioned, _) = provision_in(&executor, BUDGET);
        assert_eq!(
            provisioned.result,
            Err(Unavailable::Failed {
                attempts: 3,
                transient: true,
                output: RESET.to_owned()
            })
        );
        assert_eq!(executor.installs.get(), 3);

        // A failure that is not a download failure is not tried again.
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(
            &clock,
            &[Attempt::Fails(
                1,
                "Playwright does not support chromium on ubuntu26.04",
            )],
        );
        let (provisioned, _) = provision_in(&executor, BUDGET);
        assert!(matches!(
            provisioned.result,
            Err(Unavailable::Failed {
                attempts: 1,
                transient: false,
                ..
            })
        ));
        assert_eq!(executor.installs.get(), 1);
    }

    #[test]
    fn the_budget_bounds_all_attempts_together() {
        // One attempt that would need longer than the whole budget.
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(&clock, &[Attempt::Succeeds(4000)]);
        let (provisioned, _) = provision_in(&executor, BUDGET);
        assert_eq!(
            provisioned.result,
            Err(Unavailable::BudgetExhausted { attempts: 1 })
        );
        assert_eq!(provisioned.install_time, Duration::from_secs(1800));
        // A timeout is not tried again.
        assert_eq!(executor.installs.get(), 1);

        // A transient failure late in the budget: the second attempt only
        // gets what is left.
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(
            &clock,
            &[Attempt::Fails(1500, "ETIMEDOUT"), Attempt::Succeeds(1200)],
        );
        let (provisioned, _) = provision_in(&executor, BUDGET);
        assert_eq!(*executor.timeouts_given.borrow(), [1800, 298]);
        assert_eq!(
            provisioned.result,
            Err(Unavailable::BudgetExhausted { attempts: 2 })
        );
        assert_eq!(clock.now(), Duration::from_secs(1800));

        // A failure that leaves less than the pause: no attempt is started.
        let clock = FakeClock::default();
        let executor = FakeExecutor::new(&clock, &[Attempt::Fails(1799, "ETIMEDOUT")]);
        let (provisioned, events) = provision_in(&executor, BUDGET);
        // And no retry is announced that will not happen.
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Progress::Retrying { .. }))
        );
        assert_eq!(
            provisioned.result,
            Err(Unavailable::BudgetExhausted { attempts: 1 })
        );
        assert_eq!(executor.installs.get(), 1);
        assert!(clock.now() <= Duration::from_secs(1800));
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
