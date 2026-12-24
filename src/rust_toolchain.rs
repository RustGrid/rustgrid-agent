//! Rust toolchain preparation, before the coding agent starts.
//!
//! A repository with a root `Cargo.toml`, `rust-toolchain` or
//! `rust-toolchain.toml` uses Rust. In an isolated executor (a RustGrid cloud
//! VM or a local Docker Sandbox) the worker installs `rustup` when it is
//! missing, then the pinned toolchain or [`DEFAULT_TOOLCHAIN`], and fetches
//! locked crates. A toolchain that cannot be installed there stops the run.
//! The development-only `local` executor never gets `rustup` or system
//! packages: it installs a pinned toolchain only through the host's own
//! `rustup`, and reports a missing one to the agent. Repositories that commit
//! sqlx's offline query data (`.sqlx`) build with `SQLX_OFFLINE=true` so
//! `sqlx::query!` compiles without a database.

use std::{path::Path, thread, time::Duration, time::Instant};

use anyhow::Result;
use serde_json::json;

use crate::{
    execution::{PreparationLog, truncate_text},
    gate_tools::shell,
    lifecycle::StepStatus,
    optimization::strip_ansi,
    run_error::RunFailure,
};

/// The toolchain for a Rust repository that pins no channel. Documented in
/// `docs/operations.md`; change both together.
pub(crate) const DEFAULT_TOOLCHAIN: &str = "1.100.1";

/// Hosts `rustup` and Cargo download from. Allowed only for the sandbox of a
/// repository that uses Rust.
pub(crate) const DOWNLOAD_HOSTS: &[&str] = &[
    "static.rust-lang.org:443",
    "index.crates.io:443",
    "static.crates.io:443",
];

const INSTALL_ATTEMPTS: u32 = 3;

/// Installs `rustup` for the run's own user when it is missing. The checksums
/// are those published beside each `rustup-init` of this version.
const INSTALL_RUSTUP: &str = r#"set -eu
PATH="$PATH:${CARGO_HOME:-$HOME/.cargo}/bin"; export PATH
if command -v rustup >/dev/null 2>&1; then exit 0; fi
version=1.29.4
case "$(uname -s)-$(uname -m)" in
    Linux-x86_64|Linux-amd64)
        triple=x86_64-unknown-linux-gnu
        sha256=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13 ;;
    Linux-aarch64|Linux-arm64)
        triple=aarch64-unknown-linux-gnu
        sha256=62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125 ;;
    *) echo "error: no pinned rustup for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac
directory="$(mktemp -d)"
trap 'rm -rf "$directory"' EXIT
curl --proto '=https' --tlsv1.2 -fsSL --connect-timeout 30 --max-time 600     -o "$directory/rustup-init"     "https://static.rust-lang.org/rustup/archive/$version/$triple/rustup-init"
if ! echo "$sha256  $directory/rustup-init" | sha256sum -c - >/dev/null 2>&1; then
    echo "error: rustup-init $version did not match its pinned SHA-256, so it was refused" >&2
    exit 1
fi
chmod 0755 "$directory/rustup-init"
RUSTUP_INIT_SKIP_PATH_CHECK=yes "$directory/rustup-init" -y --profile minimal --default-toolchain none
"#;

/// Rust links through the system C compiler, which slim images do not have.
const INSTALL_LINKER: &str = r#"set -u
if command -v cc >/dev/null 2>&1 && command -v pkg-config >/dev/null 2>&1; then exit 0; fi
if command -v apt-get >/dev/null 2>&1; then
    sudo -n apt-get update || true
    sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y build-essential pkg-config || true
fi
if command -v cc >/dev/null 2>&1; then exit 0; fi
echo "error: Rust needs a C linker, and cc is missing and could not be installed" >&2
exit 1
"#;

/// Checks that plain `cargo` and `rustc`, also from a login shell as many
/// gates use, are toolchain `$1`. Links rustup's proxies into
/// `/usr/local/bin` only when they are not, and prints the version last.
const EXPOSE_TOOLCHAIN: &str = r#"set -eu
bin="${CARGO_HOME:-$HOME/.cargo}/bin"
rustup="$(command -v rustup || echo "$bin/rustup")"
want="$("$rustup" run "$1" rustc --version)"
want_cargo="$("$rustup" run "$1" cargo --version)"
ready() {
    hash -r
    [ "$(rustc --version 2>/dev/null)" = "$want" ] &&
        [ "$(cargo --version 2>/dev/null)" = "$want_cargo" ] &&
        [ "$(sh -lc 'rustc --version' 2>/dev/null | tail -n 1)" = "$want" ] &&
        [ "$(sh -lc 'cargo --version' 2>/dev/null | tail -n 1)" = "$want_cargo" ]
}
if ! ready; then
    [ -x "$bin/rustup" ] || bin="$(dirname "$rustup")"
    for tool in rustup cargo rustc rustdoc rustfmt cargo-fmt cargo-clippy clippy-driver; do
        [ -x "$bin/$tool" ] && [ "$bin" != /usr/local/bin ] || continue
        ln -sf "$bin/$tool" "/usr/local/bin/$tool" 2>/dev/null ||
            sudo -n ln -sf "$bin/$tool" "/usr/local/bin/$tool" || true
    done
fi
if ! ready; then
    echo "error: cargo and rustc on PATH are not toolchain $1 ($want)" >&2
    exit 1
fi
echo "$want"
"#;

/// What a repository's toolchain file asks for.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ToolchainPin {
    /// `None` when the file names no channel: rustup then uses its default.
    pub channel: Option<String>,
    pub profile: Option<String>,
    pub components: Vec<String>,
    pub targets: Vec<String>,
}

impl ToolchainPin {
    /// The toolchain a repository needs: `None` when it does not use Rust,
    /// and an error when its toolchain file cannot be used. `rust-toolchain`
    /// wins over `rust-toolchain.toml`, matching rustup.
    pub(crate) fn detect(root: &Path) -> Option<Result<Self, String>> {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let path = root.join(name);
            if path.is_file() {
                return Some(
                    std::fs::read_to_string(path)
                        .ok()
                        .and_then(|text| Self::parse(&text))
                        .ok_or_else(|| {
                            format!(
                                "{name} does not name a toolchain channel the worker can install"
                            )
                        }),
                );
            }
        }
        root.join("Cargo.toml")
            .is_file()
            .then(|| Ok(Self::default()))
    }

    /// Parses either the TOML form (`[toolchain]` with `channel`, `profile`,
    /// `components` and `targets`) or the legacy form, whose only content is
    /// the channel.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let pin = if text
            .lines()
            .any(|line| strip_comment(line) == "[toolchain]")
        {
            Self::parse_toml(text)?
        } else {
            let channel = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))?;
            Self {
                channel: Some(channel.to_owned()),
                ..Self::default()
            }
        };
        pin.channel
            .iter()
            .chain(&pin.profile)
            .chain(&pin.components)
            .chain(&pin.targets)
            .all(|name| is_safe_name(name))
            .then_some(pin)
    }

    fn parse_toml(text: &str) -> Option<Self> {
        let mut in_toolchain = false;
        let mut pin = Self::default();
        let mut lines = text.lines().map(strip_comment);
        while let Some(line) = lines.next() {
            if line.starts_with('[') {
                in_toolchain = line == "[toolchain]";
                continue;
            }
            if !in_toolchain {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "channel" => pin.channel = Some(unquote(value.trim())?.to_owned()),
                "profile" => pin.profile = Some(unquote(value.trim())?.to_owned()),
                "components" => pin.components = parse_array(value, &mut lines)?,
                "targets" => pin.targets = parse_array(value, &mut lines)?,
                // A toolchain directory on someone's machine, not a release.
                "path" => return None,
                _ => {}
            }
        }
        Some(pin)
    }

    pub(crate) fn toolchain(&self) -> &str {
        self.channel.as_deref().unwrap_or(DEFAULT_TOOLCHAIN)
    }

    pub(crate) fn install_command(&self) -> String {
        let mut command = format!(
            "rustup toolchain install {} --profile {} --no-self-update",
            self.toolchain(),
            self.profile.as_deref().unwrap_or("minimal")
        );
        for component in &self.components {
            command.push_str(" --component ");
            command.push_str(component);
        }
        for target in &self.targets {
            command.push_str(" --target ");
            command.push_str(target);
        }
        command
    }

    /// Installs the toolchain in an isolated executor. rustfmt and clippy are
    /// added even when not pinned, because gates use them; a toolchain that
    /// does not ship them is still usable. Outside a pinned repository, and
    /// in one without a channel, rustup's default applies.
    fn isolated_install_script(&self) -> String {
        let toolchain = self.toolchain();
        let default = if self.channel.is_some() {
            format!("rustup default >/dev/null 2>&1 || rustup default {toolchain}")
        } else {
            format!("rustup default {toolchain}")
        };
        format!(
            "set -eu\nPATH=\"$PATH:${{CARGO_HOME:-$HOME/.cargo}}/bin\"; export PATH\n{}\n\
             rustup component add --toolchain {toolchain} rustfmt clippy || true\n{default}\n",
            self.install_command()
        )
    }
}

fn parse_array<'a>(value: &str, lines: &mut impl Iterator<Item = &'a str>) -> Option<Vec<String>> {
    let mut array = value.trim().to_owned();
    while !array.contains(']') {
        array.push_str(lines.next()?);
    }
    array
        .strip_prefix('[')?
        .split(']')
        .next()?
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| unquote(item).map(str::to_owned))
        .collect()
}

fn strip_comment(line: &str) -> &str {
    line.split('#').next().unwrap_or_default().trim()
}

fn unquote(value: &str) -> Option<&str> {
    value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
}

fn is_safe_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
}

/// Environment for agent and quality-gate commands in this repository.
pub(crate) fn build_environment(root: &Path) -> Vec<(String, String)> {
    if root.join(".sqlx").is_dir() {
        vec![("SQLX_OFFLINE".to_owned(), "true".to_owned())]
    } else {
        Vec::new()
    }
}

/// Whether the repository's toolchain is ready for the agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RustReadiness {
    /// The repository does not use Rust or, on the `local` executor, pins no
    /// toolchain or has a working standalone Cargo installation.
    NotApplicable,
    Ready,
    /// The toolchain works, but the locked crates could not be fetched, for
    /// example because `Cargo.lock` is out of date.
    CratesNotFetched {
        reason: String,
    },
    /// Only on the `local` executor; elsewhere the run stops instead.
    Unavailable {
        reason: String,
    },
}

impl RustReadiness {
    /// Prompt section that tells the agent what does not work.
    pub(crate) fn prompt_section(&self) -> Option<String> {
        if let Self::CratesNotFetched { reason } = self {
            return Some(format!(
                "\n\nThe Rust toolchain is installed, but `cargo fetch --locked` failed before you started: {reason}. If Cargo.lock is out of date, update it as part of the change.\n"
            ));
        }
        let Self::Unavailable { reason } = self else {
            return None;
        };
        Some(format!(
            "\n\nRust toolchain unavailable: {reason}. Rust builds, tests and lints (`cargo build`, `cargo test`, `cargo clippy`) cannot run in this environment. Do not try to install a toolchain; make the change, and report focused validation as DEFERRED_TO_WORKER with that reason.\n"
        ))
    }

    /// One-line note for the run summary and pull request description.
    pub(crate) fn note(&self) -> Option<String> {
        let Self::Unavailable { reason } = self else {
            return None;
        };
        Some(format!(
            "Rust builds could not run on the worker: {}.",
            reason.trim_end_matches('.')
        ))
    }
}

/// The last error line of `output`, or its last line, for a short reason.
fn failure_line(output: &str) -> String {
    let output = strip_ansi(output);
    let lines = || {
        output
            .lines()
            .rev()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let line = lines()
        .find(|line| line.starts_with("error") || line.starts_with("curl:"))
        .or_else(|| lines().next())
        .unwrap_or("no output");
    line.chars().take(300).collect()
}

/// Makes the repository's Rust toolchain ready. `run` executes one command
/// where the agent will run and returns whether it succeeded and its output;
/// it fails only when the run itself must stop. `allow_downloads` opens
/// [`DOWNLOAD_HOSTS`] and is called only for a repository that uses Rust.
/// `isolated` is false for the `local` executor. The pause before attempt
/// `n + 1` is `n` times `pause`.
pub(crate) fn prepare(
    log: &dyn PreparationLog,
    root: &Path,
    isolated: bool,
    pause: Duration,
    allow_downloads: impl FnOnce() -> Result<()>,
    run: impl Fn(&str) -> Result<(bool, String)>,
) -> Result<RustReadiness> {
    let Some(pin) = ToolchainPin::detect(root) else {
        return Ok(RustReadiness::NotApplicable);
    };
    // Stops an isolated run; the local executor carries on without Rust.
    let unavailable = |reason: String, details: serde_json::Value| {
        let readiness = RustReadiness::Unavailable {
            reason: reason.clone(),
        };
        log.step(
            "rust_toolchain",
            StepStatus::Failed,
            readiness.note().as_deref().unwrap_or_default(),
            Some(details),
        )?;
        if isolated {
            return Err(RunFailure::HumanIntervention {
                action: format!(
                    "This repository needs a Rust toolchain, and the worker could not prepare one, so the coding agent was not started: {reason}. Fix the cause, then run the ticket again"
                ),
            }
            .into());
        }
        Ok(readiness)
    };
    let pin = match pin {
        Ok(pin) => pin,
        Err(reason) => return unavailable(reason, json!({})),
    };
    if !isolated {
        if pin.channel.is_none() {
            return Ok(RustReadiness::NotApplicable);
        }
        if !run("rustup --version")?.0 {
            if run("cargo --version")?.0 {
                return Ok(RustReadiness::NotApplicable);
            }
            return unavailable("rustup and cargo are missing from PATH".into(), json!({}));
        }
    }

    let started = Instant::now();
    let toolchain = pin.toolchain();
    let details = json!({
        "channel": toolchain,
        "pinned": pin.channel.is_some(),
        "components": pin.components,
        "targets": pin.targets,
        "sqlx_offline": !build_environment(root).is_empty()
    });
    log.step(
        "rust_toolchain",
        StepStatus::Running,
        &if pin.channel.is_some() {
            format!("Installing pinned Rust toolchain {toolchain}")
        } else {
            format!("Installing the default Rust toolchain {toolchain}; the repository pins none")
        },
        Some(details.clone()),
    )?;
    allow_downloads()?;
    let commands = if isolated {
        vec![
            ("installing rustup", shell(INSTALL_RUSTUP)),
            ("installing a C linker", shell(INSTALL_LINKER)),
            (
                "installing the toolchain",
                shell(&pin.isolated_install_script()),
            ),
            (
                "checking cargo and rustc",
                format!("{} rustgrid-rust {toolchain}", shell(EXPOSE_TOOLCHAIN)),
            ),
        ]
    } else {
        vec![
            ("installing the toolchain", pin.install_command()),
            ("checking cargo", "cargo --version".to_owned()),
            ("checking rustc", "rustc --version".to_owned()),
        ]
    };
    let attempt_all = |command: &str| -> Result<Result<String, String>> {
        let mut attempt = 1;
        loop {
            let (succeeded, output) = run(command)?;
            if succeeded {
                return Ok(Ok(output));
            }
            if attempt >= INSTALL_ATTEMPTS {
                return Ok(Err(output));
            }
            thread::sleep(pause * attempt);
            attempt += 1;
        }
    };
    let mut version = String::new();
    for (purpose, command) in &commands {
        match attempt_all(command)? {
            Ok(output) => {
                version = output
                    .lines()
                    .rev()
                    .find_map(|line| line.trim().strip_prefix("rustc "))
                    .unwrap_or_default()
                    .to_owned();
            }
            Err(output) => {
                return unavailable(
                    format!(
                        "{purpose} for Rust {toolchain} failed after {INSTALL_ATTEMPTS} attempts ({})",
                        failure_line(&output).trim_end_matches('.')
                    ),
                    json!({
                        "channel": toolchain,
                        "attempt": INSTALL_ATTEMPTS,
                        "output": truncate_text(&output, 8_000)
                    }),
                );
            }
        }
    }
    let mut completed = details;
    completed["toolchain_version"] = json!(version);
    completed["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    log.step(
        "rust_toolchain",
        StepStatus::Completed,
        &format!("Rust toolchain {toolchain} is ready: rustc {version}"),
        Some(completed),
    )?;

    if !root.join("Cargo.toml").is_file() || !root.join("Cargo.lock").is_file() {
        return Ok(RustReadiness::Ready);
    }
    // Not the toolchain's failure: a stale lockfile is the agent's to fix.
    match attempt_all("cargo fetch --locked")? {
        Ok(_) => {
            log.step(
                "rust_crates",
                StepStatus::Completed,
                "Fetched locked crates",
                None,
            )?;
            Ok(RustReadiness::Ready)
        }
        Err(output) => {
            log.step(
                "rust_crates",
                StepStatus::Failed,
                "Could not fetch locked crates; the coding agent will inspect the cause",
                Some(json!({
                    "attempt": INSTALL_ATTEMPTS,
                    "output": truncate_text(&output, 8_000)
                })),
            )?;
            Ok(RustReadiness::CratesNotFetched {
                reason: failure_line(&output).trim_end_matches('.').to_owned(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    #[test]
    fn parses_the_toml_toolchain_file() {
        let pin = ToolchainPin::parse(
            "# pinned\n[toolchain]\nchannel = \"1.94.0\"\nprofile = \"minimal\"\ncomponents = [\"rustfmt\", \"clippy\"]\ntargets = [\"wasm32-unknown-unknown\"]\n",
        )
        .unwrap();
        assert_eq!(pin.toolchain(), "1.94.0");
        assert_eq!(pin.components, ["rustfmt", "clippy"]);
        assert_eq!(
            pin.install_command(),
            "rustup toolchain install 1.94.0 --profile minimal --no-self-update --component rustfmt --component clippy --target wasm32-unknown-unknown"
        );
    }

    #[test]
    fn parses_multiline_components_and_ignores_other_tables() {
        let pin = ToolchainPin::parse(
            "[other]\nchannel = \"nope\"\n[toolchain]\nchannel = 'stable'\ncomponents = [\n  \"clippy\", # lint\n  \"rustfmt\",\n]\n",
        )
        .unwrap();
        assert_eq!(pin.toolchain(), "stable");
        assert_eq!(pin.components, ["clippy", "rustfmt"]);
    }

    #[test]
    fn parses_the_legacy_toolchain_file() {
        let pin = ToolchainPin::parse("\n1.94.0\n").unwrap();
        assert_eq!(pin.toolchain(), "1.94.0");
        assert!(pin.components.is_empty());
    }

    #[test]
    fn rejects_unsafe_names_and_local_toolchain_paths() {
        assert!(ToolchainPin::parse("[toolchain]\npath = \"/opt/rust\"\n").is_none());
        assert!(ToolchainPin::parse("1.94; rm -rf /\n").is_none());
        assert!(
            ToolchainPin::parse("[toolchain]\nchannel = \"1.94\"\ncomponents = [\"a b\"]\n")
                .is_none()
        );
    }

    #[test]
    fn detects_rust_repositories_and_reads_the_file_rustup_reads() {
        let root = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(root.path().join(name), text).unwrap();
        let toolchain = || {
            ToolchainPin::detect(root.path())
                .unwrap()
                .unwrap()
                .toolchain()
                .to_owned()
        };
        write("package.json", "{}");
        assert!(ToolchainPin::detect(root.path()).is_none());
        write("Cargo.toml", "[workspace]\n");
        assert_eq!(toolchain(), DEFAULT_TOOLCHAIN);
        write(
            "rust-toolchain.toml",
            "[toolchain]\nprofile = \"default\"\n",
        );
        assert_eq!(toolchain(), DEFAULT_TOOLCHAIN);
        write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.94.0\"\n");
        assert_eq!(toolchain(), "1.94.0");
        write("rust-toolchain", "1.80.0\n");
        assert_eq!(toolchain(), "1.80.0");
        write("rust-toolchain", "1.80; id\n");
        assert!(ToolchainPin::detect(root.path()).unwrap().is_err());
    }

    #[test]
    fn the_default_toolchain_is_documented() {
        assert!(
            include_str!("../docs/operations.md")
                .contains(&format!("gets Rust `{DEFAULT_TOOLCHAIN}`"))
        );
    }

    #[test]
    fn sets_sqlx_offline_only_when_sqlx_data_exists() {
        let root = tempfile::tempdir().unwrap();
        assert!(build_environment(root.path()).is_empty());
        std::fs::create_dir(root.path().join(".sqlx")).unwrap();
        assert_eq!(
            build_environment(root.path()),
            [("SQLX_OFFLINE".to_owned(), "true".to_owned())]
        );
    }

    #[test]
    fn reports_an_unavailable_toolchain_to_the_agent_and_summary() {
        let unavailable = RustReadiness::Unavailable {
            reason: "rustup toolchain install 1.94.0 failed".into(),
        };
        assert!(
            unavailable
                .prompt_section()
                .unwrap()
                .contains("Rust builds, tests and lints")
        );
        assert_eq!(
            unavailable.note().unwrap(),
            "Rust builds could not run on the worker: rustup toolchain install 1.94.0 failed."
        );
        assert!(RustReadiness::Ready.note().is_none());
        assert!(RustReadiness::NotApplicable.prompt_section().is_none());
    }

    #[derive(Default)]
    struct Steps(RefCell<Vec<(String, String, serde_json::Value)>>);

    impl PreparationLog for Steps {
        fn step(
            &self,
            name: &str,
            status: StepStatus,
            _message: &str,
            metadata: Option<serde_json::Value>,
        ) -> Result<()> {
            self.0.borrow_mut().push((
                name.to_owned(),
                status.as_str().to_owned(),
                metadata.unwrap_or_default(),
            ));
            Ok(())
        }
    }

    struct Prepared {
        result: Result<RustReadiness>,
        steps: Vec<(String, String, serde_json::Value)>,
        commands: Vec<String>,
        allowed: bool,
    }

    /// Prepares a repository of `files`, answering each command with `answer`.
    fn prepare_with(
        files: &[(&str, &str)],
        isolated: bool,
        answer: impl Fn(&str) -> (bool, &'static str),
    ) -> Prepared {
        let root = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(root.path().join(name), text).unwrap();
        }
        let steps = Steps::default();
        let commands = RefCell::new(Vec::new());
        let allowed = Cell::new(false);
        let result = prepare(
            &steps,
            root.path(),
            isolated,
            Duration::ZERO,
            || {
                allowed.set(true);
                Ok(())
            },
            |command| {
                commands.borrow_mut().push(command.to_owned());
                let (succeeded, output) = answer(command);
                Ok((succeeded, output.to_owned()))
            },
        );
        Prepared {
            result,
            steps: steps.0.into_inner(),
            commands: commands.into_inner(),
            allowed: allowed.get(),
        }
    }

    const MANIFEST: (&str, &str) = ("Cargo.toml", "[package]\n");
    const LOCK: (&str, &str) = ("Cargo.lock", "version = 4\n");

    #[test]
    fn a_repository_without_rust_gets_no_install_and_no_network_access() {
        let prepared = prepare_with(&[("package.json", "{}")], true, |_| (true, ""));
        assert_eq!(prepared.result.unwrap(), RustReadiness::NotApplicable);
        assert!(!prepared.allowed);
        assert!(prepared.commands.is_empty());
        assert!(prepared.steps.is_empty());
    }

    #[test]
    fn an_isolated_run_installs_the_pin_and_reports_its_version() {
        let prepared = prepare_with(
            &[MANIFEST, LOCK, ("rust-toolchain", "1.94.0")],
            true,
            |_| (true, "rustc 1.94.0 (4a4ef493e 2026-03-02)\n"),
        );
        assert_eq!(prepared.result.unwrap(), RustReadiness::Ready);
        assert!(prepared.allowed);
        assert!(prepared.commands[2].contains("rustup toolchain install 1.94.0 "));
        assert!(prepared.commands[3].ends_with(" rustgrid-rust 1.94.0"));
        assert_eq!(prepared.commands[4], "cargo fetch --locked");
        let (name, status, details) = &prepared.steps[1];
        assert_eq!(
            (name.as_str(), status.as_str()),
            ("rust_toolchain", "completed")
        );
        assert_eq!(
            details["toolchain_version"],
            "1.94.0 (4a4ef493e 2026-03-02)"
        );
        assert_eq!(details["pinned"], true);
    }

    #[test]
    fn an_install_that_keeps_failing_stops_an_isolated_run_with_the_reason() {
        let prepared = prepare_with(&[MANIFEST], true, |command| {
            if command.contains("rustup toolchain install") {
                (false, "info: syncing\nerror: could not download file\n")
            } else {
                (true, "")
            }
        });
        let error = prepared.result.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<RunFailure>(),
            Some(RunFailure::HumanIntervention { .. })
        ));
        let message = error.to_string();
        assert!(message.contains(DEFAULT_TOOLCHAIN), "{message}");
        assert!(
            message.contains("error: could not download file"),
            "{message}"
        );
        // rustup and the linker once, the toolchain three times.
        assert_eq!(prepared.commands.len(), 5);
        assert_eq!(prepared.steps.last().unwrap().1, "failed");
    }

    #[test]
    fn an_unusable_toolchain_file_stops_an_isolated_run_before_any_install() {
        let file = ("rust-toolchain.toml", "[toolchain]\npath = \"/opt/rust\"\n");
        let prepared = prepare_with(&[MANIFEST, file], true, |_| (true, ""));
        assert!(
            prepared
                .result
                .unwrap_err()
                .to_string()
                .contains("rust-toolchain.toml")
        );
        assert!(!prepared.allowed);
        assert!(prepared.commands.is_empty());
    }

    #[test]
    fn a_stale_lockfile_goes_to_the_agent() {
        let prepared = prepare_with(&[MANIFEST, LOCK], true, |command| {
            if command.starts_with("cargo fetch") {
                (false, "error: the lock file needs to be updated\n")
            } else {
                (true, "rustc 1.100.1 (20ddd0171 2026-11-25)\n")
            }
        });
        let readiness = prepared.result.unwrap();
        assert!(
            readiness
                .prompt_section()
                .unwrap()
                .contains("the lock file needs to be updated")
        );
        assert!(readiness.note().is_none());
    }

    #[test]
    fn the_local_executor_never_installs_rustup_or_stops_the_run() {
        let unpinned = prepare_with(&[MANIFEST], false, |_| (true, ""));
        assert_eq!(unpinned.result.unwrap(), RustReadiness::NotApplicable);
        assert!(unpinned.commands.is_empty());
        let missing = prepare_with(&[("rust-toolchain", "1.94.0")], false, |_| (false, ""));
        assert!(matches!(
            missing.result.unwrap(),
            RustReadiness::Unavailable { .. }
        ));
        assert_eq!(missing.commands, ["rustup --version", "cargo --version"]);
    }

    /// Downloads real toolchains into a temporary home without Rust on
    /// `PATH`. The PATH is the one `disposable_vm` gives the run user.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "downloads Rust toolchains"]
    fn installs_real_toolchains_into_a_home_without_rust() {
        for (pin, expected) in [(None, DEFAULT_TOOLCHAIN), (Some("1.94.0"), "1.94.0")] {
            let home = tempfile::tempdir().unwrap();
            // The tools the scripts need, without the machine's own Rust.
            let tools = home.path().join("tools");
            std::fs::create_dir(&tools).unwrap();
            for tool in [
                "sh",
                "uname",
                "mktemp",
                "rm",
                "curl",
                "sha256sum",
                "chmod",
                "cc",
                "ld",
                "as",
                "pkg-config",
                "dirname",
                "tail",
                "cat",
                "ln",
            ] {
                std::os::unix::fs::symlink(Path::new("/usr/bin").join(tool), tools.join(tool))
                    .unwrap();
            }
            let root = home.path().join("repo");
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )
            .unwrap();
            std::fs::write(
                root.join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"sample\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
            std::fs::write(root.join("src/lib.rs"), "#[test]\nfn works() {}\n").unwrap();
            if let Some(pin) = pin {
                std::fs::write(root.join("rust-toolchain"), pin).unwrap();
            }
            let path = format!(
                "{}:{}",
                home.path().join(".cargo/bin").display(),
                tools.display()
            );
            let run = |command: &str| {
                // `sh -lc` reads /etc/profile, which resets PATH; the rustup
                // installer's own ~/.profile entry has to bring Cargo back.
                let mut child = std::process::Command::new("/usr/bin/env");
                child
                    .args(crate::command::parse(command)?)
                    .current_dir(&root)
                    .env_clear()
                    .env("HOME", home.path())
                    .env("PATH", &path);
                for name in ["HTTPS_PROXY", "https_proxy", "SSL_CERT_FILE"] {
                    if let Some(value) = std::env::var_os(name) {
                        child.env(name, value);
                    }
                }
                let output = child.output()?;
                Ok((
                    output.status.success(),
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&output.stderr),
                        String::from_utf8_lossy(&output.stdout)
                    ),
                ))
            };
            let steps = Steps::default();
            let readiness =
                prepare(&steps, &root, true, Duration::from_secs(1), || Ok(()), run).unwrap();
            assert_eq!(readiness, RustReadiness::Ready);
            let version = steps.0.borrow()[1].2["toolchain_version"].clone();
            assert!(
                version
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("{expected} ")),
                "{version}"
            );
            for command in ["cargo test", "cargo fmt --check", "sh -lc 'cargo clippy'"] {
                let (succeeded, output) = run(command).unwrap();
                assert!(succeeded, "{command}: {output}");
            }
        }
    }
}
