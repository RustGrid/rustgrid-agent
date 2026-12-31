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
| `RUSTGRID_AGENTS_API_INPUT_KEY` | `<run>-input`, the prefix of the run's one input key |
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
   session/turns`. A session takes exactly one input, ever, so it has at
   most one root turn (`subagent_id` null): when there is one (an earlier
   attempt or a restarted worker sent the input), it is this attempt's
   turn. Two or more, or a root turn without an id, end the run for a
   person before any input (`agents_api_turn_ambiguous`).
4. Sends the prompt with `POST session/events`. The input's identity is
   bound to the exact prompt: its digest is the SHA-256 of the canonical
   input body (serde_json's compact form, keys sorted), hex, first 32
   characters; the `Idempotency-Key` is `<run>-input-<digest>` and the
   digest also goes in `X-RustGrid-Input-Digest`. RustGrid records the
   session's one input digest, forwards the same key and digest again
   (a worker restart sending the same prompt), which OpenAI deduplicates,
   and refuses any other with 409 `codex_agents_api_input_already_sent`:
   that, or any other 409, ends the run for a person and nothing more is
   sent. A transient failure of the send is retried with the same key (at
   most three tries). Only a confirmed send of the byte-equivalent input
   lets the attempt follow, recover or report the session's root turn: a
   send that still fails without a definite answer (no response, 429 or
   5xx) cancels the turn (`<run>-input-cancel`) and ends the run for a
   person (`agents_api_session_unresolved`), even when the session already
   has a turn.
5. Prints Codex `--json` events for the root turn only: `turn.started`,
   `agent_message` items for its text, `command_execution` items for the
   commands it ran, and throttled activity so the idle watchdog sees a live
   session.
6. Ends on the root turn: `turn.completed` with the turn's usage (exit 0),
   or `turn.failed` with OpenAI's code (exit 1).

Text, commands, usage and the turn's end count only from an event whose
turn id is exactly the root turn's. An event with no turn id is never
attributed: an unbound turn end makes the worker read `GET
session/turns/{root}`, and only that turn's own status ends the attempt;
unbound text and items are dropped. A second root turn ends the run for a
person (`agents_api_turn_ambiguous`).

A dropped stream is reopened, then the session and root turn are read back;
the prompt is never sent again. When the drop hid `turn.created`, the root
turn is the session's one root turn in `GET session/turns` (every page); a
turn without an id is never taken. Until it appears the list is read again
each second, for at most five minutes (`agents_api_turn_not_found`). A turn
that completed while the stream was down has its last assistant message
read back from `GET session/items`, and only a message whose `turn_id` is
the root turn's counts; when none can be read, the attempt reports no
completion message rather than inventing one. A failed session stops the
reconnects, and eight drops end the attempt (`stream_lost`). An
exec-server that exits before the turn ends cancels the turn and fails the
attempt.

When the attempt cannot follow its turn any further after a confirmed send
(a refused or lost stream, the turn not found, any error), the worker reads
the session's one root turn: if its resource shows it ended, that end is
reported. Otherwise the worker cancels it (`<run>-input-cancel`) and the run
ends for a person (`agents_api_session_unresolved`), with no further input.

The worker cancels the turn of an attempt it interrupted (timeout, stop,
worker-owned command) and deletes the session when the run ends. RustGrid
also tears it down server-side, so a worker that dies leaves nothing
running.

## Failures

| OpenAI or RustGrid code | Exit cause | Failure kind |
| --- | --- | --- |
| `session_budget_exceeded`, `codex_agents_api_spend_cap_reached` | `spend_limit_reached` | human intervention |
| `codex_agents_api_session_unresolved`, `codex_agents_api_spend_cap_unverified`, `codex_agents_api_spend_ceiling_too_small`, `codex_agents_api_raw_gateway_refused`, `codex_agents_api_binding_changed` (the session's OpenAI connection or key changed), `codex_agents_api_session_ended` (RustGrid tore the session down) (RustGrid) | `agents_api_unverified` | human intervention |
| `codex_agents_api_input_already_sent`, or any 409 to the input (RustGrid) | `agents_api_unverified` | human intervention |
| `agents_api_repair_unsupported` (the worker, before any gateway call) | `agents_api_unverified` | human intervention |
| `agents_api_session_unresolved`, `agents_api_turn_not_found`, `agents_api_turn_ambiguous`, `agents_api_turn_boundary_unavailable` (the worker) | `agents_api_unverified` | human intervention |
| `credit_balance_exhausted`, `codex_agents_api_credit_exhausted` | `out_of_credits` | human intervention |
| `codex_agents_api_ineligible` | `provider_account_restricted` | human intervention |
| anything else | `unrecognized` | not retried by the worker |

## Limits

- **One prompt per run.** The session takes the run's first implementation
  prompt and nothing else. A repair or follow-up prompt (a validation
  repair, a CI repair, a gate repair, or a later attempt whose prompt
  differs, such as the completion handoff) ends the run for a person
  (`agents_api_repair_unsupported`) before anything reaches RustGrid's
  gateway or OpenAI: no input is sent, and no output, usage, message or
  evidence of the earlier turn is reported for it. Only the same prompt
  again (a restarted worker) is the same input.
- **No idle retry.** Other routes restart a session that produced no output
  for the idle timeout, with a compact handoff. Here the worker cancels the
  session's one turn when it kills the attempt, so nothing is retried, and
  the agent's latest completion message decides, as after a clean exit:
  complete evidence goes on to the gates (step
  `codex_silent_after_completion`); only focused validation missing goes to
  the worker gates under the rules below (step
  `codex_validation_deferred_to_gates`); anything else missing ends the run
  for a person; and no completion message at all fails the run on the idle
  timeout (step `codex_idle_not_retried`).
- **No completion handoff.** Other routes restart a session once, with a
  compact handoff, when it exits cleanly without complete delivery evidence.
  This route cannot, so the worker decides from the evidence it has:
  - The agent's latest completion message (a later one always replaces an
    earlier one, whatever it says) has a committable diff and
    `RUSTGRID_IMPLEMENTATION_COMPLETE: YES`, and lacks only current focused
    validation: the worker's own quality gates must validate the change
    (step `codex_validation_deferred_to_gates`, `deferred_by: worker`). After
    the gates and before the commit, at least one gate must have run its
    command in full and passed on the final tree, and those gates must cover
    every changed path that needs a particular kind of gate (a Rust file
    needs a `cargo` gate). A gate that did not apply, was satisfied by a
    reused dependency bootstrap, was unavailable, skipped parts, or was
    optional and failed validates nothing. Otherwise nothing is committed
    and the run ends for a person (step `worker_gate_validation`).
  - Anything else is missing: the run ends for a person, naming what was
    missing. No second prompt is attempted. Either way nothing is committed or
    published; only a worker that keeps its workspace still has the work,
    and a disposable hosted VM is destroyed with it when the run ends.
- **A failed gate keeps its code.** When the worker's own gates or a required
  GitHub check fail, the agent can't be asked to repair it, so the run ends
  failed. Its code is saved first, on a separate branch and, unless the run's
  branch already has an open pull request, in a draft pull request marked as
  not ready to merge. See [saving the code when a gate
  fails](operations.md#saving-the-code-when-a-gate-fails).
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
- Usage is a best-effort cumulative root-turn observation, not an individual
  model call. The worker accepts root in-progress observations and reads the
  root resource every 15 seconds (each read bounded to two seconds), without
  sending more input. Each changed aggregate replaces the same detailed
  in-progress Cost row; subagent usage is not added again. The gateway token's
  approved model supplies the pricing identity. The optional version-1 journal
  checkpoint reserves the revision and sanitized observation before emission,
  giving the root a stable run-scoped row across worker restarts; replays
  replace rather than add, including the final legacy aggregate. A distinct
  retry run starts with a new identity. A failed reservation suppresses that
  telemetry update instead of failing the model verdict. A lost/recreated
  journal may have stale revisions refused by the backend (the stable ID still
  prevents a duplicate row), so reconciliation is unavailable in that case.
  No historical per-execution rows from older workers are rewritten. When
  the supervisor kills the adapter, it first cancels the existing input, then
  (only if the adapter confirmed that keyed input) attempts at most one
  complete turn-list page and one root-resource read, each bounded to two
  seconds. A missing, ambiguous or paginated root is not inferred, nor is a
  new session or input sent. The previously observed root, if known, must
  still match an opaque SHA-256 binding (locally checkpointed, never the raw
  provider turn ID); a different sole root is also refused. The confirmed
  terminal observation, if present,
  updates the same aggregate before the original timeout/cancel/failure
  verdict. An active snapshot remains incomplete, and missing readback keeps
  prior observed progress without asserting a final cost. Post-cancel
  readback is marked `agents_api_interrupt_readback` in the sanitized usage
  payload. The same bounded readback is attempted after a confirmed input
  loses its stream and cannot otherwise recover its terminal result. This
  does not revive or extend a run, and the session is still deleted normally.
  At a known terminal turn the
  worker makes up to four short readbacks, one second apart when accounting
  is missing or incomplete; a failure that may leave the root running gets
  only one short read so cancellation is not delayed. A confirmed terminal
  observation replaces the in-progress row and updates the legacy counters
  once. A missing terminal value keeps known progress marked incomplete;
  missing cache splits are not treated as zero, and no legacy final total is
  sent without a durable complete terminal observation. Explicit reported zero stays
  distinct from unavailable usage. These are estimated model costs, not the
  final provider invoice or proof of promotional credit use. OpenAI may
  revise counts; the API does not guarantee per-call or even timely root
  usage, and deleting the session makes its turn unavailable. The session
  resource's `usage` was null in the December probe. The session's
  `spend_control.consumed` (whole
  cents, best effort, and null when OpenAI has no reading) is not reported
  by the worker, so an unknown spend is never reported as zero; RustGrid
  reads it server-side. The session's spend limit is best effort on
  OpenAI's side, not a hard billing cap.
- The item shapes the recovery reads (`type: message`, `role: assistant`,
  `output_text` parts, `turn_id`) and the command item types are taken from
  the Responses API's shapes, not yet confirmed against a live session; the
  VM canary checks them.
