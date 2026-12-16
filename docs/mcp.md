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
not full protocol compliance.

To test a live read, first select a configuration with access to a test project.
Store a least-privilege key with `rustgrid-agent --config PATH api-key set`
in your terminal if needed. Substitute an authorized ticket key or UUID.

```sh
python3 scripts/mcp-smoke.py --binary target/debug/rustgrid-agent \
  --config /absolute/path/to/config.json --ticket AGENT-62
```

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

See [client setup and remote deployment](mcp-clients.md) for the read-only
HTTP boundary, setup examples and troubleshooting.
