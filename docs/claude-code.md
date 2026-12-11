# Claude Code runs

The worker runs either Codex or Claude Code. RustGrid chooses the agent per run
from the model a user selects; the worker never picks one itself. Claude Code
uses the same lifecycle as Codex: the same prompt contract, worker-owned
gates, focused-validation evidence, completion checks, architecture
escalations, budgets, recovery, and telemetry.

## How a run selects Claude Code

1. The RustGrid operator lists Claude models in `AGENT_CLAUDE_MODELS_JSON`.
   The catalog is empty by default, so Claude Code is opt-in.
2. A user selects one of those models for a run.
3. RustGrid signs a version 2 execution policy whose `agent` block names
   `provider: "claude"` and the `claude` command with `--model <id>`. Codex
   models served with the tenant's OpenAI API key get a version 2 policy with
   `provider: "codex"` and use the same model gateway; other Codex models keep
   the unchanged version 1 policy and the worker's own Codex login.
4. The worker validates the policy and runs Claude Code in the run's sandbox.

The policy schema is in [the worker run contract](worker-api-contract.md#agent-providers-and-policy-versions).

## Enable Claude Code on a worker

Claude Code needs its own sandbox template, because Docker Sandboxes builds a
separate image for each agent.

1. Connect the tenant's Anthropic API key in RustGrid (AgentOps → AI provider
   connections). The worker does not need, and never receives, the key; see
   [Model gateway](#model-gateway).

2. Run setup and accept the Claude Code step:

   ```sh
   rustgrid-agent setup
   ```

   On a terminal, setup asks `Configure Claude Code runs? [Y/n]` when the
   worker is not configured for Claude Code yet. It proposes the Docker
   Sandboxes `claude-code-docker-0.10.0` template pinned by digest and the
   Claude Code version it embeds:

   | Setting | Proposed value |
   | --- | --- |
   | `claude_template` | `docker.io/docker/sandbox-templates@sha256:4a94d9144a70df744fd9247e0c365a14cfb97024afab8db7597c8ba3e0637642` |
   | `claude_version` | `2.1.306` |

   Press Enter to accept each value or enter another digest-pinned template
   and its version. Setup then starts a short-lived Docker Sandbox from the
   template, checks that `claude --version` prints exactly
   `<claude_version> (Claude Code)`, removes the sandbox, and only then writes
   both pins to the configuration. Mutable tags are refused before any
   sandbox starts.

   On an unattended host, ask for the step explicitly:

   ```sh
   rustgrid-agent setup --max-concurrency 4 --claude
   rustgrid-agent setup --max-concurrency 4 \
     --claude-template 'docker.io/docker/sandbox-templates@sha256:<digest>' \
     --claude-version 2.1.306
   ```

   `--claude-template` and `--claude-version` imply `--claude`; the one you
   leave out keeps the proposed value. `--no-claude` skips the step. Without a
   terminal and without these options, setup does not start a sandbox.

3. Check readiness and restart the worker:

   ```sh
   rustgrid-agent status
   ```

   `status` prints `Claude Code: ready (...)`, or what is missing followed by
   the exact command that fixes it, for example
   `rustgrid-agent setup --claude --max-concurrency 4`. `status --json`
   reports the same as `claude_code_ready`, `claude_code_error`, and
   `claude_code_fix`. A worker without Claude Code is still healthy, because it
   runs Codex.

Declining the step, or a template that fails the check, leaves the Claude Code
settings as they were; setup reports a failed check and exits non-zero after
saving the rest of the configuration. Rerunning setup keeps pins it already
wrote without starting a sandbox; pass `--claude` to check and replace them.

### Pinning a template by hand

To pick another template release, resolve a
`docker.io/docker/sandbox-templates:claude-code-docker-<release>` tag to its
`@sha256:` digest and read the Claude Code version it embeds:

```sh
sbx create --name claude-pin-check --template '<template>@sha256:<digest>' claude "$PWD"
sbx exec claude-pin-check claude --version   # for example: 2.1.306 (Claude Code)
sbx rm --force claude-pin-check
```

Then pass both to setup as above, or add them to the executor configuration
and restart the worker:

```json
"executor": {
  "kind": "docker_sandbox",
  "claude_template": "docker.io/docker/sandbox-templates@sha256:<digest>",
  "claude_version": "2.1.306"
}
```

`claude_template` and `claude_version` are set together or not at all. Before
every Claude run, the worker checks that `claude --version` in the sandbox
prints exactly `<claude_version> (Claude Code)`, and it never installs or
upgrades Claude Code while a run starts. Update the template digest and the
version together. A worker without the pins stops Claude runs for human
intervention with a message that names `rustgrid-agent setup --claude`, and
still runs Codex.

## Execution semantics

| Concern | Codex | Claude Code |
| --- | --- | --- |
| Command | `codex exec --json ...` | `claude --print --output-format stream-json --verbose ...` |
| Prompt | stdin | stdin |
| Ephemeral session | `--ephemeral` | `--no-session-persistence` |
| Docker Sandbox | `--sandbox danger-full-access` | `--permission-mode bypassPermissions` |
| Local executor | `--sandbox workspace-write` | `--permission-mode acceptEdits` plus the Claude Code OS sandbox with writes confined to the workspace and no unsandboxed fallback |
| Image attachments | `--image <path>` | The prompt lists the preview path; Claude reads it with its file tool |
| Usage | One model call per response, from Codex's OpenTelemetry `codex.sse_event` logs; the `turn.completed` usage reconciles the total | One model call per API message, from each `assistant` message's usage; the final `result` usage reconciles the total. Cache writes and reads are folded into input tokens |
| Token report provider | `codex` | `claude` |

The worker translates each Claude Code `stream-json` message into its canonical
agent events: `Bash` tool calls become command executions (failing results keep
their reported exit code), file edits become file changes, and assistant text
becomes agent messages. Running a worker-owned full gate is intercepted the
same way for both agents. Only a focused validation command that succeeds
counts as validation evidence. Thinking-only messages, token estimates, and
rate-limit notices do not reset the idle watchdog.

Token usage is reported per model call while the session runs, so RustGrid's
consumption and cost over time show every call rather than one point at the
end:

- Claude Code repeats each API message's final usage on every record it
  streams for that message. The worker reports it once per message id, with
  the message's model and stop reason, before the tool calls it requested.
- Codex prints usage only when a turn ends, and runs with `--ephemeral`, so
  the worker points Codex's OTLP/HTTP log exporter (`-c otel.exporter=...`) at
  a receiver it runs on `127.0.0.1` for the agent step. Each
  `response.completed` log becomes one model call with the time Codex
  recorded. The receiver requires a per-step token and keeps only token
  counts, the model, and the service tier; the account and session details in
  those logs are dropped. In a Docker Sandbox, Codex reaches the receiver as
  `host.docker.internal:<port>`, and the worker allows `localhost:<port>` for
  that sandbox only.
- When the turn ends, the provider's aggregate usage is compared with the
  calls already reported. Anything the calls did not cover is reported as one
  more call, so totals still match what the provider billed. If the per-call
  source is unavailable, the turn's aggregate is reported as before.

The worker removes `ANTHROPIC_*` and `CLAUDE_CODE_*` variables from every child
process, as it removes `OPENAI_*` and `CODEX_*`.

## Model gateway

The tenant's Anthropic key stays in RustGrid. Before each Claude Code session
the worker calls `POST /agent-runs/{run_id}/model-gateway-token` with its device
credential. RustGrid issues a short-lived `rgmg_` token only while the worker
holds the run's lease, and binds it to the run, the worker, the tenant's
Anthropic connection, and the run's signed model. The worker passes it to the
Claude Code process only:

| Variable | Value |
| --- | --- |
| `ANTHROPIC_BASE_URL` | `<RustGrid API URL>/agent-gateway/anthropic` |
| `ANTHROPIC_AUTH_TOKEN` | The run-scoped token |
| `ANTHROPIC_DEFAULT_OPUS_MODEL`, `ANTHROPIC_DEFAULT_SONNET_MODEL`, `ANTHROPIC_DEFAULT_HAIKU_MODEL`, `ANTHROPIC_SMALL_FAST_MODEL`, `CLAUDE_CODE_SUBAGENT_MODEL` | The run's model, because the gateway rejects any other model |
| `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` | `1` |

RustGrid checks the lease on every request, attaches the key server-side, and
streams Anthropic's response back unchanged. A token stops working as soon as
the run ends or its lease moves to another worker. Quality gates and other
child processes never receive these variables.

In Docker Sandboxes the worker adds a network allow rule for the RustGrid API
host, scoped to the run's sandbox, so the gateway is reachable under a
default-deny policy. The rule is removed with the sandbox.

If the tenant has no valid Anthropic connection, the run stops for human
intervention with "Connect a valid Anthropic API key in RustGrid".

## Limitations

- GitHub-hosted execution supports only Codex policies; RustGrid rejects a
  Claude model for that provider.
- Workers released before policy version 2 reject Claude runs instead of
  running Codex. Upgrade every worker in a tenant before enabling Claude models.
- The legacy container and Kubernetes examples in [deploy](../deploy/README.md)
  use a read-only root filesystem verified for Codex authentication state only.
  Run Claude Code through the Docker Sandbox executor.
