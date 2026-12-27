//! The repository's own full local gate, run as the last quality gate before the
//! worker publishes, so a branch the repository's CI would reject is not published.

use std::path::Path;

use crate::manifest::QualityGatePolicy;

pub(crate) const REPOSITORY_GATE_ID: &str = "repository_gate";
/// The `not_run` check for the parts of the repository gate that did not run.
pub(crate) const PARTIAL_GATE_ID: &str = "repository_gate_partial";

/// Used when the execution policy has no gate to take a timeout from.
const DEFAULT_TIMEOUT_SECONDS: u64 = 1_800;

/// `cargo xtask ci-gate` runs the backend's tests, coverage and ratchets,
/// which take 20–30 minutes, so it gets its own timeout.
pub(crate) const CI_GATE_COMMAND: &str = "cargo xtask ci-gate";
const CI_GATE_TIMEOUT_SECONDS: u64 = 2_700;

/// Most skipped parts the pull request description lists.
const MAX_SKIPPED_PARTS: usize = 10;

/// The repository's full local gate as a required quality gate, unless the
/// execution policy already runs it. The repository declares one through a
/// documented entry point: a `verify` package script or a `cargo xtask ci-gate`
/// task. Its timeout never exceeds the run's own, `run_timeout_seconds`.
pub(crate) fn repository_gate(
    root: &Path,
    configured: &[QualityGatePolicy],
    run_timeout_seconds: u64,
) -> Option<QualityGatePolicy> {
    let command = declared_command(root)?;
    if configured
        .iter()
        .any(|gate| gate.command.contains(&command))
    {
        return None;
    }
    let timeout_seconds = configured
        .iter()
        .map(|gate| gate.timeout_seconds)
        .max()
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS);
    let timeout_seconds = if command == CI_GATE_COMMAND {
        timeout_seconds.max(CI_GATE_TIMEOUT_SECONDS)
    } else {
        timeout_seconds
    }
    .min(run_timeout_seconds);
    Some(QualityGatePolicy {
        id: REPOSITORY_GATE_ID.to_owned(),
        command,
        timeout_seconds,
        required: true,
    })
}

/// The approved list is already the complete policy selected by a person.
/// Only legacy manifests may use implicit repository gate discovery.
pub(crate) fn for_policy(
    root: &Path,
    policy: &crate::manifest::ExecutionPolicy,
) -> Option<QualityGatePolicy> {
    if policy.quality_gate_policy.is_some() {
        return None;
    }
    repository_gate(root, &policy.quality_gates, policy.timeout_seconds)
}

fn declared_command(root: &Path) -> Option<String> {
    if let Some(manager) = verify_script_manager(root) {
        return Some(format!("{manager} run verify"));
    }
    declares_xtask_ci_gate(root).then(|| CI_GATE_COMMAND.to_owned())
}

/// The package manager to run a `verify` script with, if `package.json` has one.
fn verify_script_manager(root: &Path) -> Option<&'static str> {
    let manifest = std::fs::read_to_string(root.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    manifest.get("scripts")?.get("verify")?.as_str()?;
    Some(if root.join("pnpm-lock.yaml").is_file() {
        "pnpm"
    } else if root.join("yarn.lock").is_file() {
        "yarn"
    } else {
        "npm"
    })
}

/// Whether the repository has an `xtask` alias and an xtask that handles `ci-gate`.
fn declares_xtask_ci_gate(root: &Path) -> bool {
    let has_alias = ["config.toml", "config"].iter().any(|name| {
        std::fs::read_to_string(root.join(".cargo").join(name)).is_ok_and(|config| {
            config
                .lines()
                .any(|line| line.trim_start().starts_with("xtask"))
        })
    });
    has_alias && mentions_ci_gate(&root.join("xtask").join("src"), 3)
}

fn mentions_ci_gate(directory: &Path, depth: u32) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => depth > 0 && mentions_ci_gate(&path, depth - 1),
            Ok(kind) if kind.is_file() => {
                path.extension().is_some_and(|extension| extension == "rs")
                    && std::fs::read_to_string(&path)
                        .is_ok_and(|source| source.contains("\"ci-gate\""))
            }
            _ => false,
        }
    })
}

/// Lines of the repository gate's output that report a part it skipped because
/// the sandbox lacks a service, such as Postgres for integration tests.
pub(crate) fn skipped_parts(output: &str) -> Vec<String> {
    const SERVICES: [&str; 8] = [
        "postgres",
        "database_url",
        "database",
        "docker",
        "redis",
        "testcontainers",
        "service",
        "not available",
    ];
    let mut parts = Vec::new();
    let output = crate::optimization::strip_ansi(output);
    for line in output.lines() {
        let line = line.trim();
        let lower = line.to_ascii_lowercase();
        if !(lower.contains("skip") && SERVICES.iter().any(|service| lower.contains(service))) {
            continue;
        }
        let part = bounded_line(line);
        if !parts.contains(&part) {
            parts.push(part);
        }
        if parts.len() == MAX_SKIPPED_PARTS {
            break;
        }
    }
    parts
}

/// What the worker itself provided for the gate, so a failure involving it
/// is the change's, not the sandbox's.
#[derive(Debug, Default)]
pub(crate) struct Provisioned<'a> {
    /// The worker started (and migrated) the gate's Postgres.
    pub database: bool,
    /// Tools the worker installed, by package name (`cargo-nextest`, `sqlx-cli`).
    pub tools: &'a [&'a str],
}

impl Provisioned<'_> {
    /// Whether `tool`, as a cargo subcommand (`nextest`) or a binary
    /// (`cargo-nextest`), is one the worker installed.
    fn installed(&self, tool: &str) -> bool {
        let tool = tool.strip_prefix("cargo-").unwrap_or(tool);
        self.tools.iter().any(|installed| {
            let installed = installed.strip_prefix("cargo-").unwrap_or(installed);
            installed == tool || installed.strip_suffix("-cli") == Some(tool)
        })
    }
}

/// Lines that report a failure of the change itself.
fn reports_real_failure(lower: &str) -> bool {
    lower.contains("test result: failed")
        || lower.ends_with("... failed")
        || lower.starts_with("fail ")
        || lower.starts_with("error[e")
        || lower.contains("panicked at")
}

/// Why the repository gate could not run in this sandbox, when its failure
/// is about the environment rather than the change: a missing tool (`cargo
/// sqlx` and the like, which the repository's CI installs) or an unreachable
/// service such as Postgres. Such a failure is reported, but does not block
/// the run: the agent cannot fix the sandbox. Every other failure blocks,
/// including one involving a tool or database the worker `provisioned`, and
/// output that also reports a real failure elsewhere.
pub(crate) fn unavailable_reason(output: &str, provisioned: &Provisioned<'_>) -> Option<String> {
    // Tools such as cargo colour their `error:` prefix, which would hide it.
    let output = crate::optimization::strip_ansi(output);
    if output
        .lines()
        .any(|line| reports_real_failure(&line.trim().to_ascii_lowercase()))
    {
        return None;
    }
    for line in output.lines() {
        let line = line.trim();
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("error: no such command: ") {
            let tool = rest.trim_matches(|c: char| c == '`' || c == '\'' || c.is_whitespace());
            if provisioned.installed(tool) {
                continue;
            }
            return Some(format!("the sandbox has no `cargo {tool}`"));
        }
        if lower.ends_with("command not found") || lower.contains(": not found") {
            let mentions_installed = lower
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .any(|word| !word.is_empty() && provisioned.installed(word));
            if mentions_installed {
                continue;
            }
            return Some(format!(
                "a command the gate needs is missing: {}",
                bounded_line(line)
            ));
        }
        if provisioned.database {
            continue;
        }
        let database =
            lower.contains("postgres") || lower.contains("database_url") || lower.contains("5432");
        let unreachable = lower.contains("connection refused")
            || lower.contains("could not connect")
            || lower.contains("is not set")
            || lower.contains("no such host");
        if database && unreachable {
            return Some(format!(
                "the sandbox has no database: {}",
                bounded_line(line)
            ));
        }
    }
    None
}

/// Lines that report something failed, whatever failed.
fn reports_failure(lower: &str) -> bool {
    lower.starts_with("error")
        || lower.contains("error:")
        || (lower.contains("failed") && !lower.contains("test result: ok"))
        || lower.contains("not found")
        || lower.contains("no such command")
}

/// Whether `lower` names `tool` as a binary (`cargo-machete`) or a cargo
/// subcommand (`machete`).
fn mentions_tool(lower: &str, tool: &str) -> bool {
    let bare = tool.strip_prefix("cargo-").unwrap_or(tool);
    lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .any(|word| word == tool || word == bare)
}

/// Why the repository gate failed only because of a tool the worker could
/// not prepare, given each such tool's package name and the reason. Every
/// line that reports a failure must name one of those tools, and none may
/// report a failure of the change itself. The agent cannot fix that, so the
/// run is not sent to repair; CI, where the tool is available, still runs
/// the check.
pub(crate) fn unprepared_tool_failure(
    output: &str,
    unprepared: &[(&str, String)],
) -> Option<String> {
    if unprepared.is_empty() {
        return None;
    }
    let output = crate::optimization::strip_ansi(output);
    let mut blamed: Vec<&(&str, String)> = Vec::new();
    for line in output.lines() {
        let lower = line.trim().to_ascii_lowercase();
        if reports_real_failure(&lower) {
            return None;
        }
        if !reports_failure(&lower) {
            continue;
        }
        let tool = unprepared
            .iter()
            .find(|(tool, _)| mentions_tool(&lower, tool))?;
        if !blamed.iter().any(|(name, _)| name == &tool.0) {
            blamed.push(tool);
        }
    }
    (!blamed.is_empty()).then(|| {
        blamed
            .iter()
            .map(|(tool, reason)| {
                format!("the check that needs {tool} was skipped because {tool} could not be prepared ({reason}); CI still runs it")
            })
            .collect::<Vec<_>>()
            .join("; ")
    })
}

fn bounded_line(line: &str) -> String {
    const MAX: usize = 200;
    if line.len() <= MAX {
        return line.to_owned();
    }
    let mut end = MAX;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

/// The pull request note listing the repository gate's skipped parts.
pub(crate) fn skipped_note(command: &str, parts: &[String]) -> Option<String> {
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "The repository gate `{command}` skipped parts the sandbox cannot provide: {}.",
        parts.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unavailable(output: &str) -> Option<String> {
        unavailable_reason(output, &Provisioned::default())
    }

    fn gate(command: &str, timeout_seconds: u64) -> QualityGatePolicy {
        QualityGatePolicy {
            id: "gate-1".into(),
            command: command.into(),
            timeout_seconds,
            required: true,
        }
    }

    #[test]
    fn a_verify_script_becomes_the_last_required_gate() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("package.json"),
            r#"{"scripts":{"test":"jest","verify":"npm test && npm run lint"}}"#,
        )
        .unwrap();

        let gate = repository_gate(directory.path(), &[gate("npm test", 900)], 7_200).unwrap();
        assert_eq!(gate.id, REPOSITORY_GATE_ID);
        assert_eq!(gate.command, "npm run verify");
        assert_eq!(gate.timeout_seconds, 900);
        assert!(gate.required);

        std::fs::write(directory.path().join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(
            repository_gate(directory.path(), &[], 7_200)
                .unwrap()
                .command,
            "pnpm run verify"
        );
    }

    #[test]
    fn approved_policy_never_appends_an_implicit_gate_for_any_toolchain() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("package.json"),
            r#"{"scripts":{"verify":"false"}}"#,
        )
        .unwrap();
        for (command, tooling) in [
            ("cargo test", "rust"),
            ("npm test", "node"),
            ("python -m pytest", "python"),
            ("go test ./...", "go"),
        ] {
            let mut document = serde_json::json!({"policy_version":1,
                "codex":{"command":["codex","exec","--json"],"environment_allowlist":["PATH"]},
                "sandbox":{"mode":"workspace_write","network_access":true,"writable_roots":["."],"approval_policy":"never"},
                "quality_gates":[{"id":"approved-gate","command":command,"timeout_seconds":900,"required":true}], "timeout_seconds":5400});
            let legacy: crate::manifest::ExecutionPolicy =
                serde_json::from_value(document.clone()).unwrap();
            assert!(for_policy(directory.path(), &legacy).is_some());
            document["quality_gate_policy"] = serde_json::json!({"source":"approved", "version":3, "policy_sha256":"a".repeat(64), "repository_id":1,"tooling":[tooling]});
            let approved: crate::manifest::ExecutionPolicy =
                serde_json::from_value(document).unwrap();
            assert!(for_policy(directory.path(), &approved).is_none());
            assert_eq!(approved.quality_gates[0].command, command);
        }
    }

    #[test]
    fn an_xtask_ci_gate_is_detected() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join(".cargo")).unwrap();
        std::fs::write(
            directory.path().join(".cargo/config.toml"),
            "[alias]\nxtask = \"run --package xtask --\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(directory.path().join("xtask/src")).unwrap();
        std::fs::write(
            directory.path().join("xtask/src/main.rs"),
            "fn main() { match arg.as_str() { \"ci-gate\" => ci_gate(), _ => {} } }",
        )
        .unwrap();

        let gate = repository_gate(directory.path(), &[gate("cargo test", 900)], 7_200).unwrap();
        assert_eq!(gate.command, "cargo xtask ci-gate");
        // Its own timeout, within the run's.
        assert_eq!(gate.timeout_seconds, 2_700);
        assert_eq!(
            repository_gate(directory.path(), &[], 1_200)
                .unwrap()
                .timeout_seconds,
            1_200
        );
    }

    #[test]
    fn no_declared_gate_or_an_already_configured_one_adds_nothing() {
        let directory = tempfile::tempdir().unwrap();
        assert!(repository_gate(directory.path(), &[], 7_200).is_none());

        std::fs::write(
            directory.path().join("package.json"),
            r#"{"scripts":{"test":"jest"}}"#,
        )
        .unwrap();
        assert!(repository_gate(directory.path(), &[], 7_200).is_none());

        std::fs::write(
            directory.path().join("package.json"),
            r#"{"scripts":{"verify":"jest"}}"#,
        )
        .unwrap();
        assert!(
            repository_gate(
                directory.path(),
                &[gate("npm ci && npm run verify", 600)],
                7_200
            )
            .is_none()
        );
    }

    #[test]
    fn skipped_service_parts_are_listed_for_the_pull_request() {
        let output = "running 12 tests\nSKIPPED: cross-tenant isolation probe (DATABASE_URL is not set)\ntest port_size ... ok\nskipping integration tests: Postgres is not available\nSKIPPED: cross-tenant isolation probe (DATABASE_URL is not set)\n";
        let parts = skipped_parts(output);
        assert_eq!(
            parts,
            [
                "SKIPPED: cross-tenant isolation probe (DATABASE_URL is not set)",
                "skipping integration tests: Postgres is not available"
            ]
        );
        assert_eq!(
            skipped_note("cargo xtask ci-gate", &parts).unwrap(),
            "The repository gate `cargo xtask ci-gate` skipped parts the sandbox cannot provide: SKIPPED: cross-tenant isolation probe (DATABASE_URL is not set); skipping integration tests: Postgres is not available."
        );
        assert!(skipped_parts("test result: ok. 3 passed\n").is_empty());
        assert!(skipped_note("npm run verify", &[]).is_none());
    }

    #[test]
    fn environmental_failures_are_recognized_and_real_ones_are_not() {
        assert_eq!(
            unavailable(
                "==> SQLx metadata\nerror: no such command: `sqlx`\nstep failed: SQLx metadata"
            )
            .as_deref(),
            Some("the sandbox has no `cargo sqlx`")
        );
        assert!(
            unavailable("sh: cargo-nextest: command not found")
                .unwrap()
                .starts_with("a command the gate needs is missing")
        );
        assert!(unavailable(
            "error: error communicating with database: Connection refused (os error 61) postgres://localhost:5432"
        )
        .unwrap()
        .starts_with("the sandbox has no database"));
        // Real failures still block.
        assert_eq!(
            unavailable("test port_size ... FAILED\n101 methods (max 95)"),
            None
        );
        assert_eq!(
            unavailable("error[E0425]: cannot find value `x` in this scope"),
            None
        );
        assert_eq!(unavailable("Diff in src/lib.rs at line 3"), None);
    }

    #[test]
    fn coloured_gate_output_is_recognized() {
        // cargo colours its `error` prefix when colour is forced (AGENT-36).
        assert_eq!(
            unavailable(
                "==> SQLx metadata\n\u{1b}[1m\u{1b}[91merror\u{1b}[0m: no such command: `sqlx`\nstep failed: SQLx metadata"
            )
            .as_deref(),
            Some("the sandbox has no `cargo sqlx`")
        );
        assert_eq!(
            unavailable("\u{1b}[31msh: cargo-nextest: command not found\u{1b}[0m").as_deref(),
            Some("a command the gate needs is missing: sh: cargo-nextest: command not found")
        );
        assert_eq!(
            skipped_parts(
                "\u{1b}[33mSKIPPED\u{1b}[0m: integration tests (Postgres is not available)\n"
            ),
            vec!["SKIPPED: integration tests (Postgres is not available)"]
        );
        assert_eq!(
            unavailable(
                "\u{1b}[1m\u{1b}[91merror[E0425]\u{1b}[0m: cannot find value `x` in this scope"
            ),
            None
        );
    }

    #[test]
    fn failures_involving_what_the_worker_provisioned_block() {
        let provisioned = Provisioned {
            database: true,
            tools: &["cargo-nextest", "sqlx-cli"],
        };
        for output in [
            "error: error communicating with database: Connection refused (os error 111) postgres://127.0.0.1:49153",
            "\u{1b}[31merror\u{1b}[0m: could not connect to postgres: connection refused",
            "error: no such command: `sqlx`",
            "\u{1b}[1m\u{1b}[91merror\u{1b}[0m: no such command: `nextest`",
            "sh: cargo-nextest: command not found",
        ] {
            assert_eq!(unavailable_reason(output, &provisioned), None, "{output}");
        }
        // A tool the worker did not install is still the sandbox's.
        assert_eq!(
            unavailable_reason("error: no such command: `deny`", &provisioned).as_deref(),
            Some("the sandbox has no `cargo deny`")
        );
    }

    #[test]
    fn a_failure_only_of_an_unprepared_tool_is_not_the_changes() {
        let unprepared = [(
            "cargo-machete",
            "no aarch64 checksum pinned for cargo-machete".to_owned(),
        )];
        let output = "test result: ok. 2436 passed; 0 failed; 0 ignored\n\
                      advisories ok, bans ok, licenses ok, sources ok\n\
                      error: no such command: `machete`\n\
                      ci-gate: step `cargo machete` failed";
        let reason = unprepared_tool_failure(output, &unprepared).unwrap();
        assert!(
            reason.contains("cargo-machete could not be prepared"),
            "{reason}"
        );
        assert!(reason.contains("no aarch64 checksum pinned"), "{reason}");
        assert!(reason.contains("CI still runs it"), "{reason}");
        // Nothing was unprepared, or another step failed too: the change's.
        assert_eq!(unprepared_tool_failure(output, &[]), None);
        for other in [
            "error: no such command: `machete`\nerror: could not compile `api`",
            "error: no such command: `machete`\ntest api::creates ... FAILED",
            "sh: cargo-machete: command not found\nthread 'x' panicked at src/lib.rs:3:5",
            "ci-gate: step `cargo clippy` failed",
        ] {
            assert_eq!(unprepared_tool_failure(other, &unprepared), None, "{other}");
        }
    }

    #[test]
    fn a_missing_service_does_not_hide_a_real_failure() {
        assert_eq!(
            unavailable(
                "test api::creates_ticket ... FAILED\nskipping: postgres connection refused\ntest result: FAILED. 1 passed; 1 failed"
            ),
            None
        );
        assert_eq!(
            unavailable(
                "thread 'x' panicked at src/lib.rs:3:5\nsh: cargo-machete: command not found"
            ),
            None
        );
    }
}
