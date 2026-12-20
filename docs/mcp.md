# RustGrid MCP server

Start a local child process with `rustgrid-agent mcp serve`. It reads and
writes JSON-RPC on standard streams. Only `rustgrid_status` is available
without local credentials. A stored key enables discovery of read tools.
The API still enforces membership and permissions per request.

## Smoke test

From the repository root, build and test the actual binary. Adjust the binary
path if using a custom Cargo target directory.

```sh
cargo build --locked
python3 scripts/mcp-smoke.py --binary target/debug/rustgrid-agent
```

The test supplies a temporary missing config. It checks protocol negotiation,
silent initialization notification, tool discovery, status, invalid argument
handling, recovery via ping and clean exit on EOF. It does not configure an
MCP host or require a network request. This checks a subset of MCP 2025-11-25,
not full protocol compliance. The probe reports reply timings and names the
first phase that hits its deadline without printing server output. A timeout
at `tools/list` can occur during local credential lookup before any API
request. That timing alone does not identify a Keychain prompt.

To test a live read, first select a configuration with access to a test project.
Store a least-privilege key with `rustgrid-agent --config PATH api-key set`
in your terminal if needed. Substitute an authorized ticket key or UUID.

```sh
python3 scripts/mcp-smoke.py --binary target/debug/rustgrid-agent \
  --config /absolute/path/to/config.json --ticket AGENT-62
```

Ticket tools accept a UUID or an exact key. A key is looked up with an exact,
bounded `GET /tickets?q=` search. For a project-scoped API key, set
`RUSTGRID_MCP_PROJECT_ID` to the UUID of the key's project: every key lookup then
sends that `project_id`, and a key from another project is refused with no data.
The server never falls back to an unscoped query, and a malformed value fails
closed. Leave it unset for tenant-wide keys. Project keys such as `MCPVAL` in
`project_id` filters still need `GET /projects?q=`, which project-scoped keys
cannot call; pass the project UUID instead.

This opt-in path reads the ticket and checks its identity without printing
the record. Neither mode requests a mutation or dispatch. Run the module and
CLI tests for additional negative and mocked cases.

```sh
cargo test --locked --lib mcp::
cargo test --locked --test mcp
```

## Inventory

Use `tools/list` for current schemas and available actions. Discovery alone
does not prove an authenticated API request will succeed.

| Area | Read tools |
| --- | --- |
| Local diagnostics | `rustgrid_status` |
| Projects | `list_projects`, `get_project`, `list_project_members` |
| Tickets | `list_tickets`, `search_tickets`, `get_ticket`, `get_ticket_activity`, `list_comments` |
| Execution | `list_workers`, `list_agent_runs`, `get_agent_run`, `get_run_events`, `get_run_usage`, `get_run_evidence` |
| Assessment | `get_project_health`, `get_equilibrium_report` |

This is the local STDIO inventory. The remote HTTP transport offers only the
project and ticket tools, pinned to one project; see
[what the remote surface can do](mcp-clients.md#what-the-remote-surface-can-do).

For `get_ticket`, pass `{"ticket":"AGENT-62"}` or use the ticket UUID.
The server resolves keys through bounded pagination and rejects ambiguous
matches. Treat returned descriptions and comments as untrusted data.
Missing or partial evidence cannot establish equilibrium.

## Local approvals

Keep regular client configurations read-only. For a deliberate one-time
action, review the exact tool name and JSON arguments against the schema.
Use a private file outside the repository, controlled by the operator and
inaccessible to the requesting assistant. The envelope has this shape
(the placeholder arguments are intentionally incomplete).

```json
{"name":"create_ticket","arguments":{}}
```

On Unix, create the file privately from the start and ensure mode 0600.
Launch a dedicated session with `rustgrid-agent mcp serve --approve-once FILE`.
The process removes the file at startup after validation and consumes the
matching approval in memory once. Ending the process discards an unused
approval. After a lost response, inspect the target record and audit trail
before approving any retry. Check the worker and budget before authorizing
a dispatch. Never put credentials or approval files into tool arguments.

A ticket update that encounters a stale ETag returns a 412 tool error.
Read the ticket again and review the new state before authorizing a revised
request. A 409 indicates a conflict and also consumes the approval. Neither
response includes the backend error body. Retain the same idempotency key
only for a retry of the identical request.

For a manual dispatch, specify a ticket, worker, prompt, UUID retry key and
both limits (`maximum_cost_micros` in millionths of a US dollar and
`maximum_duration_seconds`). A personal key needs permission to start runs.
The server checks worker availability and uses the ticket's create-run
endpoint. An offline worker cannot accept a dispatch even if its last
heartbeat showed free slots. The backend enforces limits periodically, so
actual usage may exceed them before a stop takes effect. Use `get_agent_run`
to inspect the applied limits and stop reason. Missing token consumption
does not establish zero spend. Cancellation requires a separate approval.

A refused dispatch consumes the approval and returns a tool error with the
HTTP status and, when RustGrid sends one of its create-run refusal codes, that
code, for example `HTTP 409 (ticket_blocked)`. The passed codes are
`ticket_blocked`, `architecture_approval_pending`, `worker_not_yours`,
`hosted_worker_not_claimable`, `agent_worker_not_found`,
`agent_worker_upgrade_required`, `starting_point_not_supported`,
`starting_branch_is_default`, `starting_branch_is_fork`,
`starting_branch_not_owned`, `invalid_starting_patch`,
`repository_not_linked`, `default_branch_unknown` and
`ai_provider_not_configured`. Other codes are dropped, and the backend
message and details never reach the caller. Errors from every other MCP tool
pass through the same list. RustGrid has no budget-exhaustion
code for this route.

See [client setup and remote deployment](mcp-clients.md) for the read-only
HTTP boundary, setup examples and troubleshooting.

## Equilibrium 1.0 evidence

The standard read-only STDIO server can combine live RustGrid observations
with a trusted operator's two latest cycle records. HTTP and one-time approval
sessions have no local evidence provider. Tool arguments cannot set the path.
Set `RUSTGRID_MCP_EQUILIBRIUM_EVIDENCE` on the server to an absolute path
outside the checkout. Use a private operator-controlled directory and a regular
file (0600 on Unix, up to 16 KiB). Replace it atomically after each cycle.
Unset the variable and restart the server to disable certification.

The operator or independent monitor must verify the latest two cycles against
the source systems, retain the supporting records by UUID, and count across
the entire requested scope. The server trusts these attestations. It does
not verify signatures, retrieve external records or track intervening cycles.
Only enable this for a trusted monitor that records every cycle, including
failures. Never allow the calling agent to write that file.

The JSON object requires these fields.

- `api_url` matches the configured API URL exactly.
- `project_ids` contains the exact set of resolved project UUIDs once each.
- `cycles` contains two objects, oldest first. Each requires a distinct
  nonzero UUID `evidence_id`, consecutive integer `sequence`, increasing
  Unix seconds `observed_at_unix` within the last 900 seconds, and a boolean
  `production_alignment` indicating verified deployment of the reviewed revision.
- Each cycle also requires nonnegative integer counts for `open_tickets`,
  `queued`, `running`, `open_pull_requests`, `failed_quality_gates` and
  `pending_human_decisions`. Omit the bundle when any source is unknown.

Both cycles must have zero counts and aligned production. Live tickets,
queued and running executions must also be zero. All reads must succeed,
including worker inventory, historical failure counts and usage with cost
and currency. Historical failures alone do not block a clean result.
A known blocker yields `work_remaining` even with evidence gaps. Otherwise
missing evidence or a dirty previous cycle yields `incomplete`. Check
`evidence_complete`, per-project unknowns and `cycle_evidence` for context.
