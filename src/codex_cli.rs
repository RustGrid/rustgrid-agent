//! The Codex CLI a run's signed policy pins (AGENT-108).
//!
//! RustGrid can name, in `agent.codex_version`, the exact Codex CLI a
//! gateway Codex run needs: a hosted VM installs one per gateway route,
//! because a Codex new enough for OpenAI's newest models sends tools xAI
//! refuses. The worker then runs a Codex that reports exactly that version
//! (`codex-cli <version>`) and refuses the run before the agent starts when
//! none does. A policy without the field runs its command as before.
//!
//! The candidates are the policy's program as `PATH` finds it, then each
//! absolute path in [`CODEX_EXECUTABLES_ENV`], which names Codex CLIs
//! installed beside it.

use std::{
    ffi::OsStr,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Codex CLIs besides the one on `PATH`, as absolute paths separated like
/// `PATH`. A hosted VM sets it to the OpenAI route's CLI.
pub(crate) const CODEX_EXECUTABLES_ENV: &str = "RUSTGRID_CODEX_EXECUTABLES";

/// How long `codex --version` may take.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// What `codex --version` prints for `version`.
pub(crate) fn version_line(version: &str) -> String {
    format!("codex-cli {version}")
}

/// Whether `value` is an exact numeric version such as `0.180.0`.
pub(crate) fn is_exact_version(value: &str) -> bool {
    let parts = value.split('.').collect::<Vec<_>>();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The Codex to run for a policy pinned to `version`, whose command starts
/// with `program`, on this host: the first candidate reporting exactly that
/// version. The error is the refusal a person reads.
pub(crate) fn pinned_codex(version: &str, program: &str) -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH");
    #[cfg(test)]
    let extra = test_support::EXTRA_EXECUTABLES
        .with(|extra| extra.borrow().clone())
        .or_else(|| std::env::var_os(CODEX_EXECUTABLES_ENV));
    #[cfg(not(test))]
    let extra = std::env::var_os(CODEX_EXECUTABLES_ENV);
    let candidates = candidates(program, path.as_deref(), extra.as_deref());
    resolve(version, &candidates, reported_version)
}

/// `program` as `path` finds it (or as given when it names a path), then
/// every absolute entry of `extra`, without duplicates.
pub(crate) fn candidates(
    program: &str,
    path: Option<&OsStr>,
    extra: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if program.contains('/') {
        found.push(PathBuf::from(program));
    } else if let Some(on_path) = path.and_then(|path| {
        std::env::split_paths(path)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(program))
            .find(|candidate| candidate.is_file())
    }) {
        found.push(on_path);
    }
    if let Some(extra) = extra {
        for candidate in std::env::split_paths(extra) {
            if candidate.is_absolute() && !found.contains(&candidate) {
                found.push(candidate);
            }
        }
    }
    found
}

/// The first of `candidates` for which `probe` reports exactly
/// `codex-cli <version>`; otherwise a refusal that lists what each one
/// reported.
pub(crate) fn resolve(
    version: &str,
    candidates: &[PathBuf],
    probe: impl Fn(&Path) -> Result<String, String>,
) -> Result<PathBuf, String> {
    let required = version_line(version);
    let mut seen = Vec::new();
    for candidate in candidates {
        match probe(candidate) {
            Ok(reported) if reported == required => return Ok(candidate.clone()),
            Ok(reported) => seen.push(format!("{} reports {reported:?}", candidate.display())),
            Err(error) => seen.push(format!("{}: {error}", candidate.display())),
        }
    }
    let found = if seen.is_empty() {
        format!("no Codex CLI was found on PATH or in {CODEX_EXECUTABLES_ENV}")
    } else {
        seen.join("; ")
    };
    Err(format!(
        "This run's policy pins Codex CLI {version} for its model gateway route, and no Codex CLI on this worker reports it ({found}). Install Codex {version} (npm @openai/codex@{version}, checked against its npm integrity) and name it in {CODEX_EXECUTABLES_ENV} or on PATH, restart the worker, then retry"
    ))
}

/// What `program --version` prints, trimmed, run with an empty environment
/// and a time limit.
pub(crate) fn reported_version(program: &Path) -> Result<String, String> {
    if !program.is_file() {
        return Err("not found".into());
    }
    let mut child = Command::new(program)
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not run it: {error}"))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < VERSION_TIMEOUT => {
                thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "--version did not finish within {}s",
                    VERSION_TIMEOUT.as_secs()
                ));
            }
            Err(error) => return Err(format!("could not wait for it: {error}")),
        }
    };
    let mut stdout = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        let _ = pipe.read_to_string(&mut stdout);
    }
    if !status.success() {
        return Err(format!("--version exited with {status}"));
    }
    Ok(stdout.trim().to_owned())
}

/// Tests name the extra Codex CLIs per thread: the process environment is
/// shared by tests running in parallel.
#[cfg(test)]
pub(crate) mod test_support {
    use std::{cell::RefCell, ffi::OsString};

    thread_local! {
        /// Stands in for [`super::CODEX_EXECUTABLES_ENV`] on this thread.
        pub(crate) static EXTRA_EXECUTABLES: RefCell<Option<OsString>> = const { RefCell::new(None) };
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A script that prints `line` for `--version`, in its own directory.
    fn fake_codex(dir: &Path, name: &str, line: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = dir.join(name);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("codex");
        std::fs::write(&path, format!("#!/bin/sh\necho '{line}'\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rg-codex-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_pinned_version_picks_the_cli_that_reports_it() {
        let dir = scratch();
        let path_cli = fake_codex(&dir, "path", "codex-cli 0.144.4");
        let openai_cli = fake_codex(&dir, "openai", "codex-cli 0.180.0");
        let path = std::env::join_paths([path_cli.parent().unwrap()]).unwrap();
        let extra = std::env::join_paths([&openai_cli]).unwrap();
        let candidates = candidates("codex", Some(&path), Some(&extra));
        assert_eq!(candidates, [path_cli.clone(), openai_cli.clone()]);

        // Each route gets its own CLI, whichever comes first.
        assert_eq!(
            resolve("0.144.4", &candidates, reported_version),
            Ok(path_cli)
        );
        assert_eq!(
            resolve("0.180.0", &candidates, reported_version),
            Ok(openai_cli)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_mismatched_cli_is_refused_with_what_was_found() {
        let dir = scratch();
        let path_cli = fake_codex(&dir, "path", "codex-cli 0.144.4");
        let close = fake_codex(&dir, "close", "codex-cli 0.180.0-alpha.1");
        let missing = dir.join("missing/bin/codex");
        let candidates = [path_cli, close, missing];
        let refusal = resolve("0.180.0", &candidates, reported_version).unwrap_err();
        assert!(refusal.contains("pins Codex CLI 0.180.0"), "{refusal}");
        assert!(
            refusal.contains("reports \"codex-cli 0.144.4\""),
            "{refusal}"
        );
        assert!(
            refusal.contains("reports \"codex-cli 0.180.0-alpha.1\""),
            "{refusal}"
        );
        assert!(
            refusal.contains("missing/bin/codex: not found"),
            "{refusal}"
        );
        assert!(refusal.contains(CODEX_EXECUTABLES_ENV), "{refusal}");

        let refusal = resolve("0.180.0", &[], reported_version).unwrap_err();
        assert!(refusal.contains("no Codex CLI was found"), "{refusal}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cli_that_fails_or_prints_more_is_not_the_pinned_one() {
        let dir = scratch();
        let failing = dir.join("failing");
        std::fs::create_dir_all(&failing).unwrap();
        let failing = {
            use std::os::unix::fs::PermissionsExt as _;
            let path = failing.join("codex");
            std::fs::write(&path, "#!/bin/sh\necho 'codex-cli 0.180.0'\nexit 3\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let prefixed = fake_codex(&dir, "prefixed", "codex-cli 0.180.0 (patched)");
        assert!(reported_version(&failing).unwrap_err().contains("exited"));
        assert!(resolve("0.180.0", &[failing, prefixed], reported_version).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_absolute_extra_paths_are_candidates_and_a_path_program_is_kept() {
        let extra =
            std::env::join_paths(["relative/codex", "/opt/codex-openai/bin/codex"]).unwrap();
        assert_eq!(
            candidates("/usr/local/bin/codex", None, Some(&extra)),
            [
                PathBuf::from("/usr/local/bin/codex"),
                PathBuf::from("/opt/codex-openai/bin/codex")
            ]
        );
        assert_eq!(candidates("codex", None, None), Vec::<PathBuf>::new());
    }

    /// The real CLIs, as a hosted VM has them: `CODEX_BINS` lists Codex
    /// binaries separated like `PATH`, and each route's pin picks its own.
    /// `CODEX_BINS=/path/0.144.4/codex:/path/0.180.0/codex cargo test codex_cli -- --ignored`
    #[test]
    #[ignore = "needs real Codex CLIs in CODEX_BINS"]
    fn real_codex_clis_resolve_by_version() {
        let bins = std::env::var_os("CODEX_BINS").expect("set CODEX_BINS");
        let candidates = candidates("codex", None, Some(&bins));
        for version in ["0.144.4", "0.180.0"] {
            let picked = resolve(version, &candidates, reported_version).unwrap();
            assert_eq!(reported_version(&picked).unwrap(), version_line(version));
            eprintln!("Codex {version}: {}", picked.display());
        }
        assert!(resolve("0.177.1", &candidates, reported_version).is_err());
    }

    #[test]
    fn exact_versions_only() {
        assert!(is_exact_version("0.180.0"));
        for value in ["0.180", "latest", "0.180.0-alpha.1", "", "0..1", "v0.180.0"] {
            assert!(!is_exact_version(value), "{value}");
        }
    }
}
