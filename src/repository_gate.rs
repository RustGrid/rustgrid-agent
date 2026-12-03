//! The repository's own full local gate, run as the last quality gate before the
//! worker publishes, so a branch the repository's CI would reject is not published.

use std::path::Path;

use crate::manifest::QualityGatePolicy;

pub(crate) const REPOSITORY_GATE_ID: &str = "repository_gate";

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

/// Why the repository gate could not run in this sandbox, when its failure
/// is about the environment rather than the change: a missing tool (`cargo
/// sqlx` and the like, which the repository's CI installs) or an unreachable
/// service such as Postgres. Such a failure is reported, but does not block
/// the run: the agent cannot fix the sandbox. Every other failure blocks.
pub(crate) fn unavailable_reason(output: &str) -> Option<String> {
    // Tools such as cargo colour their `error:` prefix, which would hide it.
    let output = crate::optimization::strip_ansi(output);
    for line in output.lines() {
        let line = line.trim();
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("error: no such command: ") {
            let tool = rest.trim_matches(|c: char| c == '`' || c == '\'' || c.is_whitespace());
            return Some(format!("the sandbox has no `cargo {tool}`"));
        }
        if lower.ends_with("command not found") || lower.contains(": not found") {
            return Some(format!(
                "a command the gate needs is missing: {}",
                bounded_line(line)
            ));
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
            unavailable_reason(
                "==> SQLx metadata\nerror: no such command: `sqlx`\nstep failed: SQLx metadata"
            )
            .as_deref(),
            Some("the sandbox has no `cargo sqlx`")
        );
        assert!(
            unavailable_reason("sh: cargo-nextest: command not found")
                .unwrap()
                .starts_with("a command the gate needs is missing")
        );
        assert!(unavailable_reason(
            "error: error communicating with database: Connection refused (os error 61) postgres://localhost:5432"
        )
        .unwrap()
        .starts_with("the sandbox has no database"));
        // Real failures still block.
        assert_eq!(
            unavailable_reason("test port_size ... FAILED\n101 methods (max 95)"),
            None
        );
        assert_eq!(
            unavailable_reason("error[E0425]: cannot find value `x` in this scope"),
            None
        );
        assert_eq!(unavailable_reason("Diff in src/lib.rs at line 3"), None);
    }

    #[test]
    fn coloured_gate_output_is_recognized() {
        // cargo colours its `error` prefix when colour is forced (AGENT-36).
        assert_eq!(
            unavailable_reason(
                "==> SQLx metadata\n\u{1b}[1m\u{1b}[91merror\u{1b}[0m: no such command: `sqlx`\nstep failed: SQLx metadata"
            )
            .as_deref(),
            Some("the sandbox has no `cargo sqlx`")
        );
        assert_eq!(
            unavailable_reason("\u{1b}[31msh: cargo-nextest: command not found\u{1b}[0m")
                .as_deref(),
            Some("a command the gate needs is missing: sh: cargo-nextest: command not found")
        );
        assert_eq!(
            skipped_parts(
                "\u{1b}[33mSKIPPED\u{1b}[0m: integration tests (Postgres is not available)\n"
            ),
            vec!["SKIPPED: integration tests (Postgres is not available)"]
        );
        assert_eq!(
            unavailable_reason(
                "\u{1b}[1m\u{1b}[91merror[E0425]\u{1b}[0m: cannot find value `x` in this scope"
            ),
            None
        );
    }
}
