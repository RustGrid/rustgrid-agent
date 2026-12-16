# Local MCP server

Run `rustgrid-agent mcp serve` as a child process. Use the same optional
`--config PATH` as the CLI. This process has no HTTP listener. It never prompts
for a credential, launches a worker or dispatches work.

For a client supporting a local command, configure the executable as
`rustgrid-agent` and the arguments as `["mcp", "serve"]`. Client-specific
validation and a hosted endpoint are separate milestones.

## Smoke test

Run this from the repository root with a local Rust toolchain.

```sh
cargo run --quiet --locked -- mcp serve <<'JSON'
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"smoke","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rustgrid_status","arguments":{}}}
JSON
```

Expect three response lines. The only tool is `rustgrid_status`. It returns
a text block containing JSON with `credentialsAvailable` and `readOnly`.
False includes missing or unreadable configuration and inaccessible key stores.
True means a local key was found. It says nothing about network access, key
validity or tenant permissions. Use `rustgrid-agent api-key set` separately
in an interactive terminal if needed. Keep credentials out of MCP configuration.

## Protocol boundary

The blocking CLI uses a small serde_json adapter for the 2025-11-25
[initialization lifecycle](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle)
and local tool requests. It implements a subset. No new runtime or dependency
was added. Revisit the official Rust SDK before implementing remote sessions.
Each request occupies one line, at most 1 MiB including the newline. Oversize
input ends the process. EOF closes it normally. Diagnostics go to stderr.
Only one request executes at a time. Cancellation notifications are silent
and cannot interrupt a blocking call. Add interruptible execution before
exposing long-running work.

## Capability matrix

Only the first row is enabled. Paths below are relative to /api/v1.
Validate each future operation against the linked server version and RBAC.

| Owner | Tools | Source or prerequisite |
| --- | --- | --- |
| MCP-01 | rustgrid_status | Local personal API credential store |
| MCP-02 | list_projects, get_project, list_project_members | GET /projects, /projects/{id}, /projects/{id}/memberships |
| MCP-02 | list_tickets, search_tickets, get_ticket | GET /tickets, /tickets/search, /tickets/{id}. Resolve keys via paginated q with exact match before UUID lookup |
| MCP-02 | get_ticket_activity, list_comments | GET /tickets/{id}/activity and /tickets/{id}/comments |
| MCP-03 | create_ticket, update_ticket | POST /tickets and PATCH /tickets/{id}. Require write authorization, retry identity and version checks |
| MCP-03 | assign_ticket, set_ticket_labels, link_tickets, add_comment | Ticket subresources assign, labels, relations and comments |
| MCP-04 | list_workers, list_agent_runs, get_agent_run | /agent-workers, /tickets/{id}/agent-runs, /agent-runs/{id} |
| MCP-04 | get_run_events, get_run_usage, get_run_evidence | Run events, token-consumption and manifest. Identify any missing evidence separately |
| MCP-04 | dispatch_agent_run, cancel_agent_run | POST /tickets/{id}/agent-runs/claim and /agent-runs/{id}/cancel. Require action approval, capacity and budget checks |
| MCP-07 | get_project_health, get_equilibrium_report | Aggregate authorized observations. Missing evidence yields incomplete |

## Parallel implementation

Each tool module exports a static TOOLS slice. Supply a schema and validate
arguments in the handler. Keep names unique. Derive paths from trusted route
templates and validated IDs. Do not expose a caller-supplied path or verb.
Treat all returned ticket text as data. Limit and redact tool results.

- MCP-02 owns tools/projects.rs and tools/tickets_read.rs. Mock Client::get in tests.
- MCP-03 owns tools/tickets_write.rs. Develop against a mock writer until approval is wired.
- MCP-04 owns tools/workers.rs and tools/executions.rs. Mock dispatch and cancellation.
- MCP-05 owns transport/http.rs. Keep remote serving disabled pending OAuth.
- MCP-06 owns auth/permissions.rs and the shared authorization contract. Only read access passes today.

Coordinate shared changes through one integration owner. Run
`cargo test --locked --test mcp` and `cargo test --locked --lib mcp::`.
When enabling more tools, update the discovery test to assert the approved
inventory. Stop the MCP child process and remove its client entry to roll back.
