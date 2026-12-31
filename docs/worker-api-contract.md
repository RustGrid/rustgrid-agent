# RustGrid worker run contract

`rustgrid-agent` uses the following run-scoped control-plane endpoints after a
ticket has been atomically claimed. The configured RustGrid API URL already
contains `/api/v1`.

## Token consumption

At terminal finalization, the worker writes the aggregate consumption from every completed agent turn in the run to `PUT /agent-runs/{run_id}/token-consumption`. The payload contains `provider` (`codex`, `claude` or `gemini`, from the run's execution policy), `input_tokens`, `cached_input_tokens`, `output_tokens`, and `total_tokens`; retries replace the same per-run resource idempotently. This report is sent before the successful terminal status update, and unsuccessful runs attempt the same report before failure, cancellation, or timeout handling.

## Execution manifest

`GET /agent-runs/{run_id}/manifest`

```json
{
  "manifest_version": 2,
  "run": { "id": "run-uuid", "ticket_id": "ticket-uuid" },
  "project_id": "project-uuid",
  "project_key": "RG",
  "project_name": "RustGrid",
  "ticket_id": "ticket-uuid",
  "ticket_key": "RG-1",
  "ticket_title": "Example",
  "repository_id": 42,
  "repository": "RustGrid/example",
  "clone_url": "https://github.com/RustGrid/example.git",
  "web_base_url": "https://github.com",
  "default_branch": "main",
  "installation_id": 12345,
  "required_workflows": [],
  "required_permissions": {},
  "execution_policy": {
    "policy_version": 1,
    "codex": {
      "command": ["codex", "exec", "--json", "--model", "gpt-5.6-terra"],
      "environment_allowlist": ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME"],
      "idle_timeout_seconds": 300
    },
    "quality_gates": [
      {"id": "gate-1", "command": "cargo test", "timeout_seconds": 900, "required": true}
    ],
    "timeout_seconds": 3600,
    "sandbox": {
      "mode": "workspace_write", "network_access": true,
      "writable_roots": ["."], "approval_policy": "never"
    }
  },
  "execution_policy_sha256": "64-lowercase-hex-characters",
  "architecture": null
}
```

The server must derive this document from the claimed ticket, project binding,
and GitHub App installation. The worker rejects unsupported schema versions,
identity mismatches, missing values, zero installation IDs, and a local origin
that does not match `owner/name`.

The worker verifies the policy SHA-256, executes only the server-owned agent
command and gates, applies their timeouts and environment allowlist, and refuses
a sandbox policy it cannot enforce. The manifest's `workspace_write` mode
describes the effective repository scope. The local executor enforces it with
Codex `workspace-write`; the production executor maps it to Codex
`danger-full-access` only inside the disposable Docker Sandbox microVM, which
enforces the same filesystem scope plus the process, network, and resource
boundaries. Approval policy remains `never` in both cases.

A repository policy can explicitly designate
`execution_policy.quality_gate_policy.completion_mode = "local_gates_only"`
under the signed manifest. Workers advertise
`local_gates_only_completion` together with `quality_gate_policy` to
consume this mode. Omission retains the original required GitHub checks.
Every required approved gate must pass on the exact delivered source;
recovery revalidates the recorded commit. The step `required_workflows`
reports `outcome: "not_run"`, the configured workflow names, commit,
exact tested Git tree and policy provenance, rather than a pass for GitHub checks. It does not change
branch protection or direct PR acceptance checks.

The optional user-selected model is not read directly from client metadata by
the worker. RustGrid validates the requested identifier against its configured
catalog and places `--model <id>` in the snapshotted, hashed command above.

### Agent providers and policy versions

Policy version `1` always runs Codex and carries the `codex` block shown above.
Codex then authenticates with the worker's own Codex login. Policy version `2`
replaces it with a provider-tagged `agent` block, and the agent reaches its
model through the RustGrid model gateway with the tenant's provider key instead.
RustGrid emits version `2` for models in its Claude Code catalog and for Codex
models it serves with the tenant's OpenAI API key:

```json
"execution_policy": {
  "policy_version": 2,
  "agent": {
    "provider": "claude",
    "command": ["claude", "-p", "--output-format", "stream-json", "--verbose", "--model", "claude-opus-5-5"],
    "environment_allowlist": ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME"]
  },
  "quality_gates": [],
  "timeout_seconds": 3600,
  "sandbox": {"mode": "workspace_write", "network_access": true, "writable_roots": ["."], "approval_policy": "never"}
}
```

`agent.provider` is `codex`, `claude` or `gemini` (from 1.21.0; see
[Gemini CLI runs](gemini-cli.md)), and `agent.idle_timeout_seconds` is
optional as it is for `codex`. If omitted, ordinary missions use a 300-second
idle limit; substantial coding missions (not completion-only handoffs) use a
3600-second idle limit, capped
by the signed run timeout and remaining session time. An explicit idle limit
always takes precedence. A version `1` policy with an `agent` block, a
version `2` policy with a `codex` block, an unknown provider, or an unknown
version is rejected before any work starts. Workers released before version `2`
reject Claude policies instead of running Codex in their place.

A Claude command must invoke the `claude` executable. The worker owns print
mode, `stream-json` output, `--verbose`, `--no-session-persistence`, and the
permission mode, and rejects policies that set permissions, settings or
setting sources, tool allowlists, extra directories, MCP or plugin
configuration, custom agents, session resume or continuation, remote, cloud,
background, or worktree sessions, a different input or output format, or a
fallback model. Inside a Docker Sandbox microVM the worker adds
`--permission-mode bypassPermissions`, the Claude Code equivalent of Codex
`danger-full-access`. The local executor adds `--permission-mode acceptEdits`
with Claude Code's OS sandbox enabled, writes confined to the workspace, and no
unsandboxed fallback, the equivalent of Codex `workspace-write`.

A version `2` Codex command must invoke the `codex` executable. The worker owns
its model provider, so it also rejects `--profile`/`-p`, `--oss`,
`--local-provider`, and any `-c` override that names a model provider or a base
URL, in addition to the sandbox and approval flags rejected for version `1`.

The agent never receives the tenant's provider key. Before each session of a
version `2` policy the worker calls
`POST /agent-runs/{run_id}/model-gateway-token`:

```json
{
  "token": "rgmg_...",
  "expires_at": "2026-10-23T12:00:00Z",
  "provider": "anthropic",
  "model": "claude-opus-5-5",
  "base_path": "/agent-gateway/anthropic"
}
```

The token is issued only to the bound worker while it holds an active lease on
a run whose signed policy is version `2` and whose tenant has a valid
connection for the policy's provider; a missing connection is `409` with code
`ai_provider_not_configured`. `provider` is `anthropic` for Claude Code and `google` for Gemini CLI. For
Codex it is the vendor the model catalog names for the run's model: `openai`,
or `xai` for a Grok model (xAI serves an OpenAI-compatible Responses API). The
worker rejects a token for a vendor its agent does not run on.

| Agent | `base_path` | Requests | Token delivery |
| --- | --- | --- | --- |
| Claude Code | `/agent-gateway/anthropic` | Anthropic Messages at `<API URL><base_path>/v1/messages` | `ANTHROPIC_AUTH_TOKEN` |
| Codex | `/agent-gateway/openai` | OpenAI Responses at `<API URL><base_path>/v1/responses` | `RUSTGRID_MODEL_GATEWAY_TOKEN` |
| Codex on a Grok model | `/agent-gateway/xai` | xAI Responses at `<API URL><base_path>/v1/responses` | `RUSTGRID_MODEL_GATEWAY_TOKEN` |

Both send `Authorization: Bearer <token>`. RustGrid rechecks the lease on every
request, rejects any model other than the run's, attaches the key, and streams
the response back.

For Codex the worker adds a worker-owned model provider to each session:

```text
-c model_provider="rustgrid_gateway"
-c model_providers.rustgrid_gateway.base_url="<API URL><base_path>/v1"
-c model_providers.rustgrid_gateway.env_key="RUSTGRID_MODEL_GATEWAY_TOKEN"
-c model_providers.rustgrid_gateway.wire_api="responses"
-c model_providers.rustgrid_gateway.requires_openai_auth=false
-c model_providers.rustgrid_gateway.supports_websockets=false
```

Through the xAI gateway (`base_path` `/agent-gateway/xai`) it also adds
`-c features.multi_agent=false -c web_search="disabled"`: xAI's Responses API
takes only function and web-search tools, Codex sends its sub-agent tools as a
`namespace` tool, and Codex's cached-only web search would run live (billed per
source) on xAI. The worker refuses a token whose `base_path` routes to another
vendor than its `provider`.

It adds `--model <token model>` when the signed command names no model. The
token variable reaches the Codex process only, and the ChatGPT OAuth provider
that version `1` uses in Docker Sandboxes is not configured. Because no host
login is involved, a gateway-backed Codex run needs no Codex credentials on
the worker, including RustGrid-hosted disposable VMs. If the tenant has no
valid connection to the model's vendor, the run stops for human intervention
with "Connect a valid OpenAI or xAI API key in RustGrid". Model calls are
reported with the vendor of the gateway base URL (`openai` or `xai`), so
RustGrid prices them from that vendor's rates. RustGrid assigns Grok runs only
to workers on 1.21.0 or newer.

The worker translates Claude Code's `stream-json` messages into the same agent
event stream it reads from Codex, so worker-owned command interception,
focused-validation evidence, completion readiness, idle detection, budgets, and
telemetry behave identically for both providers. Claude usage is normalized
before it is reported: `input_tokens` is uncached input plus cache writes plus
cache reads, and `cached_input_tokens` is the cache-read share.

## Architecture contract and escalations

`architecture` is optional and is `null` when the project defines no
architecture. When present it is an `AgentArchitectureContext`:

```json
{
  "version": 3,
  "document": {
    "schema_version": "rustgrid.architecture.v1",
    "boundaries": [
      {
        "id": "security-authz",
        "name": "Authorization",
        "paths": ["crates/ticket-service/src/security/**"],
        "may_depend_on": []
      }
    ],
    "rules": [],
    "decisions": [],
    "profile": {}
  },
  "ticket_boundary_ids": ["api"],
  "open_escalations": [],
  "decided_escalations": [],
  "escalation_path": "/api/v1/agent-runs/{run_id}/architecture-escalations",
  "instructions": "Escalate instead of crossing a boundary."
}
```

The worker rejects the manifest when the schema version is not
`rustgrid.architecture.v1`, a boundary ID is invalid or duplicated, a path glob
is absolute or contains `..`, any `may_depend_on`, `applies_to`,
`ticket_boundary_ids`, or open-escalation entry names an unknown boundary,
`escalation_path` does not name the claimed run, or the context exceeds
256 KiB. The worker always calls its own run-scoped path and never follows a
URL taken from the manifest.

Boundary `paths` are repository-relative globs: `*` and `?` match within one
path segment, `**` matches any number of segments, and a trailing `/` matches
everything below a directory.

The plan is checked twice:

1. The Codex prompt carries the contract, the ticket's declared boundaries, and
   any open escalations. Codex must list the files it will change and their
   owning boundaries before editing. If no compliant plan exists, or the plan
   needs work an `ask` guardrail covers (for example a new dependency under
   `scope.dependencies`), it ends with `RUSTGRID_AGENT_STATUS: ESCALATE`,
   `RUSTGRID_ESCALATION_BOUNDARIES`, `RUSTGRID_ESCALATION_GUARDRAILS`,
   `RUSTGRID_ESCALATION_REASON`, and `RUSTGRID_PROPOSED_CHANGE` lines, naming
   at least one boundary or guardrail. A guardrail listed on the boundaries
   line is moved to the guardrails.
2. After every successful Codex session (initial, gate repair, and CI repair)
   the worker matches each agent-changed path against the contract:
   - **Protected paths** apply to every run, whatever the ticket declared. A
     change to a `read_only` path fails the run as a human-intervention block
     without an escalation: no approval can allow it, only an architect
     changing the contract. A change to an `ask` path needs an approved entry
     in `decided_escalations` for that boundary, or it escalates. An unknown
     `access` value is treated as `read_only`.
   - **Declared scope:** a path is in scope when it belongs to no boundary, to
     at least one declared boundary, or to a boundary of an approved entry in
     `decided_escalations`. When `ticket_boundary_ids` is empty no path scope
     is enforced.

   `ask` paths and scope crossings found together raise one escalation.
   `may_depend_on`, rules, and decisions are enforced through the prompt, CI,
   and review, not by the worker's diff check.

Either check that fails (other than a `read_only` change) raises an escalation:

`POST /agent-runs/{run_id}/architecture-escalations`

```json
{
  "boundary_ids": ["security-authz"],
  "guardrail_ids": ["scope.dependencies"],
  "reason": "Why the plan cannot stay inside the declared boundaries.",
  "proposed_change": "What the change would look like if approved."
}
```

`guardrail_ids` (RustGrid API 3.20.0) names the `ask` guardrails the work needs
an architect for; it is left out when the escalation names none, so a
boundary-only request is the one older servers accept. RustGrid checks each
guardrail against the run's pinned version and answers `400
architecture_guardrail_unknown` for an id it does not know, or `400
architecture_guardrail_not_ask` (with `details.level`, `block` or `off`) for
one that is not at `ask`. An older server refuses the field, or a request
without boundaries, with a `4xx`. In each of these cases the run ends as a
human-intervention block whose action says plainly that the guardrail could
not be escalated and why, instead of failing with the bare `4xx`.

The request carries an `Idempotency-Key` derived from the run and payload, so a
retry returns the original escalation. RustGrid answers `201` with an
`ArchitectureEscalationResponse`, `400` for an unknown boundary or invalid text,
and `409` when the project has no architecture or the worker lease is not
active; a `409` with a lease-lost error code is handled as lease loss. When an
open escalation in the manifest already covers the requested boundaries, the
worker reuses it instead of raising another; for guardrails, the open
escalation must name every requested guardrail and boundary.

After escalating, the run ends as a human-intervention block: the ticket moves
to `blocked`, the workspace and sandbox are retained, and the blocking reason
names the escalation ID. RustGrid shows a failed run with an open escalation
as waiting for an architect, for a guardrail escalation as for a boundary one.

An architect then approves or rejects the escalation with a resolution. A later
run of the ticket receives the decision in `decided_escalations` (newest first,
at most 20, each with `status` and `resolution`; older servers omit the field):

- **Approved:** the prompt tells the agent the crossing is allowed within what
  the resolution says, and the diff check treats the escalation's boundaries as
  declared, so the run does not escalate the same crossing again.
- **Approved guardrail:** the prompt lists it beside the boundary decisions
  (`guardrails scope.dependencies`), and the agent may do the work the
  guardrail covers within what the resolution says. Approving a guardrail
  covers that decision; work the resolution does not allow is escalated
  again.
- **Rejected:** the prompt carries the resolution as the guidance for staying
  inside the boundaries. The diff check is unchanged, so crossing that boundary
  anyway raises a new escalation.

Deciding an escalation does not change the ticket's `ticket_boundary_ids`.
Decided entries are not validated against the pinned contract, because one
decided under an earlier version may name a boundary that version removed;
approvals of boundaries the contract no longer defines are ignored.

## Epic and dependency context

`hierarchy` is optional in the manifest (and accepted on the ticket context as
a fallback). When present it describes the ticket's place in a larger feature:

```json
{
  "epic": {
    "key": "SHOP-1",
    "title": "Checkout v2",
    "summary": "One-page checkout across API and web.",
    "acceptance_criteria": ["Pay in one step", "Keep the cart"]
  },
  "blockers": [
    {
      "key": "API-7",
      "project": "API",
      "title": "Checkout endpoint",
      "status": "done",
      "pr_url": "https://github.com/acme/api/pull/9"
    }
  ],
  "dependents": [{ "key": "WEB-9", "project": "WEB", "title": "Checkout E2E", "status": "todo" }],
  "siblings": [{ "key": "WEB-8", "project": "WEB", "title": "Cart page" }]
}
```

Every field is optional; `acceptance_criteria` may also be one text block.
`pr_url` is set when the pull request is open or merged. The worker adds an
"Epic and dependencies" section to the prompt, redacted like other ticket text
and bounded to 4 KiB with a truncation note. It tells the agent to follow
contracts set by merged blockers in other repositories rather than redefine
them, and to keep sibling tickets' work out of scope. A ticket with no parent
and no relations gets no section.

## Queue and capacity

The control plane announces the worker and issues its bound credential before
the process starts. The process receives both the worker UUID and credential,
then proves the binding by heartbeating that UUID. It never registers a new
worker using its runtime credential.

The heartbeat advertises `max_concurrency` and `capabilities`, the work kinds
this worker can run besides plain coding runs. This version advertises
`["verification", "run_starting_point", "run_start_commit"]`; see
[verification jobs](#verification-jobs),
[run starting points](#run-starting-points) and
[start commits](#start-commits). The worker resumes
`GET /agent-workers/{worker_id}/queue/stream` with `Last-Event-ID`, replays gaps
through `GET /agent-workers/{worker_id}/queue`, and reconciles only active runs
from `GET /agent-workers/{worker_id}/runs?status=running`. That recovery
collection spans every project in the credential's tenant and returns only
actively leased runs whose `worker_id` matches the registered worker, up to its
advertised capacity. Queue events carry `run_id`, `ticket_id`, and `project_id`,
but remain wake-up signals; the worker recovery collection is the source of
truth. Production workers never call `claim-next`. Polling remains a bounded
fallback when the stream is temporarily unavailable.

The worker has no configured project lock. Each run manifest provides the
project and repository context. RustGrid authorizes manifest access by tenant,
assigned worker identity, and active lease.

## Run starting points

A coding run can continue existing work instead of starting from the default
branch: an existing pull request branch, an attached patch, or both. RustGrid
puts a server-controlled `starting_point` in the run's metadata; client-supplied
metadata cannot set it. RustGrid assigns such a run only to a worker that
advertises the `run_starting_point` capability, and has already refused default
branches, other tickets' branches, and fork branches.

```json
{
  "run": {
    "metadata": {
      "starting_point": {
        "branch": "agent/rg-1-fix-it",
        "patch_attachment_id": "7f1c2a0e-3b4d-4c5e-8f60-718293a4b5c6"
      }
    }
  }
}
```

Both fields are optional, but at least one is required. A guarded recovery
also has `commit` (see [start commits](#start-commits)). The worker rejects
the manifest when `starting_point` has any other field, `branch` is not a valid
branch name or names the default branch, `patch_attachment_id` is not a UUID,
or it is combined with `resume_from_run_id`. A `branch` cannot be combined
with `fresh_start: true`; a patch can.

- **Branch.** The clone still holds only the default branch; the worker fetches
  the named branch and checks out its head as the run's branch. The agent
  continues on it. The worker pushes back to the same branch with
  `--force-with-lease` against the head it fetched and reconciled with, so the
  existing pull request is updated and commits pushed to the branch meanwhile
  are never overwritten. When an open pull request exists for the branch, no
  new one is opened. If the default branch moved, the branch is rebased onto
  it before the push, as for every run. A branch that no longer exists stops
  the run for a person.
- **Patch.** The worker downloads the attachment through the attachment
  download path, within the 25 MiB attachment limit, and checks its declared
  size and SHA-256 when the manifest lists it. It applies the patch with
  `git am` (keeping the patch's message and author), falling back to
  `git apply --3way` committed as `<ticket key>: apply the starting patch`,
  and commits it before the agent starts. A patch that applies with neither,
  or changes nothing, stops the run for a person with the conflicting files and
  Git's error. The worker never falls back to the default branch.
- **Both.** The worker checks out the branch, then applies the patch on top.

### Start commits

A guarded recovery that starts from a branch carries the commit the person
reviewed twice: as `execution_policy.start_commit` (40 lower-case
hexadecimal digits), part of the policy RustGrid snapshots on the first
manifest read, so `execution_policy_sha256` covers it and every read returns
it unchanged; and as `metadata.starting_point.commit`. RustGrid sends such a
run only to a worker that advertises the `run_start_commit` capability.

The second copy makes every version combination fail closed. A worker that
predates start commits rejects a `starting_point` with a field it does not
know, so it refuses the run instead of starting from the branch's head. A
RustGrid release that predates them passes the metadata on unchanged but
leaves `start_commit` out of the policy it snapshots and serializes, so this
worker refuses any manifest that names the commit in one place but not the
other, names two different commits, or names one that is not a full commit
id or has no `starting_point.branch` (`InvalidPolicy`). Nothing is fetched,
checked out or pushed. A policy whose `start_commit` was dropped after
hashing fails the hash check.

The worker fetches the branch, checks that the start commit is on it (the
commit itself or an ancestor of the branch's head, so a branch that moved on
from it is fine), checks the branch out at that commit, and verifies that
`HEAD` is that commit before it applies a patch or starts the agent. When the
branch's history does not hold the commit, it fetches the commit by id: a
commit it can fetch is no longer on the branch (the branch was rewritten), and
one it cannot fetch is unreachable. Either stops the run for a person
(`failure_kind` `human_intervention`, `start_commit_failure` `not_on_branch` or
`unreachable`) before anything is checked out or pushed. GitHub being
unavailable is reported as such, not as a missing commit. Publication then
reconciles the branch from the start commit, so commits pushed to the branch
after the review are kept and the agent's commits land on top of them.

The worker checks that the run's branch is not the repository's default branch
when it reads the manifest, when it checks out the branch, and before every
push, whatever the server sent. It compares against both the manifest's
`default_branch` and the branch origin's `HEAD` points to, as `git ls-remote
--symref` reports it, and stops when it cannot tell. Branch names are a
conservative subset of Git's rules: no leading `-`, no `refs/` prefix, and no
`:`, `+`, `..`, `@{`, whitespace, or glob characters. A resumed attempt of the same run reuses the
starting point it already prepared; preparation that was interrupted is redone
from the start.

The run's `starting_point` step, its output summary, and the pull request body
say what the run started from: the branch and its head SHA, and the patch's
filename and SHA-256. A new pull request's body includes a "Starting point"
section; for an existing pull request, the worker adds that section to the body
or replaces it on later runs. A failure to update an existing body only logs a
warning. The agent's prompt says it continues existing work.

A run without `starting_point` behaves exactly as before.

## Verification jobs

A verification job runs the repository's CI gate against one exact pull
request commit, with no agent and no changes. RustGrid only assigns one to a
worker whose heartbeat advertises `verification`; a worker that does not
advertise it never starts one, even if one appears in its collection.

Verification jobs use a separate worker namespace. Before taking new work,
the worker recovers live claims with
`GET /agent-workers/{worker_id}/verifications`, whose response contains an
`items` array and `server_time_unix`, including when the array is empty.
With free execution slots it then calls
`POST /agent-workers/{worker_id}/verifications/claim` without a body, which
returns one assignment or HTTP 204. Claims use one transport attempt; an
ambiguous response is recovered before another claim. A failed recovery
suppresses new claims.
Coding-run collections never carry verification work.

Assignments include fixed `lease_expires_at_unix` and observed
`server_time_unix` timestamps. The worker anchors their difference to the
request's monotonic start time, subtracts a conservative margin and reserves
30 seconds for cleanup/reporting. Recovery polling detects revoked claims and
never extends their deadlines. Local clock skew does not extend execution.

```json
{
  "verification_id": "job-uuid", "kind": "verification", "ticket_id": "ticket-uuid",
  "lease_expires_at": "2026-12-09T12:10:00Z",
  "lease_expires_at_unix": 1796818200, "server_time_unix": 1796817600,
  "payload": {
    "repository": "owner/name",
    "pull_request": 42,
    "head_sha": "<40 hex>",
    "commands": ["cargo fmt --check", "cargo test"],
    "environment": { "postgres": false }
  }
}
```

`commands` come from the repository's verification gate; a ticket cannot
supply them. Gates are limited to 100 commands of at most 4096 bytes each.
The worker obtains a repository-scoped `contents:read` token with
`POST /agent-workers/{worker_id}/verifications/{job_id}/github-token`.
The token is revoked through GitHub immediately after checkout, including
checkout failures, with best-effort cleanup on shutdown. Gate commands never
receive the checkout credential. The worker then:

1. fetches `refs/pull/{pull_request}/head`, refuses when the fetched commit is
   not `head_sha`, and checks out exactly `head_sha`. The checkout only runs
   `git init`, `remote`, `fetch`, `checkout` and `rev-parse`;
2. never starts Codex or Claude Code, and never commits or pushes;
3. prepares the sandbox like a run (repository toolchain, Playwright and
   dependency install) within the configured sandbox, limits and
   `max_workspace_bytes`;
4. runs the commands in order, each for at most an hour, stopping at the first
   failure. A job may run for at most four hours;
5. reports the result, then destroys the sandbox and workspace. Verification
   workspaces are never kept.

`POST /agent-workers/{worker_id}/verifications/{job_id}/result`, with idempotency key
`verification-result-{job_id}-{fingerprint}`:

```json
{
  "head_sha": "<40 hex>",
  "commands": [{
    "command": "cargo test",
    "exit_code": 101,
    "duration_ms": 81234,
    "log_sha256": "<sha256 of the command's full log>",
    "log_tail": "<last 200 lines, secrets redacted>"
  }],
  "passed": false,
  "agent_version": "<rustgrid-agent version>",
  "worker_id": "worker-uuid"
}
```

`exit_code` is -1 when a command timed out or was killed by a signal
(the local verification JSON uses null). A job
that could not verify the commit at all reports `passed: false`, no further
commands and an `error`: an invalid payload, a refused checkout, a sandbox or
preparation failure, or `"this worker can't provide Postgres"` when
`environment.postgres` is true. No executor provides Postgres yet. A failed
command is a failed check and carries no `error`. Before delivery the bounded, redacted result is saved in a private
`.verification-results` directory under the worker's workspace root. Reports
use at most 8 KiB per command log tail and 2 MiB per saved result. Retries and
restarts replay that exact result with the same idempotency key, without
running the gate again. Accepted reports are removed. A claim lost or
interrupted during execution keeps its saved outcome for recovery while live;
expired outcomes are removed using the recovery response server time,
including on an idle worker. No GitHub
credential is stored in this directory.

## GitHub installation token

`POST /agent-runs/{run_id}/github-token`

The request has no body. Worker identity and repository scope are derived from
the bound worker credential and active run lease.

```json
{
  "token": "ghs_secret",
  "expires_at": "2026-07-11T12:00:00Z",
  "repository": "RustGrid/example",
  "permissions": { "contents": "write", "pull_requests": "write" }
}
```

The server must verify the worker owns the live run lease and that the requested
installation matches the manifest. Tokens should be repository-scoped and must
never be persisted in RustGrid responses, logs, or activity metadata.

## Ordered progress events

`POST /agent-runs/{run_id}/events`

```json
{
  "event_type": "progress",
  "data": {
    "schema_version": 1,
    "sequence": 7,
    "timestamp_unix_ms": 1752200000000,
    "phase": "executing",
    "event_type": "step.codex.running",
    "severity": "info",
    "message": "Running Codex locally",
    "data": {}
  }
}
```

The server assigns the durable sequence:

```json
{ "sequence": 8, "run_id": "run-uuid", "event_type": "progress", "data": {}, "created_at": "..." }
```

The request idempotency key is stable for `run_id + client sequence`. If a
response is lost, the worker replays from its last server sequence with
`GET /agent-runs/{run_id}/events?after_sequence=N&limit=500`, finds the client
sequence in event data, and retries once only when the event was not accepted.

## Lease failure semantics

`POST /agent-runs/{run_id}/lease` continues to use the existing lease contract.
`404` and `409` mean ownership is lost, and so do `401` and `403`: the worker
can no longer act on the run. Transient failures are tolerated only
while the last confirmed lease remains safely inside its expiry window. When
ownership is lost or becomes uncertain, the worker cancels local commands and
does not publish a terminal run or ticket mutation.
