# Codex through the OpenAI Agents API (self-hosted executor)

RUSTGRID-200. Some OpenAI API organizations are enrolled in the ChatGPT
monthly API Credits benefit, and OpenAI refuses Codex CLI on an API key for
them ("This organization cannot be used for Codex usage because it is
enrolled in the monthly API Credits benefit"). The Agents API is a separate
route: OpenAI runs the Codex harness, and the commands it issues run on the
worker through `codex exec-server`. RustGrid opts a run into it explicitly;
nothing selects it by default and the worker never switches a CLI run to it.

Do not cancel the credits benefit to make the CLI route work.

## What the worker receives

A version 2 Codex policy with:

```json
"agent": {
  "provider": "codex",
  "command": ["codex", "exec", "--json"],
  "environment_allowlist": ["PATH", "HOME"],
  "runtime": "agents_api_self_hosted",
  "exec_server_command": ["/opt/codex-agents/bin/codex", "exec-server"]
}
```

A policy without `runtime` (or with `"cli"`) runs `codex exec` as before. An
unknown `runtime` fails the policy. The exec-server command must be `codex
exec-server` without `--remote`, `--environment-id`, `--listen` or `--ws-*`:
the worker adds the connection flags RustGrid's session names.

## One attempt

The session loop runs `rustgrid-agent agents-api-session` with the prompt on
stdin and these variables (set by the worker, never by a policy):

| Variable | Meaning |
| --- | --- |
| `RUSTGRID_AGENTS_API_URL` | `<api>/agent-gateway/openai-agents` |
| `RUSTGRID_MODEL_GATEWAY_TOKEN` | the run-scoped gateway token |
| `RUSTGRID_AGENTS_API_INPUT_KEY` | `<run>-<step>-input-<attempt>` |
| `RUSTGRID_AGENTS_API_EXEC_SERVER` | the signed exec-server command (JSON) |

It then:

1. `POST session` with the standing instructions and `workspace_directory`
   (the run's checkout, where the exec-server runs): RustGrid creates or
   finds the run's one session and returns its environment id, remote URL
   and the workspace's Agents environment key. While a concurrent request is
   still creating it (409 `codex_agents_api_session_pending`) the worker
   asks again each second, for at most 45 seconds. A refusal (`codex_agents_api_ineligible`, a credit or
   budget code) ends the attempt before anything starts.
2. Starts the exec-server in the workspace with `CODEX_API_KEY` set to the
   environment key and every `RUSTGRID_*` variable removed. Its stderr is
   relayed with the key and token redacted.
3. Opens `GET session/events`, then reads every page of `GET
   session/turns`: the turns the session had before this attempt, none of
   which can be this attempt's turn. If any of them is still running, or
   the session is `in_progress`, it is cancelled (`<key>-settle`) and
   settled first (below); a session that will not settle gets no input.
4. Sends the prompt with `POST session/events` and the attempt's
   `Idempotency-Key`. A transient failure of that send is retried with the
   same key (at most three tries). A send that still fails without a
   definite answer (no response, 429 or 5xx) may have been accepted: the
   worker cancels (`<key>-cancel`) and settles the session before the
   attempt ends, and never sends another input in its place.
5. Prints Codex `--json` events: `turn.started` for the root turn (the
   first `turn.created` with `subagent_id` null whose id was not in the
   session before the input), `agent_message` items for its text,
   `command_execution` items for the commands it ran, and throttled
   activity so the idle watchdog sees a live session.
6. Ends on the root turn: `turn.completed` with the turn's usage (exit 0),
   or `turn.failed` with OpenAI's code (exit 1).

Events of a turn from before the input end nothing and report nothing.
Once the root turn is known, an event without a turn id counts as the root
turn's: earlier work was settled before the input.

A dropped stream is reopened, then the session and root turn are read back;
the prompt is never sent again. When the drop hid `turn.created`, the root
turn is the one root turn in `GET session/turns` that was not there before
the input; a turn without an id is never taken. Until it appears the list
is read again each second, for at most five minutes
(`agents_api_turn_not_found`); two new root turns for one input end the
attempt (`agents_api_turn_ambiguous`). An older turn is never taken, so its
final message and usage are never this attempt's. A turn that completed
while the stream was down has its last assistant message read back from
`GET session/items`, and only a message whose `turn_id` is the root turn's
counts; when none can be read, the attempt reports no completion message
rather than inventing one. A failed session stops the reconnects, and
eight drops end the attempt (`stream_lost`). An exec-server that exits
before the turn ends cancels the turn and fails the attempt.

Settling: after a cancel, the worker reads `GET session` and the newest page
of turns each second until the session is `idle`, `failed` or
`budget_reached` (or gone) and every listed turn is `completed`, `failed` or
`cancelled`, five seconds in a row. A session that has not settled after 90
seconds ends the run for a person (`agents_api_session_unsettled`), with no
further input. An attempt that ends with `stream_lost`, the turn not found
or ambiguous, or any error after its input was sent is settled the same
way before it reports its failure. OpenAI does not link an input to the
turn it starts, so the turns from before the input are the fence: an input
whose send failed and whose turn appears only after the attempt settled is
not detected by that attempt; the next attempt's check before its input
finds and stops it if it is still running.

The worker cancels the turn of an attempt it interrupted (timeout, stop,
worker-owned command) and deletes the session when the run ends. RustGrid
also tears it down server-side, so a worker that dies leaves nothing
running.

## Failures

| OpenAI or RustGrid code | Exit cause | Failure kind |
| --- | --- | --- |
| `session_budget_exceeded`, `codex_agents_api_spend_cap_reached` | `spend_limit_reached` | human intervention |
| `codex_agents_api_session_unresolved`, `codex_agents_api_spend_cap_unverified`, `codex_agents_api_spend_ceiling_too_small`, `codex_agents_api_raw_gateway_refused` (RustGrid) | `agents_api_unverified` | human intervention |
| `agents_api_session_unsettled`, `agents_api_turn_not_found`, `agents_api_turn_ambiguous`, `agents_api_turn_boundary_unavailable` (the worker) | `agents_api_unverified` | human intervention |
| `credit_balance_exhausted`, `codex_agents_api_credit_exhausted` | `out_of_credits` | human intervention |
| `codex_agents_api_ineligible` | `provider_account_restricted` | human intervention |
| anything else | `unrecognized` | not retried by the worker |

## Limits

- Runs only where the executor runs commands on the host: hosted VMs and the
  local executor. A Docker Sandbox executor refuses the run.
- The exec-server and the commands it runs share the coding-agent user, so
  they can read the environment key. It only connects environments: OpenAI
  documents that it authorizes no other API action. Revoke it in the
  OpenAI dashboard and in RustGrid when it is no longer needed.
- The shape of Agents API turn items is not fully documented. Command items
  (`turn.item.added`, then `turn.item.done` with the exit code) are
  recognized as `command_execution`, `local_shell_call`, `shell_call` and
  `exec_command`; other items count as activity only. A live probe on
  2026-12-23 saw `requires_action` (environment connection),
  `environment.connected` and `idle` before the turn: none of them ends it.
- Usage comes from the root turn resource: the session resource's `usage`
  was null in that probe. The session's `spend_control.consumed` (whole
  cents, best effort, and null when OpenAI has no reading) is not reported
  by the worker, so an unknown spend is never reported as zero; RustGrid
  reads it server-side. The session's spend limit is best effort on
  OpenAI's side, not a hard billing cap.
- The item shapes the recovery reads (`type: message`, `role: assistant`,
  `output_text` parts, `turn_id`) and the command item types are taken from
  the Responses API's shapes, not yet confirmed against a live session; the
  VM canary checks them.
