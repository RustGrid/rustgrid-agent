use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};

use crate::config::{
    Config, DEFAULT_CLAUDE_TEMPLATE, DEFAULT_CLAUDE_VERSION, ExecutorConfig, first_login_config,
    parse_config, save_config, user_config_path, validate_claude_pins,
};

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
const TARGET_CPUS_PER_JOB: u16 = 4;
const TARGET_MEMORY_PER_JOB: u64 = 8 * GIB;
const CLAUDE_UNSET: &str =
    "not configured (executor.claude_template and executor.claude_version are unset)";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostResources {
    pub logical_cpus: u16,
    pub memory_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ResourcePlan {
    max_concurrency: usize,
    cpus_per_job: u16,
    memory_per_job_bytes: u64,
    capacity_cpus: u16,
    capacity_memory_bytes: u64,
}

/// What the command line asked of the Claude Code step.
#[derive(Clone, Debug, Default)]
pub struct ClaudeRequest {
    /// `Some(true)` configures Claude Code, `Some(false)` skips the step, and
    /// `None` asks on a terminal when it is not configured yet.
    pub configure: Option<bool>,
    pub template: Option<String>,
    pub version: Option<String>,
}

#[derive(Debug)]
enum ClaudeStep {
    Unchanged,
    Configured { template: String, version: String },
    Failed(anyhow::Error),
}

pub fn setup_config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .map_or_else(user_config_path, Ok)
}

pub fn run(path: &Path, requested_concurrency: Option<usize>, claude: ClaudeRequest) -> Result<()> {
    let resources = detect_host_resources()?;
    let (mut config, imported_from) = load_base_config(path)?;
    let recommended = recommended_concurrency(resources);
    let default = config
        .max_concurrency
        .clamp(1, maximum_concurrency(resources));
    let default = if path.is_file() || imported_from.is_some() {
        default
    } else {
        recommended
    };

    println!(
        "Detected {} logical CPUs and {} of RAM.",
        resources.logical_cpus,
        format_bytes(resources.memory_bytes)
    );
    let max_concurrency = match requested_concurrency {
        Some(value) => value,
        None if io::stdin().is_terminal() => {
            prompt_concurrency(default, maximum_concurrency(resources))?
        }
        None => recommended,
    };
    let plan = resource_plan(resources, max_concurrency)?;

    config.max_concurrency = plan.max_concurrency;
    let claude_pins = config
        .executor
        .claude_pins()
        .map(|(template, version)| (template.to_owned(), version.to_owned()));
    let sandbox_memory = format_mebibytes(plan.memory_per_job_bytes);
    config.executor = ExecutorConfig::production_for_host(
        plan.cpus_per_job,
        sandbox_memory.clone(),
        plan.capacity_cpus,
        format_mebibytes(plan.capacity_memory_bytes),
    );
    config.executor.set_claude_pins(claude_pins);
    let ExecutorConfig::DockerSandbox { command, .. } = &config.executor else {
        unreachable!("setup always configures a Docker Sandbox executor");
    };
    let sbx = command.clone();
    let step = claude_step(
        config.executor.claude_pins(),
        &claude,
        io::stdin().is_terminal(),
        &mut prompt_answer,
        |template, version| {
            println!("Checking that {template} starts and reports Claude Code {version}...");
            crate::executor::check_claude_template(
                &sbx,
                template,
                version,
                plan.cpus_per_job,
                &sandbox_memory,
            )
        },
    )?;
    let claude_failure = match step {
        ClaudeStep::Unchanged => None,
        ClaudeStep::Configured { template, version } => {
            config.executor.set_claude_pins(Some((template, version)));
            None
        }
        ClaudeStep::Failed(error) => Some(error),
    };
    if config.installation_id.is_none() {
        config.installation_id = Some(uuid::Uuid::new_v4().to_string());
    }
    config.validate()?;
    save_config(path, &config)?;

    if let Some(source) = imported_from {
        println!(
            "Imported existing worker settings from {}.",
            source.display()
        );
    }
    println!("\n[ complete] Configuration saved to {}", path.display());
    println!(
        "            {} concurrent jobs, each with {} CPU and {} RAM",
        plan.max_concurrency,
        plan.cpus_per_job,
        format_bytes(plan.memory_per_job_bytes)
    );
    match claude_readiness(&config.executor) {
        Ok(state) => println!("            Claude Code: {state}"),
        Err(missing) => println!(
            "            Claude Code: {missing}; to enable it run {}",
            claude_setup_command(path, plan.max_concurrency)
        ),
    }
    if let Some(error) = claude_failure {
        bail!(
            "Claude Code was not configured: {error:#}\nThe rest of the configuration was saved. Choose a template and version that match and run {} again.",
            claude_setup_command(path, plan.max_concurrency)
        );
    }
    if config.worker_id.is_some() {
        println!("\nNext: rustgrid-agent status\n      rustgrid-agent serve");
    } else {
        println!(
            "\nNext: rustgrid-agent login\n      rustgrid-agent status\n      rustgrid-agent serve"
        );
    }
    Ok(())
}

/// Decides the Claude Code pins. A configured worker keeps its pins unless
/// asked to change them; new pins are written only after `validate` started
/// a sandbox from the template and saw the version.
fn claude_step(
    current: Option<(&str, &str)>,
    request: &ClaudeRequest,
    interactive: bool,
    ask: &mut dyn FnMut(&str, &str) -> Result<String>,
    validate: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<ClaudeStep> {
    let explicit_pin = request.template.is_some() || request.version.is_some();
    let configure = match request.configure {
        Some(configure) => configure,
        None if explicit_pin => true,
        None if interactive && current.is_none() => {
            println!(
                "\nClaude Code runs need a sandbox template that embeds Claude Code. Setup can check one now; it starts a short-lived Docker Sandbox."
            );
            let answer = ask("Configure Claude Code runs? [Y/n]", "y")?;
            !answer.eq_ignore_ascii_case("n") && !answer.eq_ignore_ascii_case("no")
        }
        None => false,
    };
    if !configure {
        return Ok(ClaudeStep::Unchanged);
    }
    let (default_template, default_version) =
        current.unwrap_or((DEFAULT_CLAUDE_TEMPLATE, DEFAULT_CLAUDE_VERSION));
    let template = match &request.template {
        Some(template) => template.trim().to_owned(),
        None if interactive => ask(
            &format!("Claude Code template [{default_template}]"),
            default_template,
        )?,
        None => default_template.to_owned(),
    };
    let version = match &request.version {
        Some(version) => version.trim().to_owned(),
        None if interactive => ask(
            &format!("Claude Code version [{default_version}]"),
            default_version,
        )?,
        None => default_version.to_owned(),
    };
    if let Err(error) = validate_claude_pins(&template, &version) {
        return Ok(ClaudeStep::Failed(error));
    }
    Ok(match validate(&template, &version) {
        Ok(()) => ClaudeStep::Configured { template, version },
        Err(error) => ClaudeStep::Failed(error),
    })
}

/// Whether this executor can start Claude Code runs: `Ok` describes how,
/// `Err` says what is missing.
pub(crate) fn claude_readiness(executor: &ExecutorConfig) -> std::result::Result<String, String> {
    match executor {
        ExecutorConfig::DockerSandbox { .. } => match executor.claude_pins() {
            Some((template, version)) => validate_claude_pins(template, version)
                .map(|()| format!("ready (Claude Code {version} in {template})"))
                .map_err(|error| format!("{error:#}")),
            None => Err(CLAUDE_UNSET.to_owned()),
        },
        // Neither runs Claude Code in a Docker Sandbox, so neither needs a template.
        ExecutorConfig::Local | ExecutorConfig::DisposableVm { .. } => {
            Ok("ready (runs without a Docker Sandbox template)".to_owned())
        }
    }
}

/// The exact command that configures Claude Code for the configuration at
/// `path`, keeping its current concurrency.
pub(crate) fn claude_setup_command(path: &Path, max_concurrency: usize) -> String {
    let mut command = format!("rustgrid-agent setup --claude --max-concurrency {max_concurrency}");
    if user_config_path().ok().as_deref() != Some(path) {
        let path = path.display().to_string();
        let quoted = shlex::try_join([path.as_str()]).unwrap_or_else(|_| path.clone());
        command.push_str(&format!(" --config {quoted}"));
    }
    command
}

fn prompt_answer(question: &str, default: &str) -> Result<String> {
    print!("{question}: ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let value = input.trim();
    Ok(if value.is_empty() { default } else { value }.to_owned())
}

fn load_base_config(path: &Path) -> Result<(Config, Option<PathBuf>)> {
    match fs::read(path) {
        Ok(bytes) => return Ok((parse_config(path, &bytes)?, None)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    }

    let legacy = PathBuf::from(".rustgrid-agent.json");
    if path == user_config_path()?.as_path() && legacy != path && legacy.is_file() {
        let bytes =
            fs::read(&legacy).with_context(|| format!("could not read {}", legacy.display()))?;
        return Ok((parse_config(&legacy, &bytes)?, Some(legacy)));
    }
    Ok((first_login_config()?, None))
}

fn prompt_concurrency(default: usize, maximum: usize) -> Result<usize> {
    loop {
        print!("Concurrent jobs [{default}] (maximum {maximum}): ");
        io::stdout().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        let value = input.trim();
        if value.is_empty() {
            return Ok(default);
        }
        match value.parse::<usize>() {
            Ok(value) if (1..=maximum).contains(&value) => return Ok(value),
            _ => eprintln!("Enter a whole number between 1 and {maximum}."),
        }
    }
}

pub fn detect_host_resources() -> Result<HostResources> {
    let logical_cpus = std::thread::available_parallelism()
        .context("could not detect host CPU capacity")?
        .get()
        .try_into()
        .unwrap_or(u16::MAX);
    let memory_bytes = detect_memory_bytes()?;
    if memory_bytes < GIB {
        bail!("at least 1 GiB of host memory is required");
    }
    Ok(HostResources {
        logical_cpus,
        memory_bytes,
    })
}

#[cfg(target_os = "linux")]
fn detect_memory_bytes() -> Result<u64> {
    let meminfo = fs::read_to_string("/proc/meminfo").context("could not read /proc/meminfo")?;
    let kibibytes = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|value| value.split_whitespace().next())
        .context("/proc/meminfo does not contain MemTotal")?
        .parse::<u64>()
        .context("MemTotal is not numeric")?;
    kibibytes.checked_mul(1024).context("host memory overflow")
}

#[cfg(target_os = "macos")]
fn detect_memory_bytes() -> Result<u64> {
    // SAFETY: `sysconf` takes no pointers and these constants are provided by
    // the target's libc. Negative values are handled as errors below.
    let (pages, page_size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    if pages <= 0 || page_size <= 0 {
        bail!("could not detect host memory with sysconf");
    }
    (pages as u64)
        .checked_mul(page_size as u64)
        .context("host memory overflow")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn detect_memory_bytes() -> Result<u64> {
    bail!("automatic memory detection is supported on macOS and Linux")
}

fn maximum_concurrency(resources: HostResources) -> usize {
    usize::from(resources.logical_cpus)
        .min((resources.memory_bytes / GIB) as usize)
        .clamp(1, 100)
}

fn recommended_concurrency(resources: HostResources) -> usize {
    let by_cpu = usize::from(resources.logical_cpus / TARGET_CPUS_PER_JOB);
    let by_memory = (resources.memory_bytes / TARGET_MEMORY_PER_JOB) as usize;
    by_cpu.min(by_memory).clamp(1, 100)
}

fn resource_plan(resources: HostResources, max_concurrency: usize) -> Result<ResourcePlan> {
    if !(1..=maximum_concurrency(resources)).contains(&max_concurrency) {
        bail!(
            "this host can support at most {} concurrent jobs; choose a lower --max-concurrency value",
            maximum_concurrency(resources)
        );
    }
    let cpus_per_job =
        (resources.logical_cpus / max_concurrency as u16).clamp(1, TARGET_CPUS_PER_JOB);
    let memory_per_job_bytes =
        (resources.memory_bytes / max_concurrency as u64).min(TARGET_MEMORY_PER_JOB) / MIB * MIB;
    Ok(ResourcePlan {
        max_concurrency,
        cpus_per_job,
        memory_per_job_bytes,
        capacity_cpus: resources.logical_cpus.min(256),
        capacity_memory_bytes: resources.memory_bytes / MIB * MIB,
    })
}

fn format_mebibytes(bytes: u64) -> String {
    format!("{}m", bytes / MIB)
}

fn format_bytes(bytes: u64) -> String {
    if bytes.is_multiple_of(GIB) {
        format!("{} GiB", bytes / GIB)
    } else {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommends_four_balanced_jobs_on_a_sixteen_core_host() {
        let resources = HostResources {
            logical_cpus: 16,
            memory_bytes: 32 * GIB,
        };
        assert_eq!(recommended_concurrency(resources), 4);
        assert_eq!(
            resource_plan(resources, 4).unwrap(),
            ResourcePlan {
                max_concurrency: 4,
                cpus_per_job: 4,
                memory_per_job_bytes: 8 * GIB,
                capacity_cpus: 16,
                capacity_memory_bytes: 32 * GIB,
            }
        );
    }

    #[test]
    fn scales_each_sandbox_to_the_selected_concurrency() {
        let plan = resource_plan(
            HostResources {
                logical_cpus: 8,
                memory_bytes: 16 * GIB,
            },
            4,
        )
        .unwrap();
        assert_eq!(plan.cpus_per_job, 2);
        assert_eq!(plan.memory_per_job_bytes, 4 * GIB);
    }

    fn pinned(byte: char) -> String {
        format!(
            "docker.io/docker/sandbox-templates@sha256:{}",
            byte.to_string().repeat(64)
        )
    }

    fn no_prompt(question: &str, _default: &str) -> Result<String> {
        panic!("unexpected prompt: {question}")
    }

    fn no_sandbox(template: &str, _version: &str) -> Result<()> {
        panic!("unexpected sandbox check of {template}")
    }

    #[test]
    fn accepting_the_claude_step_validates_and_writes_the_proposed_pins() {
        let mut questions = Vec::new();
        // Pressing Enter at every prompt accepts the proposal.
        let mut ask = |question: &str, default: &str| -> Result<String> {
            questions.push(question.to_owned());
            Ok(default.to_owned())
        };
        let mut checked = None;
        let validate = |template: &str, version: &str| -> Result<()> {
            checked = Some((template.to_owned(), version.to_owned()));
            Ok(())
        };
        let step = claude_step(None, &ClaudeRequest::default(), true, &mut ask, validate).unwrap();
        assert_eq!(questions.len(), 3, "{questions:?}");
        let (template, version) = match step {
            ClaudeStep::Configured { template, version } => (template, version),
            other => panic!("expected Claude Code to be configured, got {other:?}"),
        };
        assert_eq!(template, DEFAULT_CLAUDE_TEMPLATE);
        assert_eq!(version, DEFAULT_CLAUDE_VERSION);
        assert_eq!(checked, Some((template, version)));
    }

    #[test]
    fn declining_the_claude_step_changes_nothing_and_starts_no_sandbox() {
        let mut ask = |_: &str, _: &str| -> Result<String> { Ok("n".to_owned()) };
        let request = ClaudeRequest::default();
        let step = claude_step(None, &request, true, &mut ask, no_sandbox).unwrap();
        assert!(matches!(step, ClaudeStep::Unchanged));

        // --no-claude
        let skipped = ClaudeRequest {
            configure: Some(false),
            ..ClaudeRequest::default()
        };
        let step = claude_step(None, &skipped, false, &mut no_prompt, no_sandbox).unwrap();
        assert!(matches!(step, ClaudeStep::Unchanged));

        // Unattended setup never starts a sandbox unless asked to.
        let unattended = ClaudeRequest::default();
        let step = claude_step(None, &unattended, false, &mut no_prompt, no_sandbox).unwrap();
        assert!(matches!(step, ClaudeStep::Unchanged));
    }

    #[test]
    fn a_configured_worker_keeps_its_claude_pins_without_asking() {
        let template = pinned('c');
        let current = Some((template.as_str(), "2.1.1"));
        let request = ClaudeRequest::default();
        let step = claude_step(current, &request, true, &mut no_prompt, no_sandbox).unwrap();
        assert!(matches!(step, ClaudeStep::Unchanged));
    }

    #[test]
    fn a_template_that_fails_validation_is_not_written() {
        let request = ClaudeRequest {
            configure: Some(true),
            template: Some(pinned('d')),
            version: Some("2.1.306".into()),
        };
        let mismatch = |_: &str, _: &str| -> Result<()> {
            bail!("Docker Sandbox has 2.1.200 (Claude Code), required 2.1.306 (Claude Code)")
        };
        let step = claude_step(None, &request, false, &mut no_prompt, mismatch).unwrap();
        let error = match step {
            ClaudeStep::Failed(error) => error,
            other => panic!("expected the validation failure, got {other:?}"),
        };
        assert!(error.to_string().contains("required 2.1.306"));

        // A mutable tag is refused before any sandbox starts.
        let request = ClaudeRequest {
            configure: Some(true),
            template: Some("docker/sandbox-templates:claude-code".into()),
            version: None,
        };
        let step = claude_step(None, &request, false, &mut no_prompt, no_sandbox).unwrap();
        assert!(matches!(step, ClaudeStep::Failed(error) if error.to_string().contains("sha256")));
    }

    #[test]
    fn claude_readiness_names_what_is_missing() {
        let mut executor = ExecutorConfig::production_for_host(4, "8g".into(), 4, "8g".into());
        let missing = claude_readiness(&executor).unwrap_err();
        assert!(missing.contains("executor.claude_template"), "{missing}");
        executor.set_claude_pins(Some((pinned('e'), "2.1.306".into())));
        assert!(claude_readiness(&executor).unwrap().starts_with("ready"));
        executor.set_claude_pins(Some(("claude:latest".into(), "2.1.306".into())));
        assert!(claude_readiness(&executor).is_err());
    }

    #[test]
    fn the_claude_fix_command_keeps_concurrency_and_names_a_custom_config() {
        let command = claude_setup_command(Path::new("/etc/rustgrid agent/agent.json"), 3);
        assert_eq!(
            shlex::split(&command).unwrap(),
            [
                "rustgrid-agent",
                "setup",
                "--claude",
                "--max-concurrency",
                "3",
                "--config",
                "/etc/rustgrid agent/agent.json"
            ]
        );
    }

    #[test]
    fn rejects_more_jobs_than_the_host_can_isolate() {
        let error = resource_plan(
            HostResources {
                logical_cpus: 2,
                memory_bytes: 2 * GIB,
            },
            3,
        )
        .unwrap_err();
        assert!(error.to_string().contains("at most 2"));
    }
}
