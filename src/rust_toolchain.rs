//! Rust toolchain preparation, before the coding agent starts.
//!
//! A repository with a root `Cargo.toml`, `rust-toolchain` or
//! `rust-toolchain.toml` uses Rust. In an isolated executor (a RustGrid cloud
//! VM or a local Docker Sandbox) the worker installs `rustup` when it is
//! missing, then the pinned toolchain or [`DEFAULT_TOOLCHAIN`], and fetches
//! locked crates, all into the run user's own home. Nothing is installed or
//! linked outside it and no system package is installed: the executor image
//! must provide `cc` and `pkg-config`. A toolchain that cannot be made ready
//! there, for any of these reasons, stops the run.
//! The development-only `local` executor never gets `rustup` or system
//! packages: it installs a pinned toolchain only through the host's own
//! `rustup`, and reports a missing one to the agent. Repositories that commit
//! sqlx's offline query data (`.sqlx`) build with `SQLX_OFFLINE=true` so
//! `sqlx::query!` compiles without a database.

use std::{path::Path, sync::LazyLock, thread, time::Duration, time::Instant};

use anyhow::Result;
use regex::Regex;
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

/// Rust links through the system C compiler, and many crates' build scripts
/// need `pkg-config`. The worker installs no system packages, so the executor
/// image must provide both; this only checks.
const CHECK_LINKER: &str = r#"set -u
missing=
for tool in cc pkg-config; do
    command -v "$tool" >/dev/null 2>&1 || missing="${missing:+$missing and }$tool"
done
[ -z "$missing" ] && exit 0
echo "error: Rust builds need cc and pkg-config, and this executor image lacks $missing; the executor image must provide them (for example the build-essential and pkg-config packages), because the worker installs no system packages" >&2
exit 1
"#;

/// Checks that plain `cargo` and `rustc`, also from a login shell as many
/// gates use, are toolchain `$1`, and prints its version last. Nothing is
/// linked or written outside the run user's own home: the run user's Cargo
/// `bin` directory is on every command's `PATH`, and rustup-init's profile
/// entry puts it on a login shell's.
const EXPOSE_TOOLCHAIN: &str = r#"set -eu
toolchain="$1"
bin="${CARGO_HOME:-$HOME/.cargo}/bin"
rustup="$(command -v rustup || echo "$bin/rustup")"
want="$("$rustup" run "$toolchain" rustc --version)"
want_cargo="$("$rustup" run "$toolchain" cargo --version)"
expect() {
    if [ "$2" != "$want" ] || [ "$3" != "$want_cargo" ]; then
        echo "error: $1 runs rustc '${2:-not found}' and cargo '${3:-not found}', not toolchain $toolchain ($want); the worker links nothing into system directories, so $bin must be on that PATH" >&2
        exit 1
    fi
}
hash -r
expect "a plain shell" "$(rustc --version 2>/dev/null || true)" "$(cargo --version 2>/dev/null || true)"
expect "a login shell (sh -l)" \
    "$(sh -lc 'rustc --version' 2>/dev/null | tail -n 1 || true)" \
    "$(sh -lc 'cargo --version' 2>/dev/null | tail -n 1 || true)"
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
    /// and an error with the reason when its toolchain file cannot be used.
    /// `rust-toolchain` wins over `rust-toolchain.toml`, matching rustup.
    pub(crate) fn detect(root: &Path) -> Option<Result<Self, String>> {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let path = root.join(name);
            if path.is_file() {
                return Some(
                    std::fs::read_to_string(path)
                        .map_err(|error| format!("could not read it ({error})"))
                        .and_then(|text| Self::parse(&text))
                        .map_err(|reason| format!("{name} cannot be used: {reason}")),
                );
            }
        }
        root.join("Cargo.toml")
            .is_file()
            .then(|| Ok(Self::default()))
    }

    /// Parses either the TOML form (`[toolchain]` with `channel`, `profile`,
    /// `components` and `targets`) or the legacy form, whose only content is
    /// the channel. Every value must match [`check_pin`]'s grammar, because
    /// it becomes an argument of `rustup`.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let pin = if text
            .lines()
            .any(|line| strip_comment(line) == "[toolchain]")
        {
            Self::parse_toml(text)?
        } else {
            let channel = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
                .ok_or("it names no toolchain channel")?;
            Self {
                channel: Some(channel.to_owned()),
                ..Self::default()
            }
        };
        check_pin(&pin)?;
        Ok(pin)
    }

    fn parse_toml(text: &str) -> Result<Self, String> {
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
            let key = key.trim();
            let string = || {
                unquote(value.trim())
                    .map(str::to_owned)
                    .ok_or_else(|| format!("`{key}` is not a quoted string"))
            };
            match key {
                "channel" => pin.channel = Some(string()?),
                "profile" => pin.profile = Some(string()?),
                "components" => pin.components = parse_array(key, value, &mut lines)?,
                "targets" => pin.targets = parse_array(key, value, &mut lines)?,
                // A toolchain directory on someone's machine, not a release.
                "path" => {
                    return Err(
                        "it names a local toolchain `path`, not a release the worker can install"
                            .to_owned(),
                    );
                }
                _ => {}
            }
        }
        Ok(pin)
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

fn parse_array<'a>(
    key: &str,
    value: &str,
    lines: &mut impl Iterator<Item = &'a str>,
) -> Result<Vec<String>, String> {
    let malformed = || format!("`{key}` is not an array of quoted strings");
    let mut array = value.trim().to_owned();
    while !array.contains(']') {
        array.push_str(lines.next().ok_or_else(malformed)?);
    }
    array
        .strip_prefix('[')
        .and_then(|rest| rest.split(']').next())
        .ok_or_else(malformed)?
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| unquote(item).map(str::to_owned).ok_or_else(malformed))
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

/// `stable`, `beta`, `nightly`, `X.Y` or `X.Y.Z`, each optionally dated
/// `-YYYY-MM-DD`, then optionally `-` and a host triple.
static CHANNEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?:stable|beta|nightly|[0-9]+\.[0-9]+(?:\.[0-9]+)?)(?:-[0-9]{{4}}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12][0-9]|3[01]))?(?:-{TRIPLE})?$"
    ))
    .expect("channel grammar must compile")
});

/// A target triple's shape: two to five lowercase parts, the first starting
/// with a letter (so a date is never read as one), such as
/// `x86_64-unknown-linux-gnu`, `wasm32-wasip1` or `thumbv8m.main-none-eabi`.
const TRIPLE: &str = r"[a-z][a-z0-9_.]*(?:-[a-z0-9][a-z0-9_.]*){1,4}";

static TARGET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^{TRIPLE}$")).expect("target grammar must compile"));

static COMPONENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]*$").expect("component grammar must compile"));

const PROFILES: &[&str] = &["minimal", "default", "complete"];

/// Refuses any value that is not a channel, profile, component or target as
/// rustup names them. Nothing can start with `-`, so nothing reads as an
/// option of `rustup`, and nothing has a character a shell would act on.
fn check_pin(pin: &ToolchainPin) -> Result<(), String> {
    if let Some(channel) = &pin.channel
        && !CHANNEL.is_match(channel)
    {
        return Err(format!(
            "channel {channel:?} is not a Rust release channel such as stable, 1.94, 1.94.0 or nightly-2026-01-01, optionally followed by a host triple"
        ));
    }
    if let Some(profile) = &pin.profile
        && !PROFILES.contains(&profile.as_str())
    {
        return Err(format!(
            "profile {profile:?} is not one of minimal, default or complete"
        ));
    }
    if let Some(component) = pin.components.iter().find(|name| !COMPONENT.is_match(name)) {
        return Err(format!(
            "component {component:?} is not a rustup component name such as rustfmt or rust-src"
        ));
    }
    if let Some(target) = pin.targets.iter().find(|name| !TARGET.is_match(name)) {
        return Err(format!(
            "target {target:?} is not a target triple such as wasm32-unknown-unknown"
        ));
    }
    Ok(())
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
            (
                "checking for a C linker and pkg-config",
                shell(CHECK_LINKER),
            ),
            ("installing rustup", shell(INSTALL_RUSTUP)),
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
        let reason = ToolchainPin::parse("[toolchain]\npath = \"/opt/rust\"\n").unwrap_err();
        assert!(reason.contains("local toolchain `path`"), "{reason}");
        assert!(ToolchainPin::parse("1.94; rm -rf /\n").is_err());
        assert!(
            ToolchainPin::parse("[toolchain]\nchannel = \"1.94\"\ncomponents = [\"a b\"]\n")
                .is_err()
        );
        assert!(ToolchainPin::parse("[toolchain]\nchannel = 1.94\n").is_err());
        assert!(ToolchainPin::parse("# only a comment\n").is_err());
    }

    /// The `[toolchain]` file with `key` set to `value`, as a quoted string,
    /// or as a one-item array for components and targets.
    fn pin_with(key: &str, value: &str) -> Result<ToolchainPin, String> {
        let value = format!("{value:?}");
        let line = match key {
            "components" | "targets" => format!("{key} = [{value}]"),
            _ => format!("{key} = {value}"),
        };
        ToolchainPin::parse(&format!("[toolchain]\nchannel = \"1.94.0\"\n{line}\n"))
    }

    #[test]
    fn accepts_the_values_rustup_names() {
        for channel in [
            "stable",
            "beta",
            "nightly",
            "1.94",
            "1.94.0",
            "1.100.1",
            "nightly-2026-01-31",
            "beta-2026-12-01",
            "1.94.0-2026-03-02",
            "stable-x86_64-unknown-linux-gnu",
            "1.94-aarch64-unknown-linux-gnu",
            "nightly-2026-02-28-x86_64-unknown-linux-gnu",
        ] {
            let pin = pin_with("channel", channel).unwrap();
            assert_eq!(pin.toolchain(), channel);
            assert_eq!(ToolchainPin::parse(&format!("{channel}\n")).unwrap(), pin);
        }
        for profile in ["minimal", "default", "complete"] {
            pin_with("profile", profile).unwrap();
        }
        for component in [
            "rustfmt",
            "clippy",
            "rust-src",
            "llvm-tools-preview",
            "rustc-dev",
            "rust_analyzer",
            "rls2",
        ] {
            pin_with("components", component).unwrap();
        }
        for target in [
            "wasm32-unknown-unknown",
            "x86_64-unknown-linux-gnu",
            "wasm32-wasip1",
            "thumbv8m.main-none-eabi",
            "x86_64-fortanix-unknown-sgx",
            "armv7-unknown-linux-gnueabihf",
            "aarch64-apple-darwin",
        ] {
            pin_with("targets", target).unwrap();
        }
    }

    #[test]
    fn refuses_option_like_and_malformed_values() {
        let cases: &[(&str, &[&str])] = &[
            (
                "channel",
                &[
                    "",
                    "--foo",
                    "-x",
                    "-stable",
                    "stable-",
                    "1.94;id",
                    "1.94 id",
                    "$(id)",
                    "1..2",
                    "1.",
                    ".1",
                    "1",
                    "1.94.0.1",
                    "Stable",
                    "STABLE",
                    "1.94.0-beta.1",
                    "nightly-2026-13-01",
                    "nightly-2026-00-10",
                    "nightly-2026-02-32",
                    "nightly-26-01-01",
                    "nightly-2026-1-1",
                    "nightly-2026-13",
                    "1.94-01-01",
                    "stable--x86_64-unknown-linux-gnu",
                    "stable-x86_64",
                    "stable-X86_64-unknown-linux-gnu",
                    "stable-x86_64-unknown-linux-gnu-",
                    "/opt/rust",
                    "../stable",
                    "my-toolchain",
                ],
            ),
            (
                "profile",
                &["", "--profile", "-x", "Minimal", "full", "minimal;id"],
            ),
            (
                "components",
                &[
                    "",
                    "--component",
                    "-x",
                    "Rustfmt",
                    "rust src",
                    "rust.src",
                    "_rustfmt",
                    "clippy;id",
                    "rust-src/x",
                ],
            ),
            (
                "targets",
                &[
                    "",
                    "--target",
                    "-x",
                    "wasm32",
                    "Wasm32-unknown-unknown",
                    "wasm32--unknown",
                    "wasm32-unknown-",
                    "a-b-c-d-e-f",
                    "2026-01-01",
                    "wasm32-unknown-unknown;id",
                    "x86_64-unknown-linux-gnu x",
                ],
            ),
        ];
        for (key, values) in cases {
            for value in *values {
                let reason = pin_with(key, value).expect_err(&format!("{key} = {value:?}"));
                let field = key.trim_end_matches('s');
                assert!(reason.starts_with(field), "{key} = {value:?}: {reason}");
            }
        }
        for line in ["--foo", "-x", "1.94;id", "1..2", "NIGHTLY"] {
            assert!(ToolchainPin::parse(&format!("{line}\n")).is_err(), "{line}");
        }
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

    #[cfg(unix)]
    #[test]
    fn the_linker_check_requires_cc_and_pkg_config_and_names_what_is_missing() {
        use std::os::unix::fs::PermissionsExt;
        let check = |tools: &[&str]| {
            let directory = tempfile::tempdir().unwrap();
            for tool in tools {
                let path = directory.path().join(tool);
                std::fs::write(&path, "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", CHECK_LINKER])
                .env("PATH", directory.path())
                .output()
                .unwrap();
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )
        };
        assert_eq!(check(&["cc", "pkg-config"]), (true, String::new()));
        for (tools, missing) in [
            (&["cc"][..], "lacks pkg-config;"),
            (&["pkg-config"][..], "lacks cc;"),
            (&[][..], "lacks cc and pkg-config;"),
        ] {
            let (succeeded, reason) = check(tools);
            assert!(!succeeded, "{tools:?}");
            assert!(reason.contains(missing), "{tools:?}: {reason}");
            assert!(
                reason.contains("the executor image must provide them"),
                "{reason}"
            );
        }
    }

    #[test]
    fn isolated_preparation_installs_no_packages_and_writes_nothing_global() {
        let pin = ToolchainPin::parse("[toolchain]\nchannel = \"1.94.0\"\n").unwrap();
        for script in [
            INSTALL_RUSTUP,
            CHECK_LINKER,
            EXPOSE_TOOLCHAIN,
            &pin.isolated_install_script(),
        ] {
            for forbidden in ["sudo", "apt", "ln ", "/usr/local", "/etc/"] {
                assert!(!script.contains(forbidden), "{forbidden:?} in {script}");
            }
        }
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

    /// What `path` holds, for checking that nothing outside the test's
    /// temporary directory changed: for a directory, each entry's name,
    /// size, modification time and link target; for a file, its own.
    #[cfg(target_os = "linux")]
    fn snapshot(path: &Path) -> Vec<String> {
        let describe = |path: &Path| {
            std::fs::symlink_metadata(path).map_or_else(
                |_| format!("{} absent", path.display()),
                |metadata| {
                    format!(
                        "{} {} {:?} {:?}",
                        path.display(),
                        metadata.len(),
                        metadata.modified().ok(),
                        std::fs::read_link(path).ok()
                    )
                },
            )
        };
        let Ok(entries) = std::fs::read_dir(path) else {
            return vec![describe(path)];
        };
        let mut listing = entries
            .map(|entry| describe(&entry.unwrap().path()))
            .collect::<Vec<_>>();
        listing.sort();
        listing
    }

    /// Downloads real toolchains with `isolated` set, as on a cloud VM, but
    /// with `HOME`, `CARGO_HOME`, `RUSTUP_HOME` and `TMPDIR` all inside one
    /// temporary directory, no Rust and no `sudo` or `ln` on `PATH`, and
    /// checks that system directories and the real home are unchanged.
    /// `PATH` starts with the Cargo `bin` directory, as `disposable_vm` gives
    /// the run user.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "downloads Rust toolchains"]
    fn installs_real_toolchains_into_a_home_without_rust() {
        let mut watched = vec![
            std::path::PathBuf::from("/usr/local/bin"),
            "/usr/bin".into(),
            "/etc/profile.d".into(),
        ];
        if let Some(real_home) = std::env::var_os("HOME") {
            let real_home = Path::new(&real_home);
            watched.extend(
                [
                    ".cargo/bin",
                    ".profile",
                    ".bashrc",
                    ".bash_profile",
                    ".zshenv",
                ]
                .map(|name| real_home.join(name)),
            );
        }
        let before = watched.iter().map(|dir| snapshot(dir)).collect::<Vec<_>>();
        for (pin, expected) in [(None, DEFAULT_TOOLCHAIN), (Some("1.94.0"), "1.94.0")] {
            let private = tempfile::tempdir().unwrap();
            let home = private.path().join("home");
            let cargo_home = private.path().join("cargo");
            let rustup_home = private.path().join("rustup");
            let temporary = private.path().join("tmp");
            for directory in [&home, &temporary] {
                std::fs::create_dir(directory).unwrap();
            }
            // The tools the scripts need, without the machine's own Rust,
            // and without anything that could write outside `private`.
            let tools = private.path().join("tools");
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
                "tail",
                "cat",
            ] {
                std::os::unix::fs::symlink(Path::new("/usr/bin").join(tool), tools.join(tool))
                    .unwrap();
            }
            let root = private.path().join("repo");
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
            let path = format!("{}:{}", cargo_home.join("bin").display(), tools.display());
            let run = |command: &str| {
                // `sh -lc` reads /etc/profile, which resets PATH; the rustup
                // installer's own ~/.profile entry has to bring Cargo back.
                let mut child = std::process::Command::new("/usr/bin/env");
                child
                    .args(crate::command::parse(command)?)
                    .current_dir(&root)
                    .env_clear()
                    .env("HOME", &home)
                    .env("CARGO_HOME", &cargo_home)
                    .env("RUSTUP_HOME", &rustup_home)
                    .env("TMPDIR", &temporary)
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
            assert!(cargo_home.join("bin/rustup").is_file());
            assert!(rustup_home.join("toolchains").is_dir());
            for command in ["cargo test", "cargo fmt --check", "sh -lc 'cargo clippy'"] {
                let (succeeded, output) = run(command).unwrap();
                assert!(succeeded, "{command}: {output}");
            }
        }
        let after = watched.iter().map(|dir| snapshot(dir)).collect::<Vec<_>>();
        for ((directory, before), after) in watched.iter().zip(&before).zip(&after) {
            assert_eq!(before, after, "{} changed", directory.display());
        }
    }
}
