//! Quality gates that fail because the machine lacks something.
//!
//! A gate that cannot start a Playwright browser or load a shared library is
//! an infrastructure failure: no code change installs it, so the agent is
//! never sent back to repair it. A required gate that fails this way stops
//! the run, naming what is missing and how to install it.
//!
//! A missing command or toolchain is different: the agent may have caused it
//! (a typo, an undeclared dependency, a bad toolchain pin), so it goes to a
//! repair session with a hint naming what the gate could not find.

use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

/// What a failed gate's output says the machine lacks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MissingEnvironment {
    /// The output signature that matched, for example
    /// `Playwright browserType.launch: Executable doesn't exist`.
    pub signature: String,
    /// What is missing, for example `Firefox and WebKit aren't installed`.
    pub missing: String,
    /// What to do about it.
    pub remedy: String,
}

const PLAYWRIGHT_BROWSERS: [(&str, &str); 3] = [
    ("chromium", "Chromium"),
    ("firefox", "Firefox"),
    ("webkit", "WebKit"),
];

/// What the failed gate's output says the machine lacks, if every failure
/// in it is one of the reports Playwright or the dynamic loader writes when
/// it cannot find what it needs. Only whole, tool-specific lines count, so
/// test names and assertion messages that mention the same words are not
/// taken for a missing environment.
pub(crate) fn classify(output: &str, repo_root: &Path) -> Option<MissingEnvironment> {
    missing_playwright_browsers(output).or_else(|| missing_shared_library(output, repo_root))
}

/// A hint for the repair session when the failed gate's output says a
/// command or toolchain could not be found. The agent may have caused it,
/// so it is repaired rather than stopped, but the agent should know.
pub(crate) fn repair_hint(output: &str) -> Option<String> {
    let missing = missing_command(output).or_else(|| missing_toolchain(output))?;
    Some(format!(
        "The gate output reports that {} ({}). If the change needs it, add it as a declared dependency or fix the name; if the machine should provide it, change nothing and end with `RUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED` naming what to install.",
        missing.missing, missing.signature
    ))
}

/// Whether a line reports a failure of any kind: an error, a failed
/// expectation or assertion, a timeout, or a test runner's failed mark.
/// Summary counts such as `96 failed` are not failures in themselves.
fn reports_failure(line: &str) -> bool {
    let line = line.trim();
    let lower = line.to_ascii_lowercase();
    lower.contains("error")
        || lower.contains("expect(")
        || lower.contains("assert")
        || lower.contains("timeout")
        || lower.contains("panicked at")
        || line.starts_with("E ")
        || matches!(lower.split_whitespace().next(), Some("fail" | "failed"))
        || lower.starts_with("--- fail:")
        || lower.starts_with("diff in ")
        || line.ends_with(" FAILED")
        || lower.starts_with("[warn] code style issues found")
}

/// Whether any line other than the missing-environment reports themselves
/// reports a failure: then the code may be at fault, and goes to repair.
fn other_failure(output: &str, is_signature: impl Fn(&str) -> bool) -> bool {
    output
        .lines()
        .any(|line| !is_signature(line) && reports_failure(line))
}

/// Playwright's `browserType.launch: Executable doesn't exist at
/// .../ms-playwright/<browser>-<revision>/...` line, as the browser id.
fn launch_failure(line: &str) -> Option<&'static str> {
    let (_, path) = line.split_once("Executable doesn't exist at ")?;
    if !line.contains("browserType.launch") {
        return None;
    }
    let (_, rest) = path.split_once("ms-playwright/")?;
    let directory = rest.split('/').next()?;
    PLAYWRIGHT_BROWSERS
        .iter()
        .find(|(prefix, _)| {
            directory
                .strip_prefix(prefix)
                .and_then(|tail| {
                    tail.strip_prefix('-')
                        .or_else(|| tail.strip_prefix("_headless_shell-"))
                })
                .is_some_and(|revision| {
                    !revision.is_empty() && revision.bytes().all(|byte| byte.is_ascii_digit())
                })
        })
        .map(|(id, _)| *id)
}

/// A Playwright failed-test header, with or without a named project.
fn failed_test_header(line: &str) -> bool {
    let Some((number, rest)) = line.trim().split_once(") ") else {
        return false;
    };
    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) && rest.contains(" › ")
}

/// Playwright, when a browser it launches is not installed:
/// `browserType.launch: Executable doesn't exist at
/// /root/.cache/ms-playwright/firefox-1532/firefox/firefox`.
///
/// Every failed test block must report its own missing browser, with no
/// other failure. A project may use a custom name unrelated to the browser.
fn missing_playwright_browsers(output: &str) -> Option<MissingEnvironment> {
    if other_failure(output, |line| launch_failure(line).is_some()) {
        return None;
    }
    let mut missing = BTreeSet::new();
    let mut in_test = false;
    let mut test_browser = None;
    for line in output.lines() {
        if failed_test_header(line) {
            if in_test {
                missing.insert(test_browser?);
            }
            in_test = true;
            test_browser = None;
        } else if let Some(browser) = launch_failure(line) {
            if !in_test || test_browser.is_some_and(|previous| previous != browser) {
                return None;
            }
            test_browser = Some(browser);
        }
    }
    // Another block's browser error never explains a failed test, even if
    // both use the same project or their names contain the same browser ID.
    missing.insert(test_browser?);
    let browsers = PLAYWRIGHT_BROWSERS
        .iter()
        .filter(|(id, _)| missing.contains(id))
        .collect::<BTreeSet<_>>();
    let names = browsers.iter().map(|(_, name)| *name).collect::<Vec<_>>();
    let ids = browsers.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    let installed = PLAYWRIGHT_BROWSERS
        .iter()
        .filter(|browser| !browsers.contains(browser))
        .map(|(id, _)| format!("`--project={id}`"))
        .collect::<Vec<_>>();
    let mut remedy = format!("run `playwright install {}`", ids.join(" "));
    if !installed.is_empty() {
        remedy.push_str(&format!(" or limit the gate to {}", installed.join(" or ")));
    }
    Some(MissingEnvironment {
        signature: "Playwright browserType.launch: Executable doesn't exist".to_owned(),
        missing: format!(
            "{} {} installed",
            join_names(&names),
            if names.len() == 1 { "isn't" } else { "aren't" }
        ),
        remedy,
    })
}

/// The dynamic loader: `node: error while loading shared libraries:
/// libnss3.so: cannot open shared object file: No such file or directory`.
/// A binary or library built in the workspace, such as
/// `./target/debug/app`, is the change's own and goes to repair.
fn missing_shared_library(output: &str, repo_root: &Path) -> Option<MissingEnvironment> {
    let library = output
        .lines()
        .find_map(|line| loader_failure(line, repo_root))?;
    if other_failure(output, |line| loader_failure(line, repo_root).is_some()) {
        return None;
    }
    Some(MissingEnvironment {
        signature: "error while loading shared libraries".to_owned(),
        missing: format!("the shared library `{library}` isn't installed"),
        remedy: format!(
            "install the system package that provides `{library}` on the machine that runs the gate"
        ),
    })
}

/// The library a loader failure line names, unless the binary or the
/// library is in the workspace.
fn loader_failure<'a>(line: &'a str, repo_root: &Path) -> Option<&'a str> {
    let (binary, rest) = line.split_once(": error while loading shared libraries: ")?;
    let (library, _) = rest.split_once(": cannot open shared object file")?;
    let library = library.trim();
    let binary = binary.trim();
    (!library.is_empty()
        && !library.contains(char::is_whitespace)
        && !in_workspace(binary, repo_root)
        && !in_workspace(library, repo_root))
    .then_some(library)
}

/// The loader can name a host tool by bare name; a path belongs to the
/// workspace only when its normalized components lie under the repo root.
fn in_workspace(path: &str, repo_root: &Path) -> bool {
    if !path.contains('/') {
        return false;
    }
    let path = Path::new(path);
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        repo_root.join(path)
    };
    normalize_path(&absolute).starts_with(normalize_path(repo_root))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// rustup, when the pinned toolchain is absent:
/// `error: toolchain '1.94-x86_64-unknown-linux-gnu' is not installed`.
fn missing_toolchain(output: &str) -> Option<MissingEnvironment> {
    output.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("error: toolchain '")?;
        let (toolchain, tail) = rest.split_once('\'')?;
        (tail.trim() == "is not installed" && !toolchain.is_empty()).then(|| MissingEnvironment {
            signature: "toolchain is not installed".to_owned(),
            missing: format!("the toolchain `{toolchain}` isn't installed"),
            remedy: format!("run `rustup toolchain install {toolchain}`"),
        })
    })
}

/// A shell that cannot find a command: bash's `bash: line 1: tool: command
/// not found` or `tool: command not found`, and dash's `sh: 1: tool: not
/// found`.
fn missing_command(output: &str) -> Option<MissingEnvironment> {
    output.lines().find_map(|line| {
        let line = line.trim_end();
        let command = if let Some(rest) = line.strip_suffix(": command not found") {
            rest.rsplit(": ").next()
        } else {
            let rest = line.strip_suffix(": not found")?;
            let mut parts = rest.split(": ");
            let shell = parts.next()?;
            let line_number = parts.next()?;
            let command = parts.next()?;
            (parts.next().is_none()
                && shell.ends_with("sh")
                && line_number.chars().all(|c| c.is_ascii_digit()))
            .then_some(command)
        }?;
        let command = command.trim();
        (!command.is_empty() && !command.contains(char::is_whitespace)).then(|| {
            MissingEnvironment {
                signature: "command not found".to_owned(),
                missing: format!("the command `{command}` isn't installed"),
                remedy: format!(
                    "install `{command}` on the machine that runs the gate or remove it from the gate"
                ),
            }
        })
    })
}

fn join_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(output: &str) -> Option<MissingEnvironment> {
        super::classify(output, Path::new("/home/agent/repo"))
    }

    /// Trimmed from WEB-11's cloud run `9090c230`: Chromium passed, Firefox
    /// and WebKit could not launch.
    const WEB_11_OUTPUT: &str = r#"
> web@0.1.0 test
> playwright test

Running 144 tests using 4 workers

  ✓  1 [chromium] › tests/board.spec.ts:12:3 › board › shows columns (1.2s)
  ✘  2 [firefox] › tests/board.spec.ts:12:3 › board › shows columns (3ms)
  ✘  3 [webkit] › tests/board.spec.ts:12:3 › board › shows columns (2ms)

  1) [firefox] › tests/board.spec.ts:12:3 › board › shows columns ─────────────

    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/firefox-1532/firefox/firefox
    ╔═════════════════════════════════════════════════════════════════════════╗
    ║ Looks like Playwright Test or Playwright was just installed or updated. ║
    ║ Please run the following command to download new browsers:              ║
    ║                                                                         ║
    ║     npx playwright install                                              ║
    ╚═════════════════════════════════════════════════════════════════════════╝

  2) [webkit] › tests/board.spec.ts:12:3 › board › shows columns ──────────────

    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/webkit-2248/pw_run.sh

  96 failed
  48 passed (41.0s)
"#;

    #[test]
    fn the_web_11_output_is_missing_firefox_and_webkit() {
        let missing = classify(WEB_11_OUTPUT).expect("missing browsers");
        assert_eq!(missing.missing, "Firefox and WebKit aren't installed");
        assert_eq!(
            missing.remedy,
            "run `playwright install firefox webkit` or limit the gate to `--project=chromium`"
        );
        assert!(missing.signature.contains("Executable doesn't exist"));
    }

    #[test]
    fn a_missing_shared_library_is_an_environment_failure() {
        let library = classify(
            "chrome: error while loading shared libraries: libnss3.so: cannot open shared object file: No such file or directory\n",
        )
        .unwrap();
        assert_eq!(
            library.missing,
            "the shared library `libnss3.so` isn't installed"
        );
    }

    #[test]
    fn executable_doesnt_exist_needs_browser_type_launch() {
        let output = "Error: Executable doesn't exist at /home/agent/.cache/ms-playwright/firefox-1532/firefox/firefox\n";
        assert_eq!(classify(output), None);
    }

    #[test]
    fn a_real_test_failure_next_to_a_missing_browser_goes_to_repair() {
        let playwright = format!(
            "{WEB_11_OUTPUT}\n  3) [chromium] › tests/board.spec.ts:20:3 › board › adds a card\n    Error: expect(received).toBe(expected)\n"
        );
        assert_eq!(classify(&playwright), None);
        let assertion = format!("{WEB_11_OUTPUT}\nAssertionError: expected 2 to equal 3\n");
        assert_eq!(classify(&assertion), None);
    }

    /// A missing Firefox next to `failure`, in a failed test of `project`.
    fn missing_firefox_next_to(project: &str, failure: &str) -> String {
        format!(
            "Running 2 tests using 1 worker\n\n  1) [firefox] › tests/board.spec.ts:12:3 › shows columns\n\n    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/firefox-1532/firefox/firefox\n\n  2) [{project}] › tests/board.spec.ts:20:3 › adds a card\n\n    {failure}\n\n  2 failed\n"
        )
    }

    #[test]
    fn a_missing_browser_next_to_any_other_failure_goes_to_repair() {
        let outputs = [
            missing_firefox_next_to("chromium", "Test timeout of 30000ms exceeded."),
            missing_firefox_next_to(
                "firefox",
                "Error: Process from config.webServer was not able to start. Exit code: 1",
            ),
            missing_firefox_next_to(
                "firefox",
                "src/board.ts(4,7): error TS2322: Type 'string' is not assignable to type 'number'.",
            ),
            missing_firefox_next_to("firefox", "expect(received).toBe(expected)"),
            missing_firefox_next_to("firefox", "E       assert 1 == 2"),
        ];
        for output in outputs {
            assert_eq!(classify(&output), None, "{output}");
        }
    }

    #[test]
    fn a_missing_browser_stops_only_when_every_failed_test_is_in_its_project() {
        let firefox_only = "  1) [firefox] › tests/board.spec.ts:12:3 › shows columns\n    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/firefox-1532/firefox/firefox\n  1 failed\n";
        assert_eq!(
            classify(firefox_only).unwrap().missing,
            "Firefox isn't installed"
        );
        // A chromium test failed too, with nothing but the launch failure shown.
        let chromium =
            format!("{firefox_only}  2) [chromium] › tests/board.spec.ts:20:3 › adds a card\n");
        assert_eq!(classify(&chromium), None);
        // No failed-test header: not a Playwright report the rule can check.
        let headerless = "    Error: browserType.launch: Executable doesn't exist at /home/agent/.cache/ms-playwright/firefox-1532/firefox/firefox\n";
        assert_eq!(classify(headerless), None);
    }

    #[test]
    fn a_shared_library_in_the_workspace_goes_to_repair() {
        for output in [
            "./target/debug/app: error while loading shared libraries: libnss3.so: cannot open shared object file: No such file or directory\n",
            "/home/agent/repo/target/release/app: error while loading shared libraries: libnss3.so: cannot open shared object file: No such file or directory\n",
            "node: error while loading shared libraries: ./build/libaddon.so: cannot open shared object file: No such file or directory\n",
        ] {
            assert_eq!(classify(output), None, "{output}");
        }
    }

    #[test]
    fn mixed_playwright_and_other_checks_go_to_repair() {
        for failure in [
            "--- FAIL: TestParser (0.00s)\nFAIL\nFAIL  fixture/parser 0.1s",
            "fail",
            "Diff in /home/agent/repo/src/lib.rs:3:",
            "[warn] Code style issues found in the above file. Run Prettier with --write to fix.",
        ] {
            assert_eq!(
                classify(&format!("{WEB_11_OUTPUT}\n{failure}")),
                None,
                "{failure}"
            );
        }
    }

    #[test]
    fn similar_or_identical_project_names_do_not_borrow_another_tests_launch_error() {
        for project in ["chromium-vs-firefox", "firefox", "desktop-firefox"] {
            let output = missing_firefox_next_to(project, "unclassified failure detail");
            assert_eq!(classify(&output), None, "{project}");
        }
        let unnamed = format!(
            "{WEB_11_OUTPUT}\n  3) tests/board.spec.ts:20:3 › adds a card\n    unclassified failure detail"
        );
        assert_eq!(classify(&unnamed), None);
        let custom = WEB_11_OUTPUT.replace("[firefox]", "[desktop-custom]");
        assert_eq!(
            classify(&custom).unwrap().missing,
            "Firefox and WebKit aren't installed"
        );
    }

    #[test]
    fn loader_paths_are_relative_to_the_checkout_not_name_or_build_directory() {
        let diagnostic = |path| {
            format!(
                "node: error while loading shared libraries: {path}: cannot open shared object file: No such file or directory"
            )
        };
        for path in [
            "/home/agent/repo/build/libaddon.so",
            "/home/agent/repo/src/../build/libaddon.so",
            "./build/libaddon.so",
        ] {
            assert!(classify(&diagnostic(path)).is_none(), "{path}");
        }
        for path in [
            "/home/agent/repo-copy/build/libaddon.so",
            "/home/agent/repo/../target/libaddon.so",
            "../target/libaddon.so",
        ] {
            assert!(classify(&diagnostic(path)).is_some(), "{path}");
        }
    }

    #[test]
    fn missing_commands_and_toolchains_go_to_repair_with_a_hint() {
        let outputs = [
            ("sh: 1: vitest: not found\n", "`vitest`"),
            ("bash: line 1: pnpm: command not found\n", "`pnpm`"),
            (
                "scripts/check.sh: line 4: jqq: command not found\n",
                "`jqq`",
            ),
            (
                "error: toolchain '1.94-x86_64-unknown-linux-gnu' is not installed\n",
                "`1.94-x86_64-unknown-linux-gnu`",
            ),
            (
                "error: toolchain 'nightly-2099-01-01' is not installed\n",
                "`nightly-2099-01-01`",
            ),
        ];
        for (output, name) in outputs {
            assert_eq!(classify(output), None, "{output}");
            let hint = repair_hint(output).expect("hint");
            assert!(hint.contains(name), "{hint}");
            assert!(hint.contains("RUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED"));
        }
    }

    #[test]
    fn command_not_found_noise_next_to_an_assertion_failure_goes_to_repair() {
        let output = "npm warn: git: command not found\ntest parser::rejects_empty ... FAILED\nthread 'parser::rejects_empty' panicked at src/parser.rs:12:5:\nassertion `left == right` failed\n";
        assert_eq!(classify(output), None);
    }

    #[test]
    fn dash_not_found_needs_a_shell_name() {
        assert!(repair_hint("sh: 1: vitest: not found\n").is_some());
        assert!(repair_hint("dash: 3: tsc: not found\n").is_some());
        assert_eq!(repair_hint("node: 1: module: not found\n"), None);
        assert_eq!(repair_hint("sh: x: vitest: not found\n"), None);
    }

    #[test]
    fn ordinary_test_failures_are_not_environment_failures() {
        let failures = [
            "test parser::rejects_empty ... FAILED\nassertion `left == right` failed\n  left: 1\n right: 2\n",
            "  ✘  1 [chromium] › tests/board.spec.ts:12:3 › board › shows columns\n    Error: expect(received).toBe(expected)\n",
            "test shell::reports_command_not_found ... FAILED\nexpected error message containing \"command not found\"\n",
            "error[E0425]: cannot find value `x` in this scope\n",
        ];
        for output in failures {
            assert_eq!(classify(output), None, "{output}");
            assert_eq!(repair_hint(output), None, "{output}");
        }
    }
}
