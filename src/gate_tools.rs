//! Tools and services the backend's own gate (`cargo xtask ci-gate`) needs,
//! provisioned in the sandbox the way the repository's CI provisions them.
//!
//! The pinned versions and SHA-256s come from the repository's CI workflow
//! (`CARGO_*_VERSION` and `CARGO_*_SHA256`), never from the worker. Each
//! download is refused unless its checksum matches, and installed tools are
//! cached per version and checksum, like the Playwright browsers. When the
//! workflow runs a Postgres service, a disposable container of the same image
//! is started and migrated before the gate runs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The workflow the pins are read from.
pub(crate) const WORKFLOW: &str = ".github/workflows/ci-quality-gate.yml";
/// Host-run executors cache tools here; sandboxes use their own home directory.
pub(crate) const CACHE_ENV: &str = "RUSTGRID_GATE_TOOLS_CACHE";
/// Exit code of an install script whose download did not match its checksum.
pub(crate) const CHECKSUM_MISMATCH_EXIT: i32 = 86;
/// The gate runs the whole workspace twice (tests and coverage), so it needs
/// room for two build trees on top of the checkout.
pub(crate) const MIN_WORKSPACE_BYTES: u64 = 20 * 1024 * 1024 * 1024;
pub(crate) const POSTGRES_CONTAINER: &str = "rustgrid-gate-postgres";
const POSTGRES_PORT: u16 = 5432;

/// A prebuilt tool the CI workflow pins by version and SHA-256.
struct PrebuiltTool {
    name: &'static str,
    /// Prefix of the workflow's `<PREFIX>_VERSION`, `_SHA256` and optional `_URL`.
    key: &'static str,
    /// Release archive; `{version}` and `{target}` are filled in.
    url: &'static str,
    musl: bool,
}

const PREBUILT_TOOLS: [PrebuiltTool; 4] = [
    PrebuiltTool {
        name: "cargo-nextest",
        key: "CARGO_NEXTEST",
        url: "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-{version}/cargo-nextest-{version}-{target}.tar.gz",
        musl: false,
    },
    PrebuiltTool {
        name: "cargo-llvm-cov",
        key: "CARGO_LLVM_COV",
        url: "https://github.com/taiki-e/cargo-llvm-cov/releases/download/v{version}/cargo-llvm-cov-{target}.tar.gz",
        musl: false,
    },
    PrebuiltTool {
        name: "cargo-deny",
        key: "CARGO_DENY",
        url: "https://github.com/EmbarkStudios/cargo-deny/releases/download/{version}/cargo-deny-{version}-{target}.tar.gz",
        musl: true,
    },
    PrebuiltTool {
        name: "cargo-machete",
        key: "CARGO_MACHETE",
        url: "https://github.com/bnjbvr/cargo-machete/releases/download/v{version}/cargo-machete-v{version}-{target}.tar.gz",
        musl: true,
    },
];

/// One tool to install, or why it cannot be.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ToolInstall {
    pub name: &'static str,
    pub version: Option<String>,
    /// The install script, or the reason the workflow's pin is unusable.
    pub script: Result<String, String>,
}

/// The disposable Postgres the gate's tests use.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PostgresPlan {
    pub image: String,
    user: String,
    password: String,
    database: String,
}

impl PostgresPlan {
    pub(crate) fn url(&self) -> String {
        format!(
            "postgres://{}:{}@127.0.0.1:{POSTGRES_PORT}/{}",
            self.user, self.password, self.database
        )
    }

    /// `TEST_DATABASE_URL`, `DATABASE_URL` and `TEST_DB_PER_PROCESS=1`, as CI sets them.
    pub(crate) fn environment(&self) -> Vec<(String, String)> {
        let url = self.url();
        vec![
            ("TEST_DATABASE_URL".to_owned(), url.clone()),
            ("DATABASE_URL".to_owned(), url),
            ("TEST_DB_PER_PROCESS".to_owned(), "1".to_owned()),
        ]
    }

    /// Starts a fresh container and waits until it accepts connections.
    pub(crate) fn start_command(&self) -> String {
        let Self {
            image,
            user,
            password,
            database,
        } = self;
        format!(
            "set -eu\n\
             docker rm -f {POSTGRES_CONTAINER} >/dev/null 2>&1 || true\n\
             docker run -d --name {POSTGRES_CONTAINER} -e POSTGRES_USER={user} -e POSTGRES_PASSWORD={password} -e POSTGRES_DB={database} -p 127.0.0.1:{POSTGRES_PORT}:5432 {image} >/dev/null\n\
             for _ in $(seq 1 60); do\n\
             \x20 if docker exec {POSTGRES_CONTAINER} pg_isready -h 127.0.0.1 -U {user} -d {database} >/dev/null 2>&1; then exit 0; fi\n\
             \x20 sleep 1\n\
             done\n\
             echo 'Postgres did not accept connections within 60 seconds' >&2\n\
             exit 1\n"
        )
    }

    pub(crate) fn stop_command() -> String {
        format!("docker rm -f {POSTGRES_CONTAINER} >/dev/null 2>&1 || true")
    }
}

/// Everything the gate needs, read from the repository's CI workflow.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GatePlan {
    pub tools: Vec<ToolInstall>,
    /// `None` when CI runs no Postgres service; `Err` when its pin is unusable.
    pub postgres: Option<Result<PostgresPlan, String>>,
    /// Whether migrations exist to run before the gate.
    pub migrations: bool,
}

impl GatePlan {
    /// The plan for a repository whose gate is `cargo xtask ci-gate`, or `None`
    /// when it has no CI workflow to read pins from.
    pub(crate) fn read(root: &Path) -> Option<Self> {
        let workflow = std::fs::read_to_string(root.join(WORKFLOW)).ok()?;
        Some(Self::parse(&workflow, root.join("migrations").is_dir()))
    }

    pub(crate) fn parse(workflow: &str, migrations: bool) -> Self {
        let values = workflow_values(workflow);
        let mut tools = PREBUILT_TOOLS
            .iter()
            .map(|tool| prebuilt_install(tool, &values))
            .collect::<Vec<_>>();
        tools.push(sqlx_install(workflow, &values));
        Self {
            tools,
            postgres: postgres_image(workflow).map(|image| postgres_plan(image, &values)),
            migrations,
        }
    }
}

/// `KEY: value` pairs anywhere in the workflow; the first occurrence wins.
fn workflow_values(workflow: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for line in workflow.lines() {
        let line = line.trim().trim_start_matches("- ");
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            continue;
        }
        let value = value.split(" #").next().unwrap_or_default().trim();
        let value = value.trim_matches(|c| c == '"' || c == '\'');
        values
            .entry(key.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    values
}

fn prebuilt_install(tool: &PrebuiltTool, values: &HashMap<String, String>) -> ToolInstall {
    let version = values.get(&format!("{}_VERSION", tool.key)).cloned();
    let sha256 = values.get(&format!("{}_SHA256", tool.key));
    let script = match (&version, sha256) {
        (None, _) | (_, None) => Err(format!(
            "{WORKFLOW} does not pin {}_VERSION and {}_SHA256",
            tool.key, tool.key
        )),
        (Some(version), _) if !is_safe_version(version) => {
            Err(format!("{WORKFLOW} pins an unusable {}_VERSION", tool.key))
        }
        (_, Some(sha256)) if !is_sha256(sha256) => {
            Err(format!("{WORKFLOW} pins an unusable {}_SHA256", tool.key))
        }
        (Some(version), Some(sha256)) => {
            let url = match values.get(&format!("{}_URL", tool.key)) {
                Some(url) if url.starts_with("https://") && is_safe_url(url) => url.clone(),
                Some(_) => {
                    return ToolInstall {
                        name: tool.name,
                        version: Some(version.clone()),
                        script: Err(format!("{WORKFLOW} pins an unusable {}_URL", tool.key)),
                    };
                }
                None => tool.url.to_owned(),
            };
            Ok(prebuilt_script(
                tool.name,
                version,
                &sha256.to_ascii_lowercase(),
                &url,
                tool.musl,
            ))
        }
    };
    ToolInstall {
        name: tool.name,
        version,
        script,
    }
}

fn cache_line(name: &str, key: &str) -> String {
    format!(
        "cache=\"${{{CACHE_ENV}:-$HOME/.cache/rustgrid-gate-tools}}/{name}/{key}\"\n\
         bin=\"${{CARGO_HOME:-$HOME/.cargo}}/bin\"\n\
         mkdir -p \"$bin\"\n"
    )
}

/// Downloads, verifies and caches one release archive, then puts its binary on
/// Cargo's `bin` path. A checksum mismatch exits with [`CHECKSUM_MISMATCH_EXIT`].
fn prebuilt_script(name: &str, version: &str, sha256: &str, url: &str, musl: bool) -> String {
    let libc = if musl { "musl" } else { "gnu" };
    let url = url
        .replace("{version}", version)
        .replace("{target}", "${target}");
    format!(
        "set -eu\n\
         {cache}\
         if [ ! -x \"$cache/{name}\" ]; then\n\
         \x20 target=\"$(uname -m)-unknown-linux-{libc}\"\n\
         \x20 tmp=\"$(mktemp -d)\"\n\
         \x20 trap 'rm -rf \"$tmp\"' EXIT\n\
         \x20 curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o \"$tmp/archive\" \"{url}\"\n\
         \x20 actual=\"$( (sha256sum \"$tmp/archive\" 2>/dev/null || shasum -a 256 \"$tmp/archive\") | cut -d ' ' -f 1)\"\n\
         \x20 if [ \"$actual\" != \"{sha256}\" ]; then\n\
         \x20   echo \"{name} {version}: SHA-256 $actual does not match {sha256} from {WORKFLOW}\" >&2\n\
         \x20   exit {CHECKSUM_MISMATCH_EXIT}\n\
         \x20 fi\n\
         \x20 mkdir -p \"$tmp/x\"\n\
         \x20 tar -xzf \"$tmp/archive\" -C \"$tmp/x\"\n\
         \x20 found=\"$(find \"$tmp/x\" -type f -name {name} | head -n 1)\"\n\
         \x20 [ -n \"$found\" ] || {{ echo \"{name} is missing from its release archive\" >&2; exit 1; }}\n\
         \x20 mkdir -p \"$(dirname \"$cache\")\"\n\
         \x20 mkdir -p \"$tmp/cache\" && cp \"$found\" \"$tmp/cache/{name}\" && chmod 755 \"$tmp/cache/{name}\"\n\
         \x20 mv \"$tmp/cache\" \"$cache\" 2>/dev/null || [ -x \"$cache/{name}\" ]\n\
         fi\n\
         cp \"$cache/{name}\" \"$bin/{name}\"\n",
        cache = cache_line(name, &format!("{version}-{}", &sha256[..12])),
    )
}

/// `sqlx-cli` at the version CI installs. CI builds it from crates.io with
/// `cargo install --locked`, so the worker does the same.
fn sqlx_install(workflow: &str, values: &HashMap<String, String>) -> ToolInstall {
    let version = values
        .get("SQLX_CLI_VERSION")
        .cloned()
        .or_else(|| sqlx_version_from_install(workflow, values));
    let script = match &version {
        None => Err(format!(
            "{WORKFLOW} does not say which sqlx-cli version it installs"
        )),
        Some(version) if !is_safe_version(version) => {
            Err(format!("{WORKFLOW} pins an unusable sqlx-cli version"))
        }
        Some(version) => Ok(format!(
            "set -eu\n\
             {cache}\
             if [ ! -x \"$cache/bin/cargo-sqlx\" ]; then\n\
             \x20 cargo install sqlx-cli --locked --version {version} --no-default-features --features rustls,postgres --root \"$cache\"\n\
             fi\n\
             cp \"$cache/bin/sqlx\" \"$cache/bin/cargo-sqlx\" \"$bin/\"\n",
            cache = cache_line("sqlx-cli", version),
        )),
    };
    ToolInstall {
        name: "sqlx-cli",
        version,
        script,
    }
}

/// The version on CI's `cargo install sqlx-cli` line: `sqlx-cli@X`,
/// `--version X`, `--version=X`, or `${{ env.NAME }}` referring to one of those.
fn sqlx_version_from_install(workflow: &str, values: &HashMap<String, String>) -> Option<String> {
    let line = workflow
        .lines()
        .find(|line| line.contains("cargo install") && line.contains("sqlx-cli"))?;
    let raw = if let Some(rest) = line.split("sqlx-cli@").nth(1) {
        rest.split_whitespace().next()?.to_owned()
    } else {
        let rest = line.split("--version").nth(1)?;
        let rest = rest.trim_start_matches('=').trim_start();
        if rest.starts_with("${{") {
            rest.split("}}").next()?.to_owned() + "}}"
        } else {
            rest.split_whitespace().next()?.to_owned()
        }
    };
    let raw = raw.trim_matches(|c| c == '"' || c == '\'');
    match raw
        .strip_prefix("${{")
        .and_then(|inner| inner.strip_suffix("}}"))
    {
        Some(inner) => {
            let name = inner.trim().strip_prefix("env.")?;
            values.get(name).cloned()
        }
        None => Some(raw.to_owned()),
    }
}

fn postgres_image(workflow: &str) -> Option<String> {
    workflow.lines().find_map(|line| {
        let value = line.trim().strip_prefix("image:")?.trim();
        let value = value.trim_matches(|c| c == '"' || c == '\'');
        let name = value.rsplit('/').next().unwrap_or(value);
        (name.starts_with("postgres:") || name.starts_with("postgres@")).then(|| value.to_owned())
    })
}

fn postgres_plan(image: String, values: &HashMap<String, String>) -> Result<PostgresPlan, String> {
    let setting = |name: &str| {
        values
            .get(name)
            .cloned()
            .unwrap_or_else(|| "postgres".to_owned())
    };
    let plan = PostgresPlan {
        image,
        user: setting("POSTGRES_USER"),
        password: setting("POSTGRES_PASSWORD"),
        database: setting("POSTGRES_DB"),
    };
    let image_safe = plan
        .image
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '/' | '@'));
    let settings_safe = [&plan.user, &plan.password, &plan.database]
        .iter()
        .all(|value| {
            !value.is_empty()
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        });
    if image_safe && settings_safe {
        Ok(plan)
    } else {
        Err(format!(
            "{WORKFLOW} configures its Postgres service with values the worker cannot use"
        ))
    }
}

/// A command line that runs `script` with `sh`.
pub(crate) fn shell(script: &str) -> String {
    shlex::try_join(["sh", "-c", script]).expect("scripts contain no NUL bytes")
}

/// Worker-owned tool cache for host-run executors.
pub(crate) fn cache_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".cache").join("gate-tools")
}

fn is_safe_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 64
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn is_safe_url(url: &str) -> bool {
    url.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '.' | '-' | '_' | ':' | '/' | '{' | '}' | '+' | '%')
    })
}

/// The pull request note for parts of the gate's preparation that failed.
pub(crate) fn unprepared_part(part: &str, reason: &str) -> String {
    format!("{part} was not prepared ({reason}), so the parts of the gate that need it did not run")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn workflow() -> String {
        format!(
            "name: CI quality gate\nenv:\n  CARGO_NEXTEST_VERSION: 0.9.92\n  CARGO_NEXTEST_SHA256: {SHA}\n  CARGO_LLVM_COV_VERSION: \"0.6.16\"\n  CARGO_LLVM_COV_SHA256: {SHA}\n  CARGO_DENY_VERSION: 0.18.2\n  CARGO_DENY_SHA256: {SHA}\n  CARGO_MACHETE_VERSION: 0.8.0 # pinned\n  CARGO_MACHETE_SHA256: {SHA}\n  SQLX_CLI_VERSION: 0.8.6\njobs:\n  gate:\n    services:\n      postgres:\n        image: postgres:16.4-alpine\n        env:\n          POSTGRES_USER: app\n          POSTGRES_PASSWORD: app\n          POSTGRES_DB: app_test\n    steps:\n      - run: cargo install sqlx-cli --locked --version ${{{{ env.SQLX_CLI_VERSION }}}}\n"
        )
    }

    #[test]
    fn reads_every_pinned_tool_and_the_postgres_service_from_the_workflow() {
        let plan = GatePlan::parse(&workflow(), true);
        let names = plan.tools.iter().map(|tool| tool.name).collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "cargo-nextest",
                "cargo-llvm-cov",
                "cargo-deny",
                "cargo-machete",
                "sqlx-cli"
            ]
        );
        assert!(plan.tools.iter().all(|tool| tool.script.is_ok()));
        assert_eq!(plan.tools[1].version.as_deref(), Some("0.6.16"));
        assert_eq!(plan.tools[3].version.as_deref(), Some("0.8.0"));
        let nextest = plan.tools[0].script.as_ref().unwrap();
        assert!(nextest.contains(
            "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.92/cargo-nextest-0.9.92-${target}.tar.gz"
        ));
        assert!(nextest.contains(&format!("!= \"{SHA}\"")));
        assert!(nextest.contains(&format!("exit {CHECKSUM_MISMATCH_EXIT}")));
        assert!(nextest.contains("/cargo-nextest/0.9.92-0123456789ab\""));
        let sqlx = plan.tools[4].script.as_ref().unwrap();
        assert!(sqlx.contains("cargo install sqlx-cli --locked --version 0.8.6"));
        let postgres = plan.postgres.unwrap().unwrap();
        assert_eq!(postgres.image, "postgres:16.4-alpine");
        assert_eq!(
            postgres.environment(),
            [
                (
                    "TEST_DATABASE_URL".to_owned(),
                    "postgres://app:app@127.0.0.1:5432/app_test".to_owned()
                ),
                (
                    "DATABASE_URL".to_owned(),
                    "postgres://app:app@127.0.0.1:5432/app_test".to_owned()
                ),
                ("TEST_DB_PER_PROCESS".to_owned(), "1".to_owned()),
            ]
        );
        assert!(
            postgres
                .start_command()
                .contains("-e POSTGRES_DB=app_test -p 127.0.0.1:5432:5432 postgres:16.4-alpine")
        );
        assert!(plan.migrations);
    }

    #[test]
    fn refuses_missing_or_malformed_pins_with_a_reason() {
        let workflow = workflow()
            .replace(
                &format!("CARGO_DENY_SHA256: {SHA}"),
                "CARGO_DENY_SHA256: nope",
            )
            .replace("  CARGO_MACHETE_VERSION: 0.8.0 # pinned\n", "")
            .replace("  SQLX_CLI_VERSION: 0.8.6\n", "");
        let plan = GatePlan::parse(&workflow, false);
        assert_eq!(
            plan.tools[2].script,
            Err(format!("{WORKFLOW} pins an unusable CARGO_DENY_SHA256"))
        );
        assert_eq!(
            plan.tools[3].script,
            Err(format!(
                "{WORKFLOW} does not pin CARGO_MACHETE_VERSION and CARGO_MACHETE_SHA256"
            ))
        );
        assert!(plan.tools[4].script.is_err());
        assert!(plan.tools[0].script.is_ok());
    }

    #[test]
    fn reads_the_sqlx_version_from_the_install_line() {
        let values = HashMap::new();
        for line in [
            "run: cargo install sqlx-cli@0.8.6 --locked",
            "run: cargo install --locked sqlx-cli --version 0.8.6 --no-default-features",
            "run: cargo install sqlx-cli --version=0.8.6",
        ] {
            assert_eq!(
                sqlx_version_from_install(line, &values).as_deref(),
                Some("0.8.6"),
                "{line}"
            );
        }
    }

    #[test]
    fn needs_no_postgres_without_a_service_and_refuses_unsafe_settings() {
        let plan = GatePlan::parse("env:\n  CARGO_NEXTEST_VERSION: 0.9.92\n", false);
        assert!(plan.postgres.is_none());
        let unsafe_password =
            workflow().replace("POSTGRES_PASSWORD: app", "POSTGRES_PASSWORD: a;b");
        assert!(
            GatePlan::parse(&unsafe_password, false)
                .postgres
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn wraps_a_script_as_one_shell_command() {
        let script = GatePlan::parse(&workflow(), false).tools[0]
            .script
            .clone()
            .unwrap();
        assert_eq!(
            crate::command::parse(&shell(&script)).unwrap(),
            ["sh", "-c", script.as_str()]
        );
    }

    #[test]
    fn reads_the_plan_only_when_the_workflow_exists() {
        let root = tempfile::tempdir().unwrap();
        assert!(GatePlan::read(root.path()).is_none());
        std::fs::create_dir_all(root.path().join(".github/workflows")).unwrap();
        std::fs::write(root.path().join(WORKFLOW), workflow()).unwrap();
        assert!(!GatePlan::read(root.path()).unwrap().migrations);
    }
}
