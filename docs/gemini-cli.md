# Gemini CLI runs

The worker runs Gemini CLI as a third agent next to Codex and Claude Code.
RustGrid picks the agent for each run from the model the user selects, and the
worker never picks one itself. Gemini CLI runs follow the same lifecycle as the
other two agents: prompt contract, worker-owned gates, completion checks,
architecture escalations, budgets, recovery, and telemetry.

## How a run selects Gemini CLI

1. The RustGrid operator lists Gemini models in `AGENT_MODEL_CATALOG_JSON`
   with `agent: "gemini"` and `vendor: "google"`, and sets a `gemini` command
   in `AGENT_COMMANDS_JSON`. The command must invoke `gemini` with
   `--output-format stream-json`.
2. A user selects one of those models for a run, in a workspace whose Google
   API key is connected in RustGrid.
3. RustGrid signs a version 2 execution policy whose `agent` block names
   `provider: "gemini"`. It assigns Gemini runs only to workers on 1.21.0 or
   newer.
4. The worker validates the policy and runs Gemini CLI in the run's sandbox.
   The prompt goes in on stdin, so Gemini CLI runs headless.

## Enable Gemini CLI on a worker

Docker Sandboxes builds a separate image for each agent, so Gemini CLI needs a
template of its own. Set both pins in the worker config and restart the worker:

```json
"executor": {
  "kind": "docker_sandbox",
  "gemini_template": "docker.io/docker/sandbox-templates@sha256:<digest>",
  "gemini_version": "0.73.0"
}
```

`gemini_template` and `gemini_version` are set together or not at all, and
production requires the template to be pinned by digest. Before each run the
worker checks that `gemini --version` in the sandbox prints `gemini_version`
exactly. If a worker has no pins, Gemini runs on it stop for human
intervention. `setup` doesn't offer a Gemini step yet.

## Model gateway

Gemini CLI never sees the tenant's Google key. For each session the worker
gets a short-lived gateway token from RustGrid and starts Gemini CLI with this
environment:

| Variable | Value |
| --- | --- |
| `GOOGLE_GEMINI_BASE_URL` | `<RustGrid API>/agent-gateway/google` |
| `GEMINI_API_KEY` | the run-scoped gateway token |
| `GEMINI_CLI_AUTH_OVERRIDE` | `gemini-api-key` |
| `GEMINI_CLI_TRUST_WORKSPACE` | `true` |

Gemini CLI sends Gemini API requests such as
`POST /v1beta/models/<model>:streamGenerateContent?alt=sse` to the gateway,
with the token in `x-goog-api-key`. The gateway checks the token and the model,
attaches the tenant's key on the server side, and records usage. The auth
override pins API-key auth, so Gemini CLI never falls back to a Google account
login and never writes a key into its settings. When the signed command names
no model, the worker adds `--model <token model>`. The gateway rejects every
other model.

## Worker-owned flags

The worker adds `--approval-mode yolo` inside Docker Sandboxes, because the
sandbox is the isolation boundary. In local development it adds
`--approval-mode auto_edit` instead. Headless Gemini CLI refuses any tool that
would need a prompt, so a local run can edit files but can't run shell
commands.

A policy may not set these Gemini CLI flags:
- approval and sandbox: `--yolo`/`-y`, `--approval-mode`, `--sandbox`/`-s`;
- policy files, extensions and tool lists: `--policy`, `--admin-policy`,
  `--extensions`/`-e`, `--allowed-tools`, `--allowed-mcp-server-names`;
- extra directories and worktrees: `--include-directories`, `--worktree`;
- sessions: `--resume`, `--session-id`, `--session-file`;
- interactive and protocol modes: `--prompt-interactive`, `--acp`, `--debug`;
- trust and output: `--skip-trust`, `--raw-output`.

A policy also may not use a Gemini CLI subcommand or pass `GEMINI_*`,
`GOOGLE_*` or sandbox variables through its environment allowlist.

## What the worker reads from Gemini CLI

The worker translates Gemini CLI's `stream-json` records into the same events
Codex produces:

| Gemini CLI record | Canonical event |
| --- | --- |
| `init` | `thread.started`, `turn.started` |
| `message` (assistant, streamed in chunks) | one `agent_message` item per stretch of text |
| `tool_use` / `tool_result` | `item.started` / `item.completed` (`run_shell_command` becomes `command_execution`; `write_file` and `replace` become `file_change`) |
| `error` (warning) | `error` |
| `result` | `turn.completed` with usage, or `error` and `turn.failed` |

Two things work differently from Codex and Claude Code:

- **No exit codes.** Gemini CLI tells the model a shell command's exit code
  but doesn't print it. Gemini shell commands therefore carry no `exit_code`,
  and they never count as focused-validation evidence. The worker's own gates
  still run.
- **Usage once per session.** Gemini CLI reports token usage only in its
  final `result`. The worker reports the session's usage once, on
  `turn.completed`. Thinking tokens are counted as output, the way Google
  bills them, and are also reported as `reasoning_output_tokens`.
