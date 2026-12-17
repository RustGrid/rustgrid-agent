//! Rust toolchain preparation for repositories that pin one.
//!
//! When the run clone contains `rust-toolchain.toml` (or the legacy
//! `rust-toolchain`) and `rustup` is available, the worker installs the pinned
//! channel and its components and fetches locked crates before the agent
//! starts. Repositories that commit sqlx's offline query data (`.sqlx`) build
//! with `SQLX_OFFLINE=true` so `sqlx::query!` compiles without a database.

use std::path::Path;

/// The channel and components a repository pins.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ToolchainPin {
    pub channel: String,
    pub components: Vec<String>,
}

impl ToolchainPin {
    /// Reads the repository's toolchain file. `rust-toolchain.toml` wins over
    /// the legacy `rust-toolchain`, matching rustup.
    pub(crate) fn read(root: &Path) -> Option<Self> {
        for name in ["rust-toolchain.toml", "rust-toolchain"] {
            let path = root.join(name);
            if path.is_file() {
                return std::fs::read_to_string(path)
                    .ok()
                    .and_then(|text| Self::parse(&text));
            }
        }
        None
    }

    /// Parses either the TOML form (`[toolchain]` with `channel` and
    /// `components`) or the legacy form, whose only content is the channel.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let pin = if text.lines().any(|line| line.trim() == "[toolchain]") {
            Self::parse_toml(text)?
        } else {
            let channel = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))?;
            Self {
                channel: channel.to_owned(),
                components: Vec::new(),
            }
        };
        (is_safe_name(&pin.channel) && pin.components.iter().all(|name| is_safe_name(name)))
            .then_some(pin)
    }

    fn parse_toml(text: &str) -> Option<Self> {
        let mut in_toolchain = false;
        let mut channel = None;
        let mut components = Vec::new();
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
                "channel" => channel = Some(unquote(value.trim())?.to_owned()),
                "components" => {
                    let mut array = value.trim().to_owned();
                    while !array.contains(']') {
                        array.push_str(lines.next()?);
                    }
                    let inner = array.trim().strip_prefix('[')?.split(']').next()?;
                    components = inner
                        .split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(|item| unquote(item).map(str::to_owned))
                        .collect::<Option<Vec<_>>>()?;
                }
                _ => {}
            }
        }
        Some(Self {
            channel: channel?,
            components,
        })
    }

    pub(crate) fn install_command(&self) -> String {
        let mut command = format!(
            "rustup toolchain install {} --profile minimal --no-self-update",
            self.channel
        );
        for component in &self.components {
            command.push_str(" --component ");
            command.push_str(component);
        }
        command
    }
}

pub(crate) const BOOTSTRAP: &str = "sh -lc 'set -eu; sudo apt-get update; sudo apt-get install -y rustup build-essential pkg-config'";

pub(crate) fn allows_bootstrap(command: &str) -> bool {
    command
        .strip_prefix(BOOTSTRAP.trim_end_matches('\''))
        .is_some_and(|tail| tail.starts_with("; rustup toolchain install "))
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

/// Whether the pinned toolchain is ready for the agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RustReadiness {
    /// No toolchain pin, or a working standalone Cargo installation.
    NotApplicable,
    Ready,
    Unavailable {
        reason: String,
    },
}

impl RustReadiness {
    /// Prompt section that tells the agent Rust builds cannot run.
    pub(crate) fn prompt_section(&self) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_toml_toolchain_file() {
        let pin = ToolchainPin::parse(
            "# pinned\n[toolchain]\nchannel = \"1.94.0\"\nprofile = \"minimal\"\ncomponents = [\"rustfmt\", \"clippy\"]\n",
        )
        .unwrap();
        assert_eq!(pin.channel, "1.94.0");
        assert_eq!(pin.components, ["rustfmt", "clippy"]);
        assert_eq!(
            pin.install_command(),
            "rustup toolchain install 1.94.0 --profile minimal --no-self-update --component rustfmt --component clippy"
        );
    }

    #[test]
    fn parses_multiline_components_and_ignores_other_tables() {
        let pin = ToolchainPin::parse(
            "[other]\nchannel = \"nope\"\n[toolchain]\nchannel = 'stable'\ncomponents = [\n  \"clippy\", # lint\n  \"rustfmt\",\n]\n",
        )
        .unwrap();
        assert_eq!(pin.channel, "stable");
        assert_eq!(pin.components, ["clippy", "rustfmt"]);
    }

    #[test]
    fn parses_the_legacy_toolchain_file() {
        let pin = ToolchainPin::parse("\n1.94.0\n").unwrap();
        assert_eq!(pin.channel, "1.94.0");
        assert!(pin.components.is_empty());
    }

    #[test]
    fn rejects_unsafe_or_missing_channels() {
        assert!(ToolchainPin::parse("[toolchain]\ncomponents = [\"clippy\"]\n").is_none());
        assert!(ToolchainPin::parse("1.94; rm -rf /\n").is_none());
        assert!(
            ToolchainPin::parse("[toolchain]\nchannel = \"1.94\"\ncomponents = [\"a b\"]\n")
                .is_none()
        );
    }

    #[test]
    fn reads_toml_before_legacy_and_skips_repositories_without_one() {
        let root = tempfile::tempdir().unwrap();
        assert!(ToolchainPin::read(root.path()).is_none());
        std::fs::write(root.path().join("rust-toolchain"), "1.80.0\n").unwrap();
        assert_eq!(ToolchainPin::read(root.path()).unwrap().channel, "1.80.0");
        std::fs::write(
            root.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.94.0\"\n",
        )
        .unwrap();
        assert_eq!(ToolchainPin::read(root.path()).unwrap().channel, "1.94.0");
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
}

#[cfg(test)]
mod bootstrap_policy_tests {
    use super::*;
    #[test]
    fn only_the_approved_rust_setup_prefix_enables_sandbox_bootstrap() {
        let gate = "sh -lc 'set -eu; sudo apt-get update; sudo apt-get install -y rustup build-essential pkg-config; rustup toolchain install 1.94 --profile minimal --component rustfmt --component clippy; cargo fmt --check'";
        assert!(allows_bootstrap(gate));
        assert!(!allows_bootstrap("cargo test --locked"));
        assert!(!allows_bootstrap(
            &gate.replace("pkg-config", "pkg-config extra")
        ));
        assert!(!allows_bootstrap(&format!("echo {gate}")));
        assert!(!BOOTSTRAP.contains("cargo fmt"));
    }
}
