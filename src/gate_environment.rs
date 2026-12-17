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

use std::collections::BTreeSet;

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

/// What the failed gate's output says the machine lacks, if a line of it is
/// one of the reports Playwright or the dynamic loader writes when it cannot
/// find what it needs, and nothing in it is a real test failure. Only whole,
/// tool-specific lines count, so test names and assertion messages that
/// mention the same words are not taken for a missing environment.
pub(crate) fn classify(output: &str) -> Option<MissingEnvironment> {
    if has_test_failure(output) {
        return None;
    }
    missing_playwright_browsers(output).or_else(|| missing_shared_library(output))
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

/// Whether the output also reports a real test failure, such as a
/// Playwright `expect` failure or an assertion failure: then the code needs
/// a repair whatever else is missing.
fn has_test_failure(output: &str) -> bool {
    output.lines().any(|line| {
        let line = line.trim();
        line.contains("Error: expect(")
            || line.contains("AssertionError")
            || line.contains("assertion failed")
            || line.contains("assertion `")
            || line.contains("panicked at")
    })
}

/// Playwright, when a browser it launches is not installed:
/// `browserType.launch: Executable doesn't exist at
/// /root/.cache/ms-playwright/firefox-1532/firefox/firefox`.
fn missing_playwright_browsers(output: &str) -> Option<MissingEnvironment> {
    let browsers = output
        .lines()
        .filter_map(|line| {
            let (_, path) = line.split_once("Executable doesn't exist at ")?;
            if !line.contains("browserType.launch") {
                return None;
            }
            let (_, rest) = path.split_once("ms-playwright/")?;
            let directory = rest.split('/').next()?;
            PLAYWRIGHT_BROWSERS
                .iter()
                .find(|(prefix, _)| directory.starts_with(prefix))
        })
        .collect::<BTreeSet<_>>();
    if browsers.is_empty() {
        return None;
    }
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
fn missing_shared_library(output: &str) -> Option<MissingEnvironment> {
    output.lines().find_map(|line| {
        let (_, rest) = line.split_once(": error while loading shared libraries: ")?;
        let (library, _) = rest.split_once(": cannot open shared object file")?;
        let library = library.trim();
        (!library.is_empty() && !library.contains(char::is_whitespace)).then(|| {
            MissingEnvironment {
                signature: "error while loading shared libraries".to_owned(),
                missing: format!("the shared library `{library}` isn't installed"),
                remedy: format!(
                    "install the system package that provides `{library}` on the machine that runs the gate"
                ),
            }
        })
    })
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
