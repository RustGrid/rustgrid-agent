//! Worker-owned Playwright browser provisioning.
//!
//! When a repository's lockfile resolves `@playwright/test` or `playwright`,
//! the worker installs the matching Chromium build with the repository's own
//! CLI before the agent starts, so the agent never writes outside the clone.

use std::path::{Path, PathBuf};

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
