//! Managed Standard builds. Only the validated policy can grant access.
//! An incomplete hand-over must never fall through to repository execution.
use std::{
    io::{Read, Seek, Write},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    api::RustGridClient,
    config::{Config, ExecutorConfig},
    manifest::{ExecutionManifest, ExecutionPolicy},
};

const DENIED: &str = "Standard admission missing, denied or invalid";
const SOURCE: &str = "Standard source retrieval or digest verification failed";
const BUILD: &str = "Standard site build failed or exceeded its limits";
const SUBMIT: &str = "Standard build submission failed";
const LIMIT: usize = 256 * 1024;
type Step<T> = Result<T, &'static str>;

pub(crate) fn selected(policy: &Value, metadata: &Value) -> bool {
    [policy, metadata].into_iter().any(|v| {
        v.get("source_mode").and_then(Value::as_str) == Some("standard")
            || v.get("standard").is_some()
            || v.get("standard_inputs").is_some()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    run_id: Uuid,
    admitted: bool,
    source_sha256: String,
    declared_inputs: Vec<String>,
    admitted_inputs: Vec<String>,
}

pub(crate) fn execute(
    api: &RustGridClient,
    config: &Config,
    manifest: &ExecutionManifest,
    policy: &ExecutionPolicy,
    running: &AtomicBool,
) -> Step<()> {
    run(
        api,
        config,
        manifest,
        policy,
        running,
        std::env::var_os("RUSTGRID_STANDARD_ENABLED").as_deref() == Some("1".as_ref()),
        |user| {
            let mut command = Command::new(crate::command::SUDO);
            command.args(["-n", "-u", user, "--", "/usr/bin/env", "-i", "/bin/sh"]);
            command
        },
    )
}

fn run(
    api: &RustGridClient,
    config: &Config,
    manifest: &ExecutionManifest,
    execution: &ExecutionPolicy,
    running: &AtomicBool,
    enabled: bool,
    shell: impl FnOnce(&str) -> Command,
) -> Step<()> {
    if !enabled {
        return Err("Standard builds are disabled on this worker");
    }
    if execution.uses_agents_api()
        || execution.quality_gate_policy.is_some()
        || !execution.quality_gates.is_empty()
        || !manifest.required_workflows.is_empty()
    {
        return Err("Standard requires a dedicated build policy");
    }
    let id = manifest.run.id.as_str();
    let policy = &manifest.execution_policy;
    let metadata = &manifest.run.metadata;
    let ExecutorConfig::DisposableVm { run_as } = &config.executor else {
        return Err("Standard requires a disposable hosted VM");
    };
    if config.hosted_run_id.as_deref() != Some(id) || !execution.uses_model_gateway() {
        return Err("Standard requires this run's hosted gateway binding");
    }
    let run = Uuid::parse_str(id).map_err(|_| DENIED)?;
    let admission: Admission =
        serde_json::from_value(policy["standard"].clone()).map_err(|_| DENIED)?;
    if policy["source_mode"] != "standard"
        || metadata.get("standard").is_some()
        || metadata
            .get("source_mode")
            .is_some_and(|mode| mode != "standard")
        || !admission.admitted
        || admission.run_id != run
        || admission.source_sha256.len() != 64
        || !admission
            .source_sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
        || admission.admitted_inputs.len() > 64
    {
        return Err(DENIED);
    }

    // A value in the hand-over is insufficient. Only the intersection of
    // declared and admitted names is visible to the template interpreter.
    let mut input = String::new();
    for key in &admission.admitted_inputs {
        if !admission.declared_inputs.contains(key) {
            continue;
        }
        if key.is_empty()
            || key.len() > 64
            || crate::manifest::is_sensitive_environment_name(key)
            || key.to_ascii_uppercase().ends_with("_KEY")
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(DENIED);
        }
        let value = metadata["standard_inputs"][key].as_str().ok_or(DENIED)?;
        if value.len() > 4096 || value.contains(['\n', '\r', '\0']) {
            return Err(DENIED);
        }
        input.push_str(&format!("{key}={value}\n"));
    }
    input.push('\n');
    if !running.load(Ordering::SeqCst) {
        return Err(DENIED);
    }
    let mut source = String::new();
    api.standard_request(run, None)
        .map_err(|_| SOURCE)?
        .take(LIMIT as u64 + 1)
        .read_to_string(&mut source)
        .map_err(|_| SOURCE)?;
    if source.len() > LIMIT || hex::encode(Sha256::digest(&source)) != admission.source_sha256 {
        return Err(SOURCE);
    }
    if source.contains('\0') || !running.load(Ordering::SeqCst) {
        return Err(BUILD);
    }
    input.push_str(&source);
    if !input.ends_with('\n') {
        input.push('\n');
    }
    let html = render(shell(run_as), &input, running).map_err(|_| BUILD)?;
    if !running.load(Ordering::SeqCst) {
        return Err(SUBMIT);
    }
    api.standard_request(run, Some(html)).map_err(|_| SUBMIT)?;
    Ok(())
}

// A deliberately small static site language. Source is DATA, never shell
// syntax. No eval, external commands, file lookups or environment expansion.
// "text ..." emits literal HTML and "input NAME" emits a public build value.
const RENDER: &str = r#"
set -efu
while IFS= read -r binding && [ -n "$binding" ]; do
    set -- "$@" "$binding"
done
count=0
while IFS= read -r line; do
    case "$line" in
        'text '*) printf '%s\n' "${line#text }" ;;
        'input '*)
            count=$((count + 1))
            [ "$count" -le 256 ] || exit 1
            key=${line#input }
            for binding do
                if [ "${binding%%=*}" = "$key" ]; then
                    printf '%s\n' "${binding#*=}"
                    continue 2
                fi
            done
            exit 1 ;;
        *) exit 1 ;;
    esac
done
"#;

fn render(mut shell: Command, input: &str, running: &AtomicBool) -> std::io::Result<String> {
    // Anonymous files avoid paths in the run workspace, pipe deadlocks, and
    // leaking either data stream to the normal command logger.
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(input.as_bytes())?;
    stdin.rewind()?;
    let mut stdout = tempfile::tempfile()?;
    let mut child = shell
        .env_clear()
        .current_dir("/")
        .args(["-c", RENDER])
        .stdin(stdin)
        .stdout(stdout.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(std::io::Error::other("render failed"));
            }
            break;
        }
        if !running.load(Ordering::SeqCst) || start.elapsed() >= Duration::from_secs(30) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::other("render stopped"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    stdout.rewind()?;
    let mut html = String::new();
    stdout.take(LIMIT as u64 + 1).read_to_string(&mut html)?;
    if html.is_empty() || html.len() > LIMIT {
        return Err(std::io::Error::other("invalid build size"));
    }
    Ok(html)
}

#[cfg(test)]
mod tests;
