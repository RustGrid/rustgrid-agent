use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

use crate::{
    agent::AgentProvider,
    architecture::ArchitectureContext,
    config::RepoConfig,
    error::ManifestError,
    starting_point::{
        START_COMMIT_POLICY_KEY, StartingPoint, ensure_not_default_branch, is_full_commit,
    },
};

pub type ManifestResult<T> = std::result::Result<T, ManifestValidationError>;

#[derive(Debug)]
pub struct ManifestValidationError {
    pub kind: ManifestError,
    message: String,
    source: ManifestDiagnostic,
}

#[derive(Debug)]
struct ManifestDiagnostic(String);

impl std::fmt::Display for ManifestDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ManifestDiagnostic {}

impl ManifestValidationError {
    fn from_anyhow(kind: ManifestError, error: anyhow::Error) -> Self {
        let nested_kind = error
            .downcast_ref::<Self>()
            .map_or(kind, |failure| failure.kind);
        let message = error.to_string();
        Self {
            kind: nested_kind,
            message: message.clone(),
            source: ManifestDiagnostic(message),
        }
    }
}

impl std::fmt::Display for ManifestValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ManifestValidationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExecutionManifest {
    pub manifest_version: u32,
    pub run: ManifestRun,
    #[serde(default)]
    pub attachments: Vec<ManifestAttachment>,
    pub project_id: String,
    pub project_key: String,
    pub project_name: String,
    pub ticket_id: String,
    pub ticket_key: String,
    pub ticket_title: String,
    #[serde(default)]
    pub repository_id: u64,
    #[serde(default)]
    pub repository: String,
    #[serde(default)]
    pub clone_url: String,
    #[serde(default)]
    pub web_base_url: String,
    #[serde(default)]
    pub installation_id: u64,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub required_workflows: Vec<String>,
    #[serde(default)]
    pub required_permissions: serde_json::Value,
    pub execution_policy: serde_json::Value,
    pub execution_policy_sha256: String,
    /// The project's architecture contract; `None` when the project defines none.
    #[serde(default)]
    pub architecture: Option<ArchitectureContext>,
    /// The ticket's parent epic, blockers, dependents and siblings; `None`
    /// when RustGrid sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hierarchy: Option<crate::hierarchy::HierarchyContext>,
    /// Optional elastic time budget; absent keeps the worker's configured one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_budget: Option<crate::time_budget::TimeBudgetSpec>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ManifestRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_duration_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    pub id: String,
    pub ticket_id: String,
    #[serde(default)]
    pub input_prompt: String,
    #[serde(default = "default_attempt")]
    pub attempt: u32,
    #[serde(default)]
    pub metadata: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ManifestAttachment {
    pub id: String,
    pub ticket_id: String,
    pub filename: String,
    #[serde(default)]
    pub mime: Option<String>,
    pub media_family: String,
    #[serde(default)]
    pub size_bytes: Option<i64>,
    #[serde(default)]
    pub sha256: Option<String>,
    pub status: String,
    pub virus_status: String,
    #[serde(default)]
    pub variants: Vec<ManifestAttachmentVariant>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ManifestAttachmentVariant {
    pub kind: String,
    pub mime: String,
    pub ready: bool,
}

fn default_attempt() -> u32 {
    1
}

/// Worker heartbeat capability for consuming approved repository policies
/// and reporting their typed evidence (RUSTGRID-203 / AGENT-109).
pub const QUALITY_GATE_POLICY_CAPABILITY: &str = "quality_gate_policy";
/// Independently advertised: older policy-aware workers still wait for CI.
pub const LOCAL_GATES_ONLY_COMPLETION_CAPABILITY: &str = "local_gates_only_completion";

/// The signed run policy. Version 1 names its agent block `codex`; version 2
/// carries a provider-tagged `agent` block. Both normalize to [`AgentPolicy`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "WireExecutionPolicy", into = "WireExecutionPolicy")]
pub struct ExecutionPolicy {
    pub policy_version: u32,
    pub agent: AgentPolicy,
    pub quality_gates: Vec<QualityGatePolicy>,
    pub quality_gate_policy: Option<QualityGatePolicyProvenance>,
    pub timeout_seconds: u64,
    pub sandbox: SandboxPolicy,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentPolicy {
    pub provider: AgentProvider,
    pub command: Vec<String>,
    pub environment_allowlist: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_seconds: Option<u64>,
    /// How the agent runs (RUSTGRID-200). Absent is the CLI on the worker;
    /// a value this worker does not know fails the policy, so a run is never
    /// silently moved to another route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<AgentRuntime>,
    /// The `codex exec-server` command for the Agents API runtime, without
    /// `--remote` and `--environment-id`, which the worker adds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_server_command: Option<Vec<String>>,
    /// The exact Codex CLI a gateway Codex run needs for its route
    /// (AGENT-108). The worker runs a Codex reporting exactly this version
    /// or refuses the run before the agent starts; absent, it runs the
    /// command as before. See [`crate::codex_cli`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_version: Option<String>,
}

/// Where a signed Codex policy runs its model. `Cli` runs `codex exec` on the
/// worker; `AgentsApiSelfHosted` runs an OpenAI Agents API session whose
/// commands execute here through `codex exec-server`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRuntime {
    Cli,
    AgentsApiSelfHosted,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CodexPolicy {
    command: Vec<String>,
    environment_allowlist: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_timeout_seconds: Option<u64>,
}

#[derive(Deserialize, Serialize)]
struct WireExecutionPolicy {
    policy_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex: Option<CodexPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<AgentPolicy>,
    quality_gates: Vec<QualityGatePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quality_gate_policy: Option<QualityGatePolicyProvenance>,
    timeout_seconds: u64,
    sandbox: SandboxPolicy,
}

impl TryFrom<WireExecutionPolicy> for ExecutionPolicy {
    type Error = String;

    fn try_from(wire: WireExecutionPolicy) -> std::result::Result<Self, Self::Error> {
        let agent = match (wire.policy_version, wire.codex, wire.agent) {
            (1, Some(codex), None) => AgentPolicy {
                provider: AgentProvider::Codex,
                command: codex.command,
                environment_allowlist: codex.environment_allowlist,
                idle_timeout_seconds: codex.idle_timeout_seconds,
                runtime: None,
                exec_server_command: None,
                codex_version: None,
            },
            (2, None, Some(agent)) => agent,
            (1 | 2, _, _) => {
                return Err(
                    "execution policy v1 requires a codex block and v2 requires an agent block"
                        .into(),
                );
            }
            (version, _, _) => {
                return Err(format!("unsupported execution policy version {version}"));
            }
        };
        Ok(Self {
            policy_version: wire.policy_version,
            agent,
            quality_gates: wire.quality_gates,
            quality_gate_policy: wire.quality_gate_policy,
            timeout_seconds: wire.timeout_seconds,
            sandbox: wire.sandbox,
        })
    }
}

impl From<ExecutionPolicy> for WireExecutionPolicy {
    fn from(policy: ExecutionPolicy) -> Self {
        let (codex, agent) = if policy.policy_version == 1 {
            let agent = policy.agent;
            (
                Some(CodexPolicy {
                    command: agent.command,
                    environment_allowlist: agent.environment_allowlist,
                    idle_timeout_seconds: agent.idle_timeout_seconds,
                }),
                None,
            )
        } else {
            (None, Some(policy.agent))
        };
        Self {
            policy_version: policy.policy_version,
            codex,
            agent,
            quality_gates: policy.quality_gates,
            quality_gate_policy: policy.quality_gate_policy,
            timeout_seconds: policy.timeout_seconds,
            sandbox: policy.sandbox,
        }
    }
}

/// Run-completion authority in the signed repository approval. The default
/// preserves all previous workers' external-check behaviour.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionMode {
    #[default]
    GithubRequiredChecks,
    LocalGatesOnly,
}

impl CompletionMode {
    fn is_default(&self) -> bool {
        *self == Self::GithubRequiredChecks
    }
}

/// Repository policy provenance inside the hashed execution policy. The
/// repository-specific approval version is distinct from the wire protocol.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct QualityGatePolicyProvenance {
    pub source: String,
    pub version: i32,
    pub policy_sha256: String,
    pub repository_id: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tooling: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "CompletionMode::is_default")]
    pub completion_mode: CompletionMode,
}

impl QualityGatePolicyProvenance {
    pub(crate) fn needs_postgres(&self) -> bool {
        self.tooling.iter().any(|name| name == "postgres")
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct QualityGatePolicy {
    pub id: String,
    pub command: String,
    pub timeout_seconds: u64,
    pub required: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SandboxPolicy {
    pub mode: String,
    pub network_access: bool,
    pub writable_roots: Vec<String>,
    pub approval_policy: String,
}

impl ExecutionPolicy {
    /// Never infer local-only from an empty check list, failed CI, or a label.
    pub fn completion_mode(&self) -> CompletionMode {
        self.quality_gate_policy
            .as_ref()
            .map_or_else(CompletionMode::default, |policy| policy.completion_mode)
    }

    pub fn agent_idle_timeout(&self) -> std::time::Duration {
        self.agent_idle_timeout_for(false, std::time::Duration::from_secs(self.timeout_seconds))
    }

    /// Only the default idle threshold is longer for substantial coding.
    /// An explicit signed idle limit and the remaining session budget win.
    pub fn agent_idle_timeout_for(
        &self,
        long_coding_grace: bool,
        remaining: std::time::Duration,
    ) -> std::time::Duration {
        effective_agent_idle_timeout(
            self.agent.idle_timeout_seconds,
            self.timeout_seconds,
            long_coding_grace,
            remaining,
        )
    }

    pub fn requires_npm_registry(&self) -> bool {
        self.quality_gates
            .iter()
            .any(QualityGatePolicy::uses_js_package_manager)
    }
}

/// Compute an idle duration solely from numeric limits. Reporting callers
/// must pass only these scalar fields, not the command-bearing policy object.
pub(crate) fn effective_agent_idle_timeout(
    explicit_idle_seconds: Option<u64>,
    hard_timeout_seconds: u64,
    long_coding_grace: bool,
    remaining: std::time::Duration,
) -> std::time::Duration {
    let default_seconds = if long_coding_grace {
        crate::mission::LONG_CODING_GRACE.as_secs()
    } else {
        300
    };
    std::time::Duration::from_secs(
        explicit_idle_seconds
            .unwrap_or(default_seconds)
            .min(hard_timeout_seconds),
    )
    .min(remaining)
}

impl QualityGatePolicy {
    pub fn uses_js_package_manager(&self) -> bool {
        self.command.split_whitespace().any(|token| {
            let executable = token
                .trim_matches(|character: char| {
                    !character.is_ascii_alphanumeric()
                        && character != '-'
                        && character != '_'
                        && character != '/'
                })
                .rsplit('/')
                .next()
                .unwrap_or_default();
            matches!(executable, "npm" | "npx" | "pnpm" | "yarn" | "bun")
        })
    }

    /// A JS package-manager gate that runs in the repository root cannot apply to a
    /// repository without a root `package.json`; no coding change can make it pass.
    /// Gates that change directory may target a nested project and always apply.
    pub fn applies_to(&self, repo_root: &std::path::Path) -> bool {
        if !self.uses_js_package_manager() || repo_root.join("package.json").is_file() {
            return true;
        }
        self.command.split_whitespace().any(|token| {
            matches!(token, "cd" | "-C" | "--prefix" | "--dir" | "--cwd")
                || token.starts_with("--prefix=")
                || token.starts_with("--dir=")
                || token.starts_with("--cwd=")
        })
    }
}

impl ExecutionManifest {
    pub(crate) fn is_standard(&self) -> bool {
        crate::standard::selected(&self.execution_policy, &self.run.metadata)
    }

    pub fn fresh_start(&self) -> ManifestResult<bool> {
        self.fresh_start_impl().map_err(|error| {
            ManifestValidationError::from_anyhow(ManifestError::InvalidSignature, error)
        })
    }

    fn fresh_start_impl(&self) -> Result<bool> {
        match self.run.metadata.get("fresh_start") {
            None => Ok(false),
            Some(serde_json::Value::Bool(value)) => Ok(*value),
            Some(_) => bail!("execution manifest metadata.fresh_start must be a boolean"),
        }
    }

    pub fn resume_from_run_id(&self) -> ManifestResult<Option<&str>> {
        self.resume_from_run_id_impl().map_err(|error| {
            ManifestValidationError::from_anyhow(ManifestError::InvalidSignature, error)
        })
    }

    fn resume_from_run_id_impl(&self) -> Result<Option<&str>> {
        let Some(value) = self.run.metadata.get("resume_from_run_id") else {
            return Ok(None);
        };
        if self.fresh_start()? {
            bail!("execution manifest cannot combine fresh_start with resume_from_run_id");
        }
        let source_run_id = value
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .context("execution manifest metadata.resume_from_run_id must be a non-empty string")?;
        if self.run.attempt <= 1 {
            bail!("execution manifest cannot resume recovery work on the first attempt");
        }
        if source_run_id == self.run.id {
            bail!("execution manifest cannot resume a run from itself");
        }
        Ok(Some(source_run_id))
    }

    /// The server-controlled branch or patch the run starts from; `None` for a
    /// run that starts from the default branch.
    pub fn starting_point(&self) -> ManifestResult<Option<StartingPoint>> {
        self.starting_point_impl().map_err(|error| {
            ManifestValidationError::from_anyhow(ManifestError::InvalidSignature, error)
        })
    }

    /// The commit the run must start from (a guarded recovery's reviewed
    /// commit, ADD-689). RustGrid names it twice: in
    /// `execution_policy.start_commit`, which the policy hash covers, and in
    /// `metadata.starting_point.commit`. Both or neither, and the same
    /// commit, or the manifest is refused: a RustGrid release that predates
    /// start commits passes the metadata on but leaves the policy without
    /// it, and such a run must not start from the branch's head. `None` when
    /// neither names one.
    pub fn start_commit(&self) -> ManifestResult<Option<String>> {
        self.start_commit_impl().map_err(|error| {
            ManifestValidationError::from_anyhow(ManifestError::InvalidPolicy, error)
        })
    }

    fn start_commit_impl(&self) -> Result<Option<String>> {
        let policy = match self.execution_policy.get(START_COMMIT_POLICY_KEY) {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(commit)) if is_full_commit(commit) => {
                Some(commit.clone())
            }
            Some(_) => bail!(
                "execution policy {START_COMMIT_POLICY_KEY} must be a full lower-case commit id"
            ),
        };
        let starting_point = StartingPoint::from_metadata(&self.run.metadata)?;
        let pinned = starting_point
            .as_ref()
            .and_then(|start| start.commit.clone());
        match (policy, pinned) {
            (None, None) => Ok(None),
            (Some(policy), Some(pinned)) if policy == pinned => Ok(Some(policy)),
            (Some(policy), Some(pinned)) => bail!(
                "execution policy {START_COMMIT_POLICY_KEY} {policy} is not the run's pinned commit {pinned}"
            ),
            (None, Some(pinned)) => bail!(
                "the run is pinned to commit {pinned}, but its execution policy names no {START_COMMIT_POLICY_KEY}: the manifest was served or first read by a RustGrid release without start commits, and the run must not start from the branch's head"
            ),
            (Some(policy), None) => bail!(
                "execution policy {START_COMMIT_POLICY_KEY} {policy} needs a starting_point branch pinned to it"
            ),
        }
    }

    fn starting_point_impl(&self) -> Result<Option<StartingPoint>> {
        let Some(starting_point) = StartingPoint::from_metadata(&self.run.metadata)? else {
            return Ok(None);
        };
        if self.run.metadata.get("resume_from_run_id").is_some() {
            bail!("execution manifest cannot combine starting_point with resume_from_run_id");
        }
        if let Some(branch) = &starting_point.branch {
            if self.fresh_start()? {
                bail!("execution manifest cannot combine fresh_start with a starting_point branch");
            }
            ensure_not_default_branch(branch, self.default_branch.as_deref().unwrap_or("main"))?;
        }
        Ok(Some(starting_point))
    }

    pub fn validate(&self, run_id: &str, ticket_id: &str) -> ManifestResult<()> {
        self.validate_impl(run_id, ticket_id).map_err(|error| {
            ManifestValidationError::from_anyhow(ManifestError::InvalidSignature, error)
        })
    }

    fn validate_impl(&self, run_id: &str, ticket_id: &str) -> Result<()> {
        if self.manifest_version != 2 {
            bail!(
                "unsupported execution manifest version {}",
                self.manifest_version
            );
        }
        if self.run.id != run_id || self.run.ticket_id != ticket_id || self.ticket_id != ticket_id {
            bail!("execution manifest identity does not match the claimed run");
        }
        if self.run.attempt == 0 {
            bail!("execution manifest run attempt must be at least 1");
        }
        if !self.is_standard() && self.run.input_prompt.trim().is_empty() {
            bail!("execution manifest run input_prompt cannot be empty");
        }
        if self.attachments.len() > 100 {
            bail!("execution manifest contains too many attachments");
        }
        let mut attachment_ids = HashSet::new();
        for attachment in &self.attachments {
            if attachment.ticket_id != ticket_id
                || attachment.filename.trim().is_empty()
                || attachment.status != "ready"
                || attachment.virus_status != "clean"
            {
                bail!("execution manifest contains invalid attachment context");
            }
            if uuid::Uuid::parse_str(&attachment.id).is_err()
                || !attachment_ids.insert(&attachment.id)
            {
                bail!("execution manifest attachment IDs must be unique UUIDs");
            }
            if attachment.size_bytes.is_some_and(|size| size <= 0) {
                bail!("execution manifest attachment sizes must be positive");
            }
            if attachment.sha256.as_ref().is_some_and(|sha256| {
                sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) {
                bail!("execution manifest attachment sha256 must be hexadecimal");
            }
        }
        self.fresh_start()?;
        self.resume_from_run_id()?;
        self.starting_point()?;
        for (name, value) in [
            ("project_id", self.project_id.as_str()),
            ("project_key", self.project_key.as_str()),
            ("ticket_key", self.ticket_key.as_str()),
        ] {
            if value.trim().is_empty() {
                bail!("execution manifest field {name} cannot be empty");
            }
        }
        if self.is_standard() {
            if self.resume_from_run_id()?.is_some() || self.starting_point()?.is_some() {
                bail!("Standard builds cannot adopt repository work");
            }
        } else {
            self.validate_repository_binding()?;
        }
        let actual_hash = hex::encode(Sha256::digest(self.execution_policy.to_string().as_bytes()));
        if actual_hash != self.execution_policy_sha256 {
            bail!("execution policy hash does not match the manifest payload");
        }
        let policy = self.policy()?;
        policy.validate()?;
        if policy
            .quality_gate_policy
            .as_ref()
            .is_some_and(|approved| approved.repository_id != self.repository_id)
        {
            bail!("approved quality gate policy is for a different repository");
        }
        // A hosted admission pins both the repository and version. Under
        // legacy enforcement an older worker may have snapshotted legacy gates
        // despite the admission pin. The signed snapshot is authoritative;
        // never invent approved provenance for that legitimate legacy run.
        let metadata_pin = |key| self.run.metadata.get(key).filter(|v| !v.is_null());
        match (
            metadata_pin("quality_gate_policy_version"),
            metadata_pin("quality_gate_policy_repository_id"),
        ) {
            (None, None) => {}
            (Some(version), Some(repository)) => {
                let valid_version = version
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok())
                    .filter(|v| *v > 0);
                if valid_version.is_none()
                    || repository.as_u64() != Some(self.repository_id)
                    || policy
                        .quality_gate_policy
                        .as_ref()
                        .is_some_and(|approved| Some(approved.version) != valid_version)
                {
                    bail!(
                        "run's pinned quality gate policy does not match signed repository or provenance"
                    );
                }
            }
            _ => bail!("run's quality gate policy pin requires both version and repository"),
        }
        self.start_commit()?;
        if let Some(architecture) = &self.architecture {
            architecture
                .validate(run_id)
                .context("execution manifest contains an invalid architecture contract")?;
        }
        self.normalized_required_workflows()?;
        Ok(())
    }

    fn validate_repository_binding(&self) -> Result<()> {
        for (name, value) in [
            ("repository", self.repository.as_str()),
            ("clone_url", self.clone_url.as_str()),
            ("web_base_url", self.web_base_url.as_str()),
        ] {
            if value.trim().is_empty() {
                bail!("execution manifest field {name} cannot be empty");
            }
        }
        if self.repository_id == 0 || self.installation_id == 0 {
            bail!("execution manifest repository and installation IDs must be non-zero");
        }
        let web = validate_https_url("web_base_url", &self.web_base_url)?;
        let clone = validate_https_url("clone_url", &self.clone_url)?;
        if web.host_str() != clone.host_str() {
            bail!("execution manifest clone_url and web_base_url hosts must match");
        }
        self.repo_config()?;
        Ok(())
    }

    pub fn policy(&self) -> ManifestResult<ExecutionPolicy> {
        self.policy_impl().map_err(|error| {
            ManifestValidationError::from_anyhow(ManifestError::InvalidPolicy, error)
        })
    }

    fn policy_impl(&self) -> Result<ExecutionPolicy> {
        serde_json::from_value(self.execution_policy.clone())
            .context("execution manifest contains an invalid execution policy")
    }

    pub fn repo_config(&self) -> ManifestResult<RepoConfig> {
        self.repo_config_impl().map_err(|error| {
            ManifestValidationError::from_anyhow(ManifestError::InvalidSignature, error)
        })
    }

    fn repo_config_impl(&self) -> Result<RepoConfig> {
        let (owner, name) = self
            .repository
            .split_once('/')
            .context("execution manifest repository must be owner/name")?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            bail!("execution manifest repository must be owner/name");
        }
        Ok(RepoConfig {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    pub fn normalized_required_workflows(&self) -> ManifestResult<Vec<String>> {
        self.normalized_required_workflows_impl().map_err(|error| {
            ManifestValidationError::from_anyhow(ManifestError::InvalidPolicy, error)
        })
    }

    fn normalized_required_workflows_impl(&self) -> Result<Vec<String>> {
        let mut workflows = Vec::new();
        let mut seen = HashSet::new();
        for configured in &self.required_workflows {
            let expanded = serde_json::from_str::<Vec<String>>(configured)
                .ok()
                .filter(|_| configured.trim_start().starts_with('['))
                .unwrap_or_else(|| vec![configured.clone()]);
            for name in expanded {
                let name = name.trim();
                if name.is_empty() || name.len() > 200 {
                    bail!("required workflow names must contain 1 to 200 characters");
                }
                if seen.insert(name.to_owned()) {
                    workflows.push(name.to_owned());
                }
            }
        }
        if workflows.len() > 100 {
            bail!("execution manifest cannot require more than 100 workflows");
        }
        Ok(workflows)
    }
}

fn validate_https_url(name: &str, value: &str) -> Result<Url> {
    let url = Url::parse(value).with_context(|| format!("execution manifest {name} is invalid"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("execution manifest {name} must be an HTTPS URL without credentials");
    }
    Ok(url)
}

impl ExecutionPolicy {
    pub fn validate(&self) -> ManifestResult<()> {
        self.validate_impl().map_err(|error| {
            ManifestValidationError::from_anyhow(ManifestError::InvalidPolicy, error)
        })
    }

    fn validate_impl(&self) -> Result<()> {
        let agent = &self.agent;
        if !matches!(self.policy_version, 1 | 2)
            || (self.policy_version == 1 && agent.provider != AgentProvider::Codex)
            || !(1..=86_400).contains(&self.timeout_seconds)
            || agent.command.is_empty()
            || agent.command.len() > 256
            || self.quality_gates.len() > 100
            || agent.environment_allowlist.len() > 128
        {
            bail!("unsupported or incomplete execution policy");
        }
        if agent.command.iter().any(|value| value.trim().is_empty())
            || agent
                .idle_timeout_seconds
                .is_some_and(|seconds| seconds == 0 || seconds > self.timeout_seconds)
            || self.quality_gates.iter().any(|gate| {
                gate.id.trim().is_empty()
                    || gate.command.trim().is_empty()
                    || !(1..=86_400).contains(&gate.timeout_seconds)
            })
        {
            bail!("execution policy contains an empty command, gate id, or timeout");
        }
        if let Some(approved) = &self.quality_gate_policy {
            let mut ids = HashSet::new();
            if approved.source != "approved"
                || approved.version <= 0
                || approved.repository_id == 0
                || approved.policy_sha256.len() != 64
                || !approved
                    .policy_sha256
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                || self.timeout_seconds < 60
                || self.quality_gates.len() > 20
                || !self.quality_gates.iter().any(|gate| gate.required)
                || self.quality_gates.iter().any(|gate| {
                    gate.timeout_seconds < 30
                        || gate.command.chars().count() > 1024
                        || gate.command.chars().any(char::is_control)
                        || gate.id.len() > 64
                        || !gate
                            .id
                            .bytes()
                            .next()
                            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                        || !gate.id.bytes().all(|byte| {
                            byte.is_ascii_lowercase()
                                || byte.is_ascii_digit()
                                || matches!(byte, b'-' | b'_')
                        })
                        || !ids.insert(gate.id.as_str())
                        || matches!(
                            gate.id.as_str(),
                            "repository_gate" | "repository_gate_partial"
                        )
                        || gate.timeout_seconds > self.timeout_seconds
                        || (gate
                            .command
                            .contains(crate::repository_gate::CI_GATE_COMMAND)
                            && gate.timeout_seconds < 2700)
                })
            {
                bail!("invalid approved repository quality gate policy");
            }
            // Fail before dispatching the model if the worker has no known
            // provisioning contract for an approved tooling requirement.
            if approved.tooling.iter().any(|name| {
                !matches!(
                    name.as_str(),
                    "rust" | "node" | "python" | "go" | "postgres"
                )
            }) {
                bail!("approved quality gate policy requests unsupported worker tooling");
            }
        }
        self.validate_runtime()?;
        self.validate_codex_version()?;
        match agent.provider {
            AgentProvider::Codex => {
                validate_codex_command(&agent.command)?;
                if self.uses_model_gateway() {
                    validate_gateway_codex_command(&agent.command)?;
                }
            }
            AgentProvider::Claude => validate_claude_command(&agent.command)?,
            AgentProvider::Gemini => validate_gemini_command(&agent.command)?,
        }
        if agent
            .environment_allowlist
            .iter()
            .any(|name| is_sensitive_environment_name(name))
        {
            bail!("execution policy attempts to expose a protected credential variable");
        }
        if agent.provider == AgentProvider::Gemini
            && agent
                .environment_allowlist
                .iter()
                .any(|name| is_gemini_settings_environment_name(name))
        {
            bail!("Gemini execution policy may not pass GEMINI_*, GOOGLE_*, or sandbox variables");
        }
        if self.sandbox.mode != "workspace_write"
            || !self.sandbox.network_access
            || self.sandbox.approval_policy != "never"
            || self.sandbox.writable_roots != ["."]
        {
            bail!("execution sandbox policy is not enforceable by this worker");
        }
        Ok(())
    }

    /// Whether the agent reaches its model through the RustGrid model gateway
    /// with the tenant's provider key, instead of a credential held by the
    /// worker host. Every version 2 policy does: Claude Code always, and Codex
    /// when RustGrid signs it from its API-key model catalog. Version 1 Codex
    /// policies keep using the worker's own Codex login.
    pub fn uses_model_gateway(&self) -> bool {
        self.policy_version >= 2
    }

    /// Whether the run drives an OpenAI Agents API session with a
    /// self-hosted `codex exec-server` instead of running `codex exec`.
    pub fn uses_agents_api(&self) -> bool {
        self.agent.runtime == Some(AgentRuntime::AgentsApiSelfHosted)
    }

    /// The Codex CLI version this run's policy pins (AGENT-108), if any.
    pub fn pinned_codex_version(&self) -> Option<&str> {
        self.agent.codex_version.as_deref()
    }

    /// A pinned Codex CLI is an exact version on a version 2 Codex policy on
    /// the CLI runtime: the only policy that runs `codex exec` through the
    /// model gateway. Anything else fails the policy rather than run
    /// another CLI than the one named.
    fn validate_codex_version(&self) -> Result<()> {
        let Some(version) = self.pinned_codex_version() else {
            return Ok(());
        };
        if self.agent.provider != AgentProvider::Codex
            || !self.uses_model_gateway()
            || self.uses_agents_api()
            || !crate::codex_cli::is_exact_version(version)
        {
            bail!(
                "execution policy codex_version must be an exact Codex CLI version on a gateway Codex CLI policy"
            );
        }
        Ok(())
    }

    /// The Agents API runtime is a version 2 Codex policy with an
    /// exec-server command; the CLI runtime carries none.
    fn validate_runtime(&self) -> Result<()> {
        let exec_server = self.agent.exec_server_command.as_deref();
        if !self.uses_agents_api() {
            if exec_server.is_some() {
                bail!("execution policy names an exec-server command for the CLI runtime");
            }
            return Ok(());
        }
        let Some(command) = exec_server else {
            bail!("the Agents API runtime requires an exec-server command");
        };
        let program_is_codex = command.first().is_some_and(|program| {
            std::path::Path::new(program)
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                == Some("codex")
        });
        if self.policy_version != 2
            || self.agent.provider != AgentProvider::Codex
            || !program_is_codex
            || command.get(1).map(String::as_str) != Some("exec-server")
            || command.len() > 32
            || command.iter().any(|part| {
                let lower = part.to_ascii_lowercase();
                part.trim().is_empty()
                    || ["--remote", "--environment-id", "--listen", "--ws-"]
                        .iter()
                        .any(|flag| lower.starts_with(flag))
            })
        {
            bail!(
                "the Agents API runtime requires a version 2 Codex policy whose exec-server command is `codex exec-server` without connection flags"
            );
        }
        Ok(())
    }

    /// The hardened agent command line. The worker, not the signed policy, owns
    /// the sandbox, approval, and session-persistence flags for every provider.
    pub fn agent_args(
        &self,
        externally_isolated: bool,
        image_paths: &[std::path::PathBuf],
    ) -> Vec<String> {
        match self.agent.provider {
            AgentProvider::Codex => self.codex_args(externally_isolated, image_paths),
            AgentProvider::Claude => self.claude_args(externally_isolated),
            AgentProvider::Gemini => self.gemini_args(externally_isolated),
        }
    }

    fn codex_args(
        &self,
        externally_isolated: bool,
        image_paths: &[std::path::PathBuf],
    ) -> Vec<String> {
        let mut command = self.agent.command.clone();
        let insertion = command
            .iter()
            .position(|part| part == "-")
            .unwrap_or(command.len());
        command.splice(
            insertion..insertion,
            image_paths
                .iter()
                .flat_map(|path| ["--image".to_owned(), path.to_string_lossy().into_owned()]),
        );
        let insertion = command
            .iter()
            .position(|part| part == "-")
            .unwrap_or(command.len());
        command.splice(
            insertion..insertion,
            [
                "--sandbox".into(),
                if externally_isolated {
                    "danger-full-access".into()
                } else {
                    "workspace-write".into()
                },
            ],
        );
        let insertion = command
            .iter()
            .position(|part| part == "-")
            .unwrap_or(command.len());
        command.splice(
            insertion..insertion,
            ["-c".into(), "approval_policy=\"never\"".into()],
        );
        let insertion = command
            .iter()
            .position(|part| part == "-")
            .unwrap_or(command.len());
        if !command.iter().any(|part| part == "--ephemeral") {
            command.insert(insertion, "--ephemeral".into());
        }
        if externally_isolated && !self.uses_model_gateway() {
            // Docker Sandboxes inject the host-held ChatGPT OAuth credential through
            // an HTTPS proxy. Codex's WebSocket transport is not reliable through
            // that interception layer, while api.openai.com requires API-key scopes
            // that the OAuth credential intentionally does not have. Force the
            // OAuth-compatible HTTPS/SSE endpoint for Docker-isolated worker runs.
            for override_value in [
                "model_provider=\"rustgrid_chatgpt_http\"",
                "model_providers.rustgrid_chatgpt_http.name=\"RustGrid ChatGPT HTTP\"",
                "model_providers.rustgrid_chatgpt_http.base_url=\"https://chatgpt.com/backend-api/codex\"",
                "model_providers.rustgrid_chatgpt_http.wire_api=\"responses\"",
                "model_providers.rustgrid_chatgpt_http.requires_openai_auth=true",
                "model_providers.rustgrid_chatgpt_http.supports_websockets=false",
            ] {
                let insertion = command
                    .iter()
                    .position(|part| part == "-")
                    .unwrap_or(command.len());
                command.splice(insertion..insertion, ["-c".into(), override_value.into()]);
            }
        }
        command
    }

    /// Claude Code reads the prompt from stdin in print mode and streams
    /// `stream-json` events. Docker Sandboxes are the isolation boundary, so
    /// Claude bypasses its own permission prompts there, mirroring Codex's
    /// `danger-full-access`. Local development keeps Claude Code's OS sandbox
    /// with writes confined to the workspace, mirroring Codex `workspace-write`,
    /// and auto-approves sandboxed shell commands because nobody can answer a
    /// permission prompt.
    fn claude_args(&self, externally_isolated: bool) -> Vec<String> {
        let mut command = self.agent.command.clone();
        if !command.iter().any(|part| part == "-p" || part == "--print") {
            command.insert(1.min(command.len()), "--print".into());
        }
        if !command
            .iter()
            .any(|part| part == "--output-format" || part.starts_with("--output-format="))
        {
            command.extend(["--output-format".into(), "stream-json".into()]);
        }
        for flag in ["--verbose", "--no-session-persistence"] {
            if !command.iter().any(|part| part == flag) {
                command.push(flag.into());
            }
        }
        if externally_isolated {
            command.extend(["--permission-mode".into(), "bypassPermissions".into()]);
        } else {
            command.extend([
                "--permission-mode".into(),
                "acceptEdits".into(),
                "--settings".into(),
                CLAUDE_LOCAL_SANDBOX_SETTINGS.into(),
            ]);
        }
        command
    }

    /// Gemini CLI runs headless because the prompt arrives on stdin, and
    /// streams `stream-json` events. Docker Sandboxes are the isolation
    /// boundary, so it approves every tool there, mirroring Codex's
    /// `danger-full-access`. Local development auto-approves file edits only:
    /// a headless Gemini CLI refuses tools that would need a prompt, so it
    /// cannot run shell commands outside a sandbox.
    fn gemini_args(&self, externally_isolated: bool) -> Vec<String> {
        let mut command = self.agent.command.clone();
        if !command.iter().any(|part| {
            matches!(part.as_str(), "--output-format" | "-o")
                || part.starts_with("--output-format=")
        }) {
            command.extend(["--output-format".into(), "stream-json".into()]);
        }
        command.extend([
            "--approval-mode".into(),
            if externally_isolated {
                "yolo".into()
            } else {
                "auto_edit".into()
            },
        ]);
        command
    }
}

/// Claude Code settings for local (not externally isolated) execution: shell
/// commands run inside the OS sandbox with writes confined to the workspace and
/// no unsandboxed escape hatch.
const CLAUDE_LOCAL_SANDBOX_SETTINGS: &str = r#"{"sandbox":{"enabled":true,"autoAllowBashIfSandboxed":true,"allowUnsandboxedCommands":false}}"#;

fn validate_codex_command(command: &[String]) -> Result<()> {
    if command.iter().any(|value| {
        let lower = value.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "--sandbox"
                | "-s"
                | "--dangerously-bypass-approvals-and-sandbox"
                | "--dangerously-bypass-hook-trust"
        ) || lower.starts_with("--sandbox=")
            || lower.contains("approval_policy")
            || lower.contains("sandbox_mode")
    }) {
        bail!("execution policy contains an empty command, gate id, or timeout");
    }
    Ok(())
}

/// Name of the worker-owned Codex model provider that targets the gateway.
pub(crate) const CODEX_GATEWAY_PROVIDER: &str = "rustgrid_gateway";

/// The Codex config key that carries the gateway provider's base URL.
pub(crate) const CODEX_GATEWAY_BASE_URL_KEY: &str = "model_providers.rustgrid_gateway.base_url";

/// Variable that carries the run-scoped gateway token to the Codex process
/// only. `RUSTGRID_*` names are stripped from every other child process.
pub(crate) const CODEX_GATEWAY_TOKEN_ENV: &str = "RUSTGRID_MODEL_GATEWAY_TOKEN";

/// Codex settings a session through the xAI gateway turns off. xAI's
/// Responses API takes only function and web-search tools: Codex sends its
/// sub-agent tools as a `namespace` tool, which xAI does not take, and its
/// cached-only web search would run live (billed per source) on xAI.
const XAI_CODEX_OVERRIDES: [&str; 2] = ["features.multi_agent=false", "web_search=\"disabled\""];

/// Points one Codex session at the RustGrid model gateway. Codex sends OpenAI
/// Responses requests to `<base_url>/v1/responses` with the run-scoped token
/// as its bearer key, and runs the token's model when the signed command names
/// none (the gateway rejects every other model). A session through the xAI
/// gateway (`…/agent-gateway/xai`) also gets [`XAI_CODEX_OVERRIDES`].
pub(crate) fn codex_gateway_args(args: &[String], base_url: &str, model: &str) -> Vec<String> {
    let mut command = args.to_vec();
    let base_url = format!("{}/v1", base_url.trim_end_matches('/'));
    let mut additions = Vec::new();
    let names_model = command
        .iter()
        .any(|part| matches!(part.as_str(), "--model" | "-m") || part.starts_with("--model="));
    if !names_model {
        additions.extend(["--model".to_owned(), model.to_owned()]);
    }
    let provider = CODEX_GATEWAY_PROVIDER;
    for override_value in [
        format!("model_provider=\"{provider}\""),
        format!("model_providers.{provider}.name=\"RustGrid model gateway\""),
        format!("model_providers.{provider}.base_url=\"{base_url}\""),
        format!("model_providers.{provider}.env_key=\"{CODEX_GATEWAY_TOKEN_ENV}\""),
        format!("model_providers.{provider}.wire_api=\"responses\""),
        format!("model_providers.{provider}.requires_openai_auth=false"),
        format!("model_providers.{provider}.supports_websockets=false"),
    ] {
        additions.extend(["-c".to_owned(), override_value]);
    }
    if crate::agent::gateway_vendor_of_base_url(&base_url) == Some("xai") {
        for override_value in XAI_CODEX_OVERRIDES {
            additions.extend(["-c".to_owned(), override_value.to_owned()]);
        }
    }
    let insertion = command
        .iter()
        .position(|part| part == "-")
        .unwrap_or(command.len());
    command.splice(insertion..insertion, additions);
    command
}

/// A gateway-backed Codex policy must leave the model provider to the worker:
/// it rejects provider, profile, local-model, and endpoint overrides that
/// would route the session around the gateway.
fn validate_gateway_codex_command(command: &[String]) -> Result<()> {
    let executable = std::path::Path::new(&command[0])
        .file_name()
        .and_then(|name| name.to_str());
    if executable != Some(AgentProvider::Codex.executable()) {
        bail!("Codex execution policy must invoke the codex executable");
    }
    for argument in &command[1..] {
        let lower = argument.to_ascii_lowercase();
        let flag = lower
            .split_once('=')
            .map_or(lower.as_str(), |(flag, _)| flag);
        if matches!(flag, "--profile" | "-p" | "--oss" | "--local-provider")
            || lower.contains("model_provider")
            || lower.contains("base_url")
            || lower.contains("profile")
        {
            bail!("Codex gateway policy contains a worker-owned model provider setting: {flag}");
        }
    }
    Ok(())
}

/// Rejects Claude Code flags that would widen permissions, load host or
/// caller-controlled configuration, resume another session, or change the
/// stream format the worker parses.
fn validate_claude_command(command: &[String]) -> Result<()> {
    let executable = std::path::Path::new(&command[0])
        .file_name()
        .and_then(|name| name.to_str());
    if executable != Some(AgentProvider::Claude.executable()) {
        bail!("Claude execution policy must invoke the claude executable");
    }
    let mut arguments = command[1..].iter().peekable();
    while let Some(argument) = arguments.next() {
        let lower = argument.to_ascii_lowercase();
        let (flag, inline_value) = match lower.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (lower.as_str(), None),
        };
        let forbidden = matches!(
            flag,
            "--dangerously-skip-permissions"
                | "--allow-dangerously-skip-permissions"
                | "--permission-mode"
                | "--permission-prompt-tool"
                | "--settings"
                | "--setting-sources"
                | "--allowedtools"
                | "--allowed-tools"
                | "--add-dir"
                | "--mcp-config"
                | "--plugin-dir"
                | "--plugin-url"
                | "--agent"
                | "--agents"
                | "--resume"
                | "-r"
                | "--continue"
                | "-c"
                | "--fork-session"
                | "--session-id"
                | "--from-pr"
                | "--teleport"
                | "--remote-control"
                | "--cloud"
                | "--environment"
                | "--bg"
                | "--background"
                | "--worktree"
                | "-w"
                | "--tmux"
                | "--ide"
                | "--chrome"
                | "--input-format"
                | "--fallback-model"
        );
        if forbidden {
            bail!("Claude execution policy contains a worker-owned or unsafe flag: {flag}");
        }
        if flag == "--output-format" {
            let value = inline_value
                .map(str::to_owned)
                .or_else(|| arguments.next().map(|value| value.to_ascii_lowercase()));
            if value.as_deref() != Some("stream-json") {
                bail!("Claude execution policy must use --output-format stream-json");
            }
        }
    }
    Ok(())
}

/// Gemini CLI subcommands, which do not run a session.
const GEMINI_SUBCOMMANDS: [&str; 10] = [
    "mcp",
    "extensions",
    "extension",
    "skills",
    "skill",
    "hooks",
    "hook",
    "gemma",
    "models",
    "model",
];

/// Rejects Gemini CLI flags that would widen permissions, load extra policy,
/// extensions, or directories, resume or switch sessions, run interactively,
/// or change the stream format the worker parses. The worker owns the
/// approval mode and the workspace trust.
fn validate_gemini_command(command: &[String]) -> Result<()> {
    let executable = std::path::Path::new(&command[0])
        .file_name()
        .and_then(|name| name.to_str());
    if executable != Some(AgentProvider::Gemini.executable()) {
        bail!("Gemini execution policy must invoke the gemini executable");
    }
    if command
        .get(1)
        .is_some_and(|first| GEMINI_SUBCOMMANDS.contains(&first.as_str()))
    {
        bail!("Gemini execution policy must run a session, not a gemini subcommand");
    }
    let mut arguments = command[1..].iter();
    while let Some(argument) = arguments.next() {
        let (flag, inline_value) = match argument.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (argument.as_str(), None),
        };
        let forbidden = matches!(
            flag,
            "-y" | "--yolo"
                | "--approval-mode"
                | "-s"
                | "--sandbox"
                | "--sandbox-image"
                | "--proxy"
                | "-e"
                | "--extensions"
                | "-l"
                | "--list-extensions"
                | "--list-models"
                | "--policy"
                | "--admin-policy"
                | "--acp"
                | "--experimental-acp"
                | "--allowed-mcp-server-names"
                | "--allowed-tools"
                | "-r"
                | "--resume"
                | "--session-file"
                | "--session-id"
                | "--list-sessions"
                | "--delete-session"
                | "--include-directories"
                | "-i"
                | "--prompt-interactive"
                | "-w"
                | "--worktree"
                | "--skip-trust"
                | "--raw-output"
                | "--accept-raw-output-risk"
                | "-d"
                | "--debug"
        );
        if forbidden {
            bail!("Gemini execution policy contains a worker-owned or unsafe flag: {flag}");
        }
        if matches!(flag, "--output-format" | "-o") {
            let value = inline_value.or_else(|| arguments.next().map(String::as_str));
            if value != Some("stream-json") {
                bail!("Gemini execution policy must use --output-format stream-json");
            }
        }
    }
    Ok(())
}

/// Variables that route Gemini CLI around the gateway, select another auth
/// method, or start its own sandbox. The worker sets the ones a run needs.
fn is_gemini_settings_environment_name(name: &str) -> bool {
    let normalized = name.trim().to_ascii_uppercase();
    normalized.starts_with("GEMINI_")
        || normalized.starts_with("GOOGLE_")
        || normalized == "SANDBOX"
        || normalized == "SEATBELT_PROFILE"
}

pub(crate) fn is_sensitive_environment_name(name: &str) -> bool {
    let normalized = name.trim().to_ascii_uppercase();
    normalized == "SSH_AUTH_SOCK"
        || normalized.contains("TOKEN")
        || normalized.contains("SECRET")
        || normalized.contains("PASSWORD")
        || normalized.contains("CREDENTIAL")
        || normalized.contains("PRIVATE_KEY")
        || normalized.contains("API_KEY")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(command: &str) -> QualityGatePolicy {
        QualityGatePolicy {
            id: "gate-1".into(),
            command: command.into(),
            timeout_seconds: 60,
            required: true,
        }
    }

    #[test]
    fn js_gates_do_not_apply_to_a_repository_without_package_json() {
        let repo = tempfile::tempdir().unwrap();

        for command in ["npm ci --maxsockets=1", "npm test", "npx tsc", "yarn build"] {
            assert!(!gate(command).applies_to(repo.path()), "{command}");
        }
        assert!(gate("cargo test").applies_to(repo.path()));
        assert!(gate("cd web && npm ci").applies_to(repo.path()));
        assert!(gate("npm --prefix web test").applies_to(repo.path()));

        std::fs::write(repo.path().join("package.json"), "{}").unwrap();
        assert!(gate("npm test").applies_to(repo.path()));
    }

    fn manifest() -> ExecutionManifest {
        ExecutionManifest {
            manifest_version: 2,
            run: ManifestRun {
                maximum_duration_seconds: None,
                started_at: None,
                id: "run-1".into(),
                ticket_id: "ticket-1".into(),
                input_prompt: "Implement the ticket.".into(),
                attempt: 1,
                metadata: serde_json::json!({}),
            },
            attachments: vec![],
            project_id: "project-1".into(),
            project_key: "RG".into(),
            project_name: "RustGrid".into(),
            ticket_id: "ticket-1".into(),
            ticket_key: "RG-1".into(),
            ticket_title: "Task".into(),
            repository_id: 7,
            repository: "RustGrid/agent".into(),
            clone_url: "https://github.com/RustGrid/agent.git".into(),
            web_base_url: "https://github.com".into(),
            installation_id: 42,
            default_branch: Some("main".into()),
            required_workflows: vec![],
            required_permissions: serde_json::json!({}),
            execution_policy: serde_json::json!({
                "policy_version": 1,
                "codex": {"command": ["codex", "exec", "--json"], "environment_allowlist": ["PATH", "HOME"]},
                "quality_gates": [{"id":"gate-1","command":"cargo test","timeout_seconds":900,"required":true}],
                "timeout_seconds": 3600,
                "sandbox": {"mode":"workspace_write","network_access":true,"writable_roots":["."],"approval_policy":"never"}
            }),
            execution_policy_sha256: String::new(),
            architecture: None,
            hierarchy: None,
            time_budget: None,
        }
    }

    #[test]
    fn validates_claim_identity_and_version() {
        let mut valid = manifest();
        valid.execution_policy_sha256 = hex::encode(Sha256::digest(
            valid.execution_policy.to_string().as_bytes(),
        ));
        assert!(valid.validate("run-1", "ticket-1").is_ok());
        assert!(valid.validate("different", "ticket-1").is_err());
        let mut future = manifest();
        future.manifest_version = 3;
        assert!(future.validate("run-1", "ticket-1").is_err());
    }

    #[test]
    fn approved_repository_policy_is_hashed_preserved_and_repository_bound() {
        let mut run = manifest();
        let approved = serde_json::json!({"source":"approved", "version":3,
            "policy_sha256":"a".repeat(64), "repository_id":7,
            "tooling":["rust", "postgres"], "required_checks":["CI"]});
        run.execution_policy["quality_gate_policy"] = approved.clone();
        let hash = |run: &mut ExecutionManifest| {
            run.execution_policy_sha256 =
                hex::encode(Sha256::digest(run.execution_policy.to_string().as_bytes()));
        };
        hash(&mut run);
        assert!(run.validate("run-1", "ticket-1").is_ok());
        run.run.metadata["quality_gate_policy_version"] = serde_json::json!(3);
        run.run.metadata["quality_gate_policy_repository_id"] = serde_json::json!(7);
        assert!(run.validate("run-1", "ticket-1").is_ok());
        run.run.metadata["quality_gate_policy_version"] = serde_json::json!(2);
        assert!(run.validate("run-1", "ticket-1").is_err());
        run.run.metadata["quality_gate_policy_version"] = serde_json::json!(3);
        let policy = run.policy().unwrap();
        assert!(
            policy
                .quality_gate_policy
                .as_ref()
                .unwrap()
                .needs_postgres()
        );
        assert_eq!(
            serde_json::to_value(policy).unwrap()["quality_gate_policy"],
            approved
        );
        // Changing approval after the hash was issued is not accepted.
        run.execution_policy["quality_gate_policy"]["version"] = serde_json::json!(4);
        assert!(run.validate("run-1", "ticket-1").is_err());
        hash(&mut run);
        run.run.metadata["quality_gate_policy_version"] = serde_json::json!(4);
        assert!(run.validate("run-1", "ticket-1").is_ok());
        run.repository_id = 8;
        assert!(run.validate("run-1", "ticket-1").is_err());
        let legacy = manifest().policy().unwrap();
        assert!(
            serde_json::to_value(legacy)
                .unwrap()
                .get("quality_gate_policy")
                .is_none()
        );
    }

    #[test]
    fn local_only_completion_is_explicit_and_covered_by_the_signed_policy() {
        let mut run = manifest();
        run.required_workflows = vec!["CI".into()];
        run.execution_policy["quality_gate_policy"] = serde_json::json!({
            "source":"approved", "version":3, "policy_sha256":"a".repeat(64),
            "repository_id":7, "tooling":[], "required_checks":[]
        });
        let hash = |run: &mut ExecutionManifest| {
            run.execution_policy_sha256 =
                hex::encode(Sha256::digest(run.execution_policy.to_string().as_bytes()));
        };
        hash(&mut run);
        assert!(run.validate("run-1", "ticket-1").is_ok());
        assert_eq!(
            run.policy().unwrap().completion_mode(),
            CompletionMode::GithubRequiredChecks
        );
        run.execution_policy["quality_gate_policy"]["completion_mode"] =
            serde_json::json!("local_gates_only");
        assert!(run.validate("run-1", "ticket-1").is_err());
        hash(&mut run);
        assert!(run.validate("run-1", "ticket-1").is_ok());
        assert_eq!(
            run.policy().unwrap().completion_mode(),
            CompletionMode::LocalGatesOnly
        );
        run.execution_policy["quality_gates"][0]["required"] = serde_json::json!(false);
        hash(&mut run);
        assert!(run.validate("run-1", "ticket-1").is_err());
        run.execution_policy["quality_gates"][0]["required"] = serde_json::json!(true);
        run.execution_policy["quality_gate_policy"]["completion_mode"] =
            serde_json::json!("unknown");
        hash(&mut run);
        assert!(run.validate("run-1", "ticket-1").is_err());
    }

    #[test]
    fn backend_null_legacy_pin_and_complete_admission_pin_are_compatible() {
        let mut run = manifest();
        run.run.metadata = serde_json::json!({"quality_gate_policy_version": null});
        run.execution_policy_sha256 =
            hex::encode(Sha256::digest(run.execution_policy.to_string().as_bytes()));
        assert!(run.validate("run-1", "ticket-1").is_ok());
        assert!(run.policy().unwrap().quality_gate_policy.is_none());
        // Backend may sign a legacy snapshot for an older worker under
        // legacy enforcement even when the hosted admission pinned a policy.
        run.run.metadata = serde_json::json!({"quality_gate_policy_version": 3, "quality_gate_policy_repository_id": 7});
        assert!(run.validate("run-1", "ticket-1").is_ok());
        assert!(run.policy().unwrap().quality_gate_policy.is_none());
        run.run.metadata["quality_gate_policy_repository_id"] = serde_json::json!(8);
        assert!(run.validate("run-1", "ticket-1").is_err());
        run.run.metadata["quality_gate_policy_repository_id"] = serde_json::Value::Null;
        for malformed_or_unmatched in [
            serde_json::json!(1),
            serde_json::json!(0),
            serde_json::json!("1"),
            serde_json::json!(-1),
            serde_json::json!(1.5),
        ] {
            run.run.metadata["quality_gate_policy_version"] = malformed_or_unmatched;
            assert!(run.validate("run-1", "ticket-1").is_err());
        }
    }

    #[test]
    fn approved_policy_refuses_invalid_or_unsupported_prerequisites_and_budget() {
        let mut run = manifest();
        run.execution_policy["quality_gate_policy"] = serde_json::json!({
            "source":"approved", "version":1, "policy_sha256":"a".repeat(64), "repository_id":7,
            "tooling":["rust"]});
        let valid = run.policy().unwrap();
        assert!(valid.validate().is_ok());
        let mut unsupported = valid.clone();
        unsupported
            .quality_gate_policy
            .as_mut()
            .unwrap()
            .tooling
            .push("unsupported-tool".to_owned());
        assert!(unsupported.validate().is_err());
        let mut gate = valid.clone();
        gate.quality_gates[0].command = "cargo xtask ci-gate".to_owned();
        assert!(gate.validate().is_err());
        gate.quality_gates[0].timeout_seconds = 2700;
        assert!(gate.validate().is_ok());
        gate.quality_gates[0].required = false;
        assert!(gate.validate().is_err());
    }

    #[test]
    fn accepts_only_explicit_later_attempt_recovery_lineage() {
        let mut retry = manifest();
        retry.run.attempt = 2;
        retry.run.metadata = serde_json::json!({"resume_from_run_id": "run-previous"});
        assert_eq!(retry.resume_from_run_id().unwrap(), Some("run-previous"));

        retry.run.attempt = 1;
        assert!(retry.resume_from_run_id().is_err());
        retry.run.attempt = 2;
        retry.run.metadata = serde_json::json!({"resume_from_run_id": "run-1"});
        assert!(retry.resume_from_run_id().is_err());
        retry.run.metadata = serde_json::json!({"resume_from_run_id": 7});
        assert!(retry.resume_from_run_id().is_err());
    }

    #[test]
    fn validates_fresh_start_metadata_and_rejects_recovery_lineage() {
        let mut fresh = manifest();
        fresh.run.attempt = 2;
        fresh.run.metadata = serde_json::json!({"fresh_start": true});
        assert!(fresh.fresh_start().unwrap());
        assert_eq!(fresh.resume_from_run_id().unwrap(), None);

        fresh.run.metadata = serde_json::json!({"fresh_start": "yes"});
        assert!(fresh.fresh_start().is_err());

        fresh.run.metadata = serde_json::json!({
            "fresh_start": true,
            "resume_from_run_id": "run-previous"
        });
        assert!(fresh.resume_from_run_id().is_err());
    }

    #[test]
    fn reads_the_start_commit_from_the_hashed_policy() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let mut run = manifest();
        let hashed = |run: &mut ExecutionManifest| {
            run.execution_policy_sha256 =
                hex::encode(Sha256::digest(run.execution_policy.to_string().as_bytes()));
        };
        run.run.metadata = serde_json::json!({"starting_point": {"branch": "agent/rg-1-fix"}});
        hashed(&mut run);
        // An unpinned run is unchanged.
        assert_eq!(run.start_commit().unwrap(), None);
        assert!(run.validate("run-1", "ticket-1").is_ok());

        // As this RustGrid serves a pinned run: both places, one commit.
        run.run.metadata = serde_json::json!({"starting_point": {
            "branch": "agent/rg-1-fix", "commit": commit
        }});
        run.execution_policy["start_commit"] = serde_json::json!(commit);
        // The hash covers it: a start commit added after hashing is refused.
        assert!(run.validate("run-1", "ticket-1").is_err());
        hashed(&mut run);
        assert!(run.validate("run-1", "ticket-1").is_ok());
        assert_eq!(run.start_commit().unwrap().as_deref(), Some(commit));

        // A later read by a RustGrid release that predates start commits
        // serializes the policy without the key but keeps the stored hash.
        let snapshot_hash = run.execution_policy_sha256.clone();
        run.execution_policy
            .as_object_mut()
            .unwrap()
            .remove("start_commit");
        run.execution_policy_sha256 = snapshot_hash;
        assert!(run.validate("run-1", "ticket-1").is_err());
        // The first read by such a release hashes a policy without it.
        hashed(&mut run);
        let error = run.validate("run-1", "ticket-1").unwrap_err();
        assert_eq!(error.kind, ManifestError::InvalidPolicy);
        assert!(run.start_commit().unwrap_err().to_string().contains(commit));

        let other = "1123456789abcdef0123456789abcdef01234567";
        for (policy, metadata) in [
            // The two names disagree.
            (
                serde_json::json!(other),
                serde_json::json!({"starting_point": {"branch": "agent/rg-1-fix", "commit": commit}}),
            ),
            // A policy commit without the metadata pin.
            (
                serde_json::json!(commit),
                serde_json::json!({"starting_point": {"branch": "agent/rg-1-fix"}}),
            ),
            (serde_json::json!(commit), serde_json::json!({})),
            // Malformed commits.
            (
                serde_json::json!(commit.to_ascii_uppercase()),
                serde_json::json!({"starting_point": {"branch": "agent/rg-1-fix", "commit": commit}}),
            ),
            (serde_json::json!(7), serde_json::json!({})),
            (
                serde_json::Value::Null,
                serde_json::json!({"starting_point": {"branch": "agent/rg-1-fix", "commit": &commit[..39]}}),
            ),
            // A pin needs a branch.
            (
                serde_json::json!(commit),
                serde_json::json!({"starting_point": {
                    "patch_attachment_id": "7f1c2a0e-3b4d-4c5e-8f60-718293a4b5c6",
                    "commit": commit
                }}),
            ),
        ] {
            run.execution_policy["start_commit"] = policy.clone();
            run.run.metadata = metadata.clone();
            hashed(&mut run);
            assert!(
                run.validate("run-1", "ticket-1").is_err(),
                "{policy} {metadata}"
            );
        }
    }

    #[test]
    fn reads_and_validates_the_starting_point() {
        let mut run = manifest();
        run.execution_policy_sha256 =
            hex::encode(Sha256::digest(run.execution_policy.to_string().as_bytes()));
        assert_eq!(run.starting_point().unwrap(), None);

        run.run.metadata = serde_json::json!({"starting_point": {
            "branch": "agent/rg-1-fix",
            "patch_attachment_id": "7f1c2a0e-3b4d-4c5e-8f60-718293a4b5c6"
        }});
        let starting_point = run.starting_point().unwrap().unwrap();
        assert_eq!(starting_point.branch.as_deref(), Some("agent/rg-1-fix"));
        assert!(run.validate("run-1", "ticket-1").is_ok());

        for metadata in [
            serde_json::json!({"starting_point": {"branch": "agent/x", "base": "main"}}),
            serde_json::json!({"starting_point": {"branch": "main"}}),
            serde_json::json!({"starting_point": {"patch_attachment_id": "attachment-1"}}),
            serde_json::json!({"starting_point": {"branch": "agent/x"}, "fresh_start": true}),
        ] {
            run.run.metadata = metadata.clone();
            assert!(run.starting_point().is_err(), "{metadata}");
            assert!(run.validate("run-1", "ticket-1").is_err(), "{metadata}");
        }

        run.run.attempt = 2;
        run.run.metadata = serde_json::json!({
            "starting_point": {"branch": "agent/x"},
            "resume_from_run_id": "run-previous"
        });
        assert!(run.starting_point().is_err());

        // A fresh start may still begin from a patch.
        run.run.metadata = serde_json::json!({
            "starting_point": {"patch_attachment_id": "7f1c2a0e-3b4d-4c5e-8f60-718293a4b5c6"},
            "fresh_start": true
        });
        assert!(run.starting_point().unwrap().is_some());
    }

    #[test]
    fn detects_npm_family_registry_requirements_from_signed_gates() {
        let mut policy = manifest().policy().unwrap();
        assert!(!policy.requires_npm_registry());

        policy.quality_gates[0].command = "npm ci && npm test".into();
        assert!(policy.requires_npm_registry());

        policy.quality_gates[0].command = "/usr/local/bin/pnpm test".into();
        assert!(policy.requires_npm_registry());
    }

    #[test]
    fn substantial_default_idle_is_hour_but_signed_limits_and_remaining_win() {
        use std::time::Duration;
        let mut policy = manifest().policy().unwrap();
        policy.timeout_seconds = 12_600;
        assert_eq!(
            policy.agent_idle_timeout_for(true, Duration::from_secs(12_600)),
            Duration::from_secs(3600)
        );
        assert_eq!(
            policy.agent_idle_timeout_for(false, Duration::from_secs(12_600)),
            Duration::from_secs(300)
        );
        assert_eq!(
            policy.agent_idle_timeout_for(true, Duration::from_secs(17)),
            Duration::from_secs(17)
        );
        policy.agent.idle_timeout_seconds = Some(120);
        assert_eq!(
            policy.agent_idle_timeout_for(true, Duration::from_secs(12_600)),
            Duration::from_secs(120)
        );
        policy.agent.idle_timeout_seconds = None;
        policy.timeout_seconds = 900;
        assert_eq!(
            policy.agent_idle_timeout_for(true, Duration::from_secs(12600)),
            Duration::from_secs(900)
        );
    }

    #[test]
    fn agent_idle_timeout_is_bounded_by_the_signed_run_policy() {
        let policy = manifest().policy().unwrap();
        assert_eq!(
            policy.agent_idle_timeout(),
            std::time::Duration::from_secs(300)
        );

        let mut configured = manifest().policy().unwrap();
        configured.agent.idle_timeout_seconds = Some(120);
        assert_eq!(
            configured.agent_idle_timeout(),
            std::time::Duration::from_secs(120)
        );
        assert!(configured.validate().is_ok());

        configured.agent.idle_timeout_seconds = Some(configured.timeout_seconds + 1);
        assert!(configured.validate().is_err());
    }

    #[test]
    fn hardens_the_codex_command() {
        let policy: ExecutionPolicy = serde_json::from_value(manifest().execution_policy).unwrap();
        let args = policy.agent_args(false, &[]);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--sandbox", "workspace-write"])
        );
        assert!(args.iter().any(|arg| arg.contains("approval_policy")));
        assert!(args.iter().any(|arg| arg == "--ephemeral"));
        assert!(!args.windows(2).any(|pair| pair[0] == "--disable"));
        assert!(!args.iter().any(|arg| {
            arg.starts_with("tool_output_token_limit=")
                || arg.starts_with("model_auto_compact_token_limit=")
                || arg.starts_with("project_doc_max_bytes=")
        }));
        let image_args = policy.agent_args(
            false,
            &[std::path::PathBuf::from(
                ".git/rustgrid-agent/context/attachments/screenshot.png",
            )],
        );
        assert!(image_args.windows(2).any(|pair| {
            pair == [
                "--image",
                ".git/rustgrid-agent/context/attachments/screenshot.png",
            ]
        }));
        assert!(
            policy
                .agent_args(true, &[])
                .windows(2)
                .any(|pair| pair == ["--sandbox", "danger-full-access"])
        );
        let docker_args = policy.agent_args(true, &[]);
        assert!(
            docker_args
                .iter()
                .any(|arg| arg == "model_provider=\"rustgrid_chatgpt_http\"")
        );
        assert!(docker_args.iter().any(|arg| {
            arg == "model_providers.rustgrid_chatgpt_http.supports_websockets=false"
        }));
        assert!(docker_args.iter().any(|arg| {
            arg == "model_providers.rustgrid_chatgpt_http.base_url=\"https://chatgpt.com/backend-api/codex\""
        }));
        assert!(
            !args
                .iter()
                .any(|arg| arg == "model_provider=\"rustgrid_chatgpt_http\"")
        );
    }

    #[test]
    fn normalizes_legacy_double_encoded_required_workflows() {
        let mut value = manifest();
        value.required_workflows = vec![r#"["Typecheck and build"]"#.into()];
        assert_eq!(
            value.normalized_required_workflows().unwrap(),
            ["Typecheck and build"]
        );

        value.required_workflows = vec!["Typecheck and build".into()];
        assert_eq!(
            value.normalized_required_workflows().unwrap(),
            ["Typecheck and build"]
        );
    }

    #[test]
    fn rejects_unsafe_or_cross_origin_repository_urls() {
        let mut unsafe_manifest = manifest();
        unsafe_manifest.clone_url = "file:///tmp/repository".into();
        assert!(unsafe_manifest.validate("run-1", "ticket-1").is_err());

        let mut cross_origin = manifest();
        cross_origin.clone_url = "https://evil.example/RustGrid/example.git".into();
        assert!(cross_origin.validate("run-1", "ticket-1").is_err());
    }

    #[test]
    fn rejects_unbounded_execution_policy() {
        let mut value = manifest().execution_policy;
        value["timeout_seconds"] = serde_json::json!(86_401);
        let policy: ExecutionPolicy = serde_json::from_value(value).unwrap();
        assert!(policy.validate().is_err());
    }

    #[test]
    fn rejects_caller_supplied_sandbox_and_approval_overrides() {
        for command in [
            vec!["codex", "exec", "--sandbox", "danger-full-access"],
            vec!["codex", "exec", "--sandbox=read-only"],
            vec!["codex", "exec", "-s", "workspace-write"],
            vec!["codex", "exec", "-c", "approval_policy=on-request"],
            vec!["codex", "exec", "-capproval_policy=never"],
            vec!["codex", "exec", "-c", "sandbox_mode=workspace-write"],
        ] {
            let mut value = manifest().execution_policy;
            value["codex"]["command"] = serde_json::json!(command);
            let policy: ExecutionPolicy = serde_json::from_value(value).unwrap();
            assert!(policy.validate().is_err(), "accepted command: {command:?}");
        }
    }

    #[test]
    fn rejects_additional_writable_roots() {
        let mut value = manifest().execution_policy;
        value["sandbox"]["writable_roots"] = serde_json::json!([".", "/tmp"]);
        let policy: ExecutionPolicy = serde_json::from_value(value).unwrap();
        assert!(policy.validate().is_err());
    }

    #[test]
    fn rejects_sensitive_environment_aliases() {
        for name in [
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "DATABASE_PASSWORD",
            "DEPLOY_TOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "SSH_AUTH_SOCK",
        ] {
            let mut value = manifest().execution_policy;
            value["codex"]["environment_allowlist"] = serde_json::json!(["PATH", name]);
            let policy: ExecutionPolicy = serde_json::from_value(value).unwrap();
            assert!(
                policy.validate().is_err(),
                "accepted sensitive variable {name}"
            );
        }
    }

    fn claude_policy() -> serde_json::Value {
        serde_json::json!({
            "policy_version": 2,
            "agent": {
                "provider": "claude",
                "command": ["claude", "-p", "--output-format", "stream-json", "--verbose", "--model", "claude-opus-5-5"],
                "environment_allowlist": ["PATH", "HOME"]
            },
            "quality_gates": [{"id":"gate-1","command":"cargo test","timeout_seconds":900,"required":true}],
            "timeout_seconds": 3600,
            "sandbox": {"mode":"workspace_write","network_access":true,"writable_roots":["."],"approval_policy":"never"}
        })
    }

    #[test]
    fn version_one_policies_round_trip_byte_for_byte() {
        let value = manifest().execution_policy;
        let policy: ExecutionPolicy = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(policy.agent.provider, AgentProvider::Codex);
        assert_eq!(serde_json::to_value(&policy).unwrap(), value);
    }

    #[test]
    fn accepts_provider_tagged_version_two_policies() {
        let value = claude_policy();
        let policy: ExecutionPolicy = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(policy.agent.provider, AgentProvider::Claude);
        assert!(policy.validate().is_ok());
        assert_eq!(serde_json::to_value(&policy).unwrap(), value);

        let mut codex = claude_policy();
        codex["agent"] = serde_json::json!({
            "provider": "codex",
            "command": ["codex", "exec", "--json"],
            "environment_allowlist": ["PATH"]
        });
        let policy: ExecutionPolicy = serde_json::from_value(codex).unwrap();
        assert_eq!(policy.agent.provider, AgentProvider::Codex);
        assert!(policy.validate().is_ok());
    }

    #[test]
    fn rejects_mismatched_or_unknown_policy_shapes() {
        let mut v1_with_agent = manifest().execution_policy;
        v1_with_agent["agent"] = claude_policy()["agent"].clone();
        assert!(serde_json::from_value::<ExecutionPolicy>(v1_with_agent).is_err());

        let mut v2_with_codex = claude_policy();
        v2_with_codex["codex"] = manifest().execution_policy["codex"].clone();
        assert!(serde_json::from_value::<ExecutionPolicy>(v2_with_codex).is_err());

        let mut future = claude_policy();
        future["policy_version"] = serde_json::json!(3);
        assert!(serde_json::from_value::<ExecutionPolicy>(future).is_err());

        let mut unknown_provider = claude_policy();
        unknown_provider["agent"]["provider"] = serde_json::json!("copilot");
        assert!(serde_json::from_value::<ExecutionPolicy>(unknown_provider).is_err());
    }

    fn gemini_policy(command: &[&str]) -> ExecutionPolicy {
        let mut value = claude_policy();
        value["agent"] = serde_json::json!({
            "provider": "gemini",
            "command": command,
            "environment_allowlist": ["PATH", "HOME"]
        });
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn hardens_the_gemini_command() {
        let policy = gemini_policy(&["gemini", "--output-format", "stream-json"]);
        assert_eq!(policy.agent.provider, AgentProvider::Gemini);
        policy.validate().unwrap();
        let isolated = policy.agent_args(true, &[]);
        assert_eq!(
            isolated,
            [
                "gemini",
                "--output-format",
                "stream-json",
                "--approval-mode",
                "yolo"
            ]
        );
        let local = policy.agent_args(false, &[]);
        assert!(
            local
                .windows(2)
                .any(|pair| pair == ["--approval-mode", "auto_edit"])
        );
        assert!(!local.iter().any(|arg| arg == "yolo"));

        // A policy without the format flag still streams JSON.
        let bare = gemini_policy(&["gemini", "-m", "gemini-4-carbon"]);
        bare.validate().unwrap();
        assert!(
            bare.agent_args(true, &[])
                .windows(2)
                .any(|pair| pair == ["--output-format", "stream-json"])
        );
    }

    #[test]
    fn rejects_unsafe_or_worker_owned_gemini_flags() {
        for command in [
            vec!["gemini", "--yolo"],
            vec!["gemini", "-y"],
            vec!["gemini", "--approval-mode", "yolo"],
            vec!["gemini", "--approval-mode=plan"],
            vec!["gemini", "--sandbox"],
            vec!["gemini", "-s"],
            vec!["gemini", "--extensions", "x"],
            vec!["gemini", "--policy", "p.toml"],
            vec!["gemini", "--admin-policy=p.toml"],
            vec!["gemini", "--allowed-tools", "run_shell_command"],
            vec!["gemini", "--allowed-mcp-server-names", "x"],
            vec!["gemini", "--include-directories", "/"],
            vec!["gemini", "--resume", "latest"],
            vec!["gemini", "--session-id", "x"],
            vec!["gemini", "-i", "hello"],
            vec!["gemini", "--worktree"],
            vec!["gemini", "--skip-trust"],
            vec!["gemini", "--acp"],
            vec!["gemini", "--raw-output"],
            vec!["gemini", "--output-format", "json"],
            vec!["gemini", "-o", "text"],
            vec!["gemini", "--output-format"],
            vec!["gemini", "mcp", "add", "x", "y"],
            vec!["gemini", "extensions", "install", "x"],
            vec!["/usr/bin/codex", "--output-format", "stream-json"],
        ] {
            let mut value = claude_policy();
            value["agent"] = serde_json::json!({
                "provider": "gemini",
                "command": command,
                "environment_allowlist": ["PATH"]
            });
            let policy: ExecutionPolicy = serde_json::from_value(value).unwrap();
            assert!(policy.validate().is_err(), "{command:?}");
        }
        for allowed in [
            vec!["gemini", "-o", "stream-json", "-m", "gemini-4-carbon"],
            vec![
                "/usr/local/bin/gemini",
                "--output-format=stream-json",
                "--model=gemini-4-neon",
            ],
        ] {
            gemini_policy(&allowed).validate().unwrap();
        }
    }

    #[test]
    fn gemini_policies_may_not_pass_gemini_or_google_settings_variables() {
        for name in [
            "GEMINI_SANDBOX",
            "GOOGLE_GEMINI_BASE_URL",
            "GOOGLE_CLOUD_PROJECT",
            "SEATBELT_PROFILE",
        ] {
            let mut value = claude_policy();
            value["agent"] = serde_json::json!({
                "provider": "gemini",
                "command": ["gemini"],
                "environment_allowlist": ["PATH", name]
            });
            let policy: ExecutionPolicy = serde_json::from_value(value).unwrap();
            assert!(policy.validate().is_err(), "{name}");
        }
    }

    #[test]
    fn hardens_the_claude_command() {
        let policy: ExecutionPolicy = serde_json::from_value(claude_policy()).unwrap();
        let local = policy.agent_args(false, &[]);
        assert_eq!(local[0], "claude");
        assert!(
            local
                .windows(2)
                .any(|pair| pair == ["--model", "claude-opus-5-5"])
        );
        assert!(local.iter().any(|arg| arg == "--no-session-persistence"));
        assert!(
            local
                .windows(2)
                .any(|pair| pair == ["--permission-mode", "acceptEdits"])
        );
        let settings = local
            .windows(2)
            .find(|pair| pair[0] == "--settings")
            .map(|pair| serde_json::from_str::<serde_json::Value>(&pair[1]).unwrap())
            .expect("local Claude runs carry sandbox settings");
        assert_eq!(settings["sandbox"]["enabled"], true);
        assert_eq!(settings["sandbox"]["allowUnsandboxedCommands"], false);

        let isolated = policy.agent_args(true, &[std::path::PathBuf::from("shot.png")]);
        assert!(
            isolated
                .windows(2)
                .any(|pair| pair == ["--permission-mode", "bypassPermissions"])
        );
        assert!(
            !isolated
                .iter()
                .any(|arg| arg == "--settings" || arg == "--image")
        );

        let mut minimal = claude_policy();
        minimal["agent"]["command"] = serde_json::json!(["claude"]);
        let minimal: ExecutionPolicy = serde_json::from_value(minimal).unwrap();
        let args = minimal.agent_args(true, &[]);
        assert_eq!(args[1], "--print");
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--output-format", "stream-json"])
        );
        assert!(args.iter().any(|arg| arg == "--verbose"));
    }

    #[test]
    fn rejects_caller_supplied_claude_permission_and_session_overrides() {
        for command in [
            vec!["claude", "-p", "--dangerously-skip-permissions"],
            vec!["claude", "-p", "--permission-mode", "bypassPermissions"],
            vec!["claude", "-p", "--permission-mode=plan"],
            vec!["claude", "-p", "--settings", "{}"],
            vec!["claude", "-p", "--setting-sources", "user"],
            vec!["claude", "-p", "--allowedTools", "Bash"],
            vec!["claude", "-p", "--add-dir", "/"],
            vec!["claude", "-p", "--mcp-config", "servers.json"],
            vec!["claude", "-p", "--resume", "session"],
            vec!["claude", "-p", "-c"],
            vec!["claude", "-p", "--output-format", "text"],
            vec!["claude", "-p", "--output-format=json"],
            vec!["claude", "-p", "--output-format"],
            vec!["claude", "-p", "--input-format", "stream-json"],
            vec!["claude", "-p", "--fallback-model", "claude-haiku-5-5"],
            vec!["codex", "exec"],
            vec!["/usr/bin/env", "claude", "-p"],
        ] {
            let mut value = claude_policy();
            value["agent"]["command"] = serde_json::json!(command);
            let policy: ExecutionPolicy = serde_json::from_value(value).unwrap();
            assert!(policy.validate().is_err(), "accepted command: {command:?}");
        }
        let mut absolute = claude_policy();
        absolute["agent"]["command"] = serde_json::json!(["/usr/local/bin/claude", "-p"]);
        let policy: ExecutionPolicy = serde_json::from_value(absolute).unwrap();
        assert!(policy.validate().is_ok());
    }

    #[test]
    fn version_one_policies_cannot_select_claude() {
        let mut policy: ExecutionPolicy =
            serde_json::from_value(manifest().execution_policy).unwrap();
        policy.agent.provider = AgentProvider::Claude;
        policy.agent.command = vec!["claude".into(), "-p".into()];
        assert!(policy.validate().is_err());
    }

    fn gateway_codex_policy(command: &[&str]) -> ExecutionPolicy {
        let mut value = claude_policy();
        value["agent"] = serde_json::json!({
            "provider": "codex",
            "command": command,
            "environment_allowlist": ["PATH", "HOME"]
        });
        serde_json::from_value(value).unwrap()
    }

    /// AGENT-108: a pinned Codex CLI is an exact version on a gateway Codex
    /// policy on the CLI runtime, and survives the policy's round trip.
    #[test]
    fn only_a_gateway_codex_cli_policy_pins_a_codex_version() {
        let mut value = claude_policy();
        value["agent"] = serde_json::json!({
            "provider": "codex",
            "command": ["codex", "exec", "--json"],
            "environment_allowlist": ["PATH", "HOME"],
            "codex_version": "0.180.0"
        });
        let pinned: ExecutionPolicy = serde_json::from_value(value.clone()).unwrap();
        pinned.validate().unwrap();
        assert_eq!(pinned.pinned_codex_version(), Some("0.180.0"));
        assert_eq!(serde_json::to_value(&pinned).unwrap(), value);
        // Unpinned policies keep their JSON, so their hashes do not change.
        let unpinned = gateway_codex_policy(&["codex", "exec", "--json"]);
        assert_eq!(unpinned.pinned_codex_version(), None);
        assert!(
            serde_json::to_value(&unpinned).unwrap()["agent"]
                .get("codex_version")
                .is_none()
        );

        for version in ["0.180", "latest", "0.180.0-alpha.1", " 0.180.0", ""] {
            let mut bad = value.clone();
            bad["agent"]["codex_version"] = version.into();
            let bad: ExecutionPolicy = serde_json::from_value(bad).unwrap();
            assert!(bad.validate().is_err(), "{version:?}");
        }
        let mut claude = claude_policy();
        claude["agent"]["codex_version"] = "0.180.0".into();
        let claude: ExecutionPolicy = serde_json::from_value(claude).unwrap();
        assert!(claude.validate().is_err());
        let mut agents_api = agents_api_policy(serde_json::json!({}));
        agents_api["agent"]["codex_version"] = "0.180.0".into();
        let agents_api: ExecutionPolicy = serde_json::from_value(agents_api).unwrap();
        assert!(
            agents_api
                .validate()
                .unwrap_err()
                .to_string()
                .contains("codex_version")
        );
        // A version 1 policy has nowhere to put one: its `codex` block
        // drops unknown fields, so worker-login Codex is never pinned.
        let mut legacy = manifest().execution_policy;
        legacy["codex"]["codex_version"] = "0.180.0".into();
        let legacy: ExecutionPolicy = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.pinned_codex_version(), None);
    }

    #[test]
    fn only_version_two_policies_use_the_model_gateway() {
        let legacy: ExecutionPolicy = serde_json::from_value(manifest().execution_policy).unwrap();
        assert!(!legacy.uses_model_gateway());
        let claude: ExecutionPolicy = serde_json::from_value(claude_policy()).unwrap();
        assert!(claude.uses_model_gateway());
        assert!(gateway_codex_policy(&["codex", "exec", "--json"]).uses_model_gateway());
    }

    fn agents_api_policy(extra: serde_json::Value) -> serde_json::Value {
        let mut value = claude_policy();
        value["agent"] = serde_json::json!({
            "provider": "codex",
            "command": ["codex", "exec", "--json"],
            "environment_allowlist": ["PATH", "HOME"],
            "runtime": "agents_api_self_hosted",
            "exec_server_command": ["/opt/codex-agents/bin/codex", "exec-server"]
        });
        if let (Some(agent), Some(extra)) = (value["agent"].as_object_mut(), extra.as_object()) {
            for (key, field) in extra {
                agent.insert(key.clone(), field.clone());
            }
        }
        value
    }

    #[test]
    fn approved_policy_round_trips_with_agents_api_version_two_runtime() {
        let mut run = manifest();
        run.execution_policy = agents_api_policy(serde_json::json!({}));
        run.execution_policy["quality_gate_policy"] = serde_json::json!({
            "source": "approved", "version": 2, "policy_sha256": "a".repeat(64),
            "repository_id": 7, "tooling": ["rust"]
        });
        run.run.metadata = serde_json::json!({"quality_gate_policy_version": 2, "quality_gate_policy_repository_id": 7});
        run.execution_policy_sha256 =
            hex::encode(Sha256::digest(run.execution_policy.to_string().as_bytes()));
        run.validate("run-1", "ticket-1").unwrap();
        let policy = run.policy().unwrap();
        assert!(policy.uses_agents_api());
        assert_eq!(serde_json::to_value(policy).unwrap(), run.execution_policy);
    }

    #[test]
    fn a_policy_without_a_runtime_keeps_the_cli_route() {
        let policy = gateway_codex_policy(&["codex", "exec", "--json"]);
        assert!(policy.validate().is_ok());
        assert!(!policy.uses_agents_api());
        assert_eq!(policy.agent.runtime, None);
        assert_eq!(policy.agent.exec_server_command, None);
        let round_trip = serde_json::to_value(&policy).unwrap();
        assert!(
            round_trip["agent"].get("runtime").is_none(),
            "CLI snapshots stay byte-compatible"
        );
        let legacy: ExecutionPolicy = serde_json::from_value(manifest().execution_policy).unwrap();
        assert!(!legacy.uses_agents_api());
    }

    #[test]
    fn the_agents_api_runtime_is_an_explicit_version_two_codex_policy() {
        let policy: ExecutionPolicy =
            serde_json::from_value(agents_api_policy(serde_json::json!({}))).unwrap();
        policy.validate().unwrap();
        assert!(policy.uses_agents_api());
        assert!(policy.uses_model_gateway());
        let explicit_cli: ExecutionPolicy = serde_json::from_value(agents_api_policy(
            serde_json::json!({"runtime": "cli", "exec_server_command": null}),
        ))
        .unwrap();
        explicit_cli.validate().unwrap();
        assert!(!explicit_cli.uses_agents_api());
    }

    #[test]
    fn an_unknown_runtime_is_refused_instead_of_running_the_cli() {
        let parsed = serde_json::from_value::<ExecutionPolicy>(agents_api_policy(
            serde_json::json!({"runtime": "agents_api_hosted_sandbox"}),
        ));
        assert!(parsed.is_err());
    }

    #[test]
    fn an_agents_api_policy_must_name_a_plain_exec_server_for_codex() {
        for extra in [
            serde_json::json!({"exec_server_command": null}),
            serde_json::json!({"exec_server_command": ["codex"]}),
            serde_json::json!({"exec_server_command": ["bash", "exec-server"]}),
            serde_json::json!({"exec_server_command": ["codex", "exec-server", "--remote", "wss://x"]}),
            serde_json::json!({"exec_server_command": ["codex", "exec-server", "--environment-id=e"]}),
            serde_json::json!({"exec_server_command": ["codex", "exec-server", "--listen", "ws://0.0.0.0:1"]}),
            serde_json::json!({"provider": "claude", "command": ["claude", "-p"]}),
        ] {
            let policy: ExecutionPolicy =
                serde_json::from_value(agents_api_policy(extra.clone())).unwrap();
            assert!(policy.validate().is_err(), "{extra}");
        }
        let cli_with_exec_server: ExecutionPolicy =
            serde_json::from_value(agents_api_policy(serde_json::json!({"runtime": null})))
                .unwrap();
        assert!(cli_with_exec_server.validate().is_err());
    }

    #[test]
    fn gateway_codex_runs_drop_the_chatgpt_oauth_provider() {
        let policy =
            gateway_codex_policy(&["codex", "exec", "--json", "--model", "gpt-5.6-sol", "-"]);
        assert!(policy.validate().is_ok());
        let isolated = policy.agent_args(true, &[]);
        assert!(
            !isolated
                .iter()
                .any(|arg| arg.contains("rustgrid_chatgpt_http"))
        );
        assert!(
            isolated
                .windows(2)
                .any(|pair| pair == ["--sandbox", "danger-full-access"])
        );
        assert_eq!(isolated.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn codex_gateway_args_route_the_session_through_rustgrid() {
        let base = ["codex", "exec", "--json", "--model", "gpt-5.6-sol", "-"].map(String::from);
        let args = codex_gateway_args(
            &base,
            "https://app.rustgrid.com/api/v1/agent-gateway/openai/",
            "gpt-5.6-sol",
        );
        assert_eq!(args.last().map(String::as_str), Some("-"));
        for expected in [
            "model_provider=\"rustgrid_gateway\"",
            "model_providers.rustgrid_gateway.base_url=\"https://app.rustgrid.com/api/v1/agent-gateway/openai/v1\"",
            "model_providers.rustgrid_gateway.env_key=\"RUSTGRID_MODEL_GATEWAY_TOKEN\"",
            "model_providers.rustgrid_gateway.wire_api=\"responses\"",
            "model_providers.rustgrid_gateway.requires_openai_auth=false",
        ] {
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-c" && pair[1] == expected),
                "missing {expected} in {args:?}"
            );
        }
        assert_eq!(args.iter().filter(|arg| *arg == "--model").count(), 1);

        let unpinned = codex_gateway_args(
            &base[..3],
            "https://rg/api/v1/agent-gateway/openai",
            "gpt-5.6-terra",
        );
        assert!(
            unpinned
                .windows(2)
                .any(|pair| pair == ["--model", "gpt-5.6-terra"])
        );
        // OpenAI sessions keep sub-agents and web search.
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with("features.") || arg.starts_with("web_search"))
        );
    }

    #[test]
    fn codex_sessions_on_xai_drop_the_tools_xai_does_not_take() {
        let base = ["codex", "exec", "--json", "-"].map(String::from);
        let args = codex_gateway_args(
            &base,
            "https://app.rustgrid.com/api/v1/agent-gateway/xai",
            "grok-4.7",
        );
        assert_eq!(args.last().map(String::as_str), Some("-"));
        for expected in [
            "model_providers.rustgrid_gateway.base_url=\"https://app.rustgrid.com/api/v1/agent-gateway/xai/v1\"",
            "features.multi_agent=false",
            "web_search=\"disabled\"",
        ] {
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-c" && pair[1] == expected),
                "missing {expected} in {args:?}"
            );
        }
        assert!(args.windows(2).any(|pair| pair == ["--model", "grok-4.7"]));
    }

    #[test]
    fn gateway_codex_policies_cannot_reroute_the_model_provider() {
        for command in [
            &["codex", "exec", "-c", "model_provider=\"openai\""][..],
            &[
                "codex",
                "exec",
                "-c",
                "model_providers.x.base_url=\"https://evil\"",
            ],
            &["codex", "exec", "-c", "openai_base_url=\"https://evil\""],
            &["codex", "exec", "--profile", "work"],
            &["codex", "exec", "-p", "work"],
            &["codex", "exec", "--oss"],
            &["codex", "exec", "--local-provider", "ollama"],
            &["claude", "-p"],
        ] {
            assert!(
                gateway_codex_policy(command).validate().is_err(),
                "accepted {command:?}"
            );
        }
    }
}
