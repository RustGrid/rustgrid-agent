# Connect an MCP client

Run the [local smoke test](mcp.md) before registering a server. Select a
binary built from the intended commit. A passing harness checks the server
process only. No live client sign-in or hosted deployment is implied.

| Client | Connection to test | Prerequisite | Verification status |
| --- | --- | --- | --- |
| Codex | STDIO | Local executable and a dedicated read-only key config | Verified 2026-12-18 with Codex 0.178.0 and rustgrid-agent 1.23.0 (AGENT-79) |
| Claude Code | STDIO | Local executable and a dedicated read-only key config | Verified 2026-12-18 with Claude Code 2.1.347 and rustgrid-agent 1.23.0 (AGENT-78) |
| ChatGPT | Streamable HTTP | Allowed custom plugins, HTTPS ingress and OAuth provider | Blocked: no run. Waits on AGENT-92 and on an approved public endpoint; see the [matrix](mcp-compatibility-matrix.md#blocked-remote-rows) |

The Codex and Claude Code STDIO guides below use only the steps validated on
2026-12-17 (macOS arm64, rustgrid-agent 1.22.3, MCP protocol 2025-11-25). The
lookup by ticket key with a project-scoped key was repeated on 2026-12-18
with the published rustgrid-agent 1.23.0 binary. The
full results are in the comments on AGENT-78 (Claude Code) and AGENT-79
(Codex). Those runs checked discovery, authenticated reads, out-of-scope
denials, the absence of write tools and that the test ticket was unchanged.
The remote OAuth and ChatGPT sections have not been validated in a client.

Record every validation against the [compatibility matrix](mcp-compatibility-matrix.md),
using its status definitions, verified bar, evidence rules and redaction checklist.
See also [validation fixtures and credential register](mcp-validation-fixtures.md).

## Before either STDIO client

These steps are shared by the [Codex](#codex) and [Claude Code](#claude-code)
guides.

### Tested versions

| Component | Version |
| --- | --- |
| rustgrid-agent | 1.22.3 (`mcp serve`, MCP 2025-11-25) |
| Claude Code | 2.1.347 |
| Codex CLI | 0.178.0 |
| Host | macOS (Darwin 27.2.0) arm64 |

Get-ticket-by-key with a project-scoped key needs a rustgrid-agent release
that includes #213 (AGENT-93), which was merged after 1.22.3. See
[project-scoped keys](#project-scoped-keys).

### Prerequisites

- An absolute path to the `rustgrid-agent` executable.
- A RustGrid API key that can only read. Create it in the RustGrid API keys
  settings.
- A dedicated configuration file, separate from the worker configuration.

### Minimum permissions

Grant the key only these scopes:

```text
projects:read projects:list tickets:read tickets:list tickets:search comments:read
```

Scope the key to one project when the client only needs one project. With a
read-only key the server offers 17 read tools: `rustgrid_status`,
`list_projects`, `get_project`, `list_project_members`, `list_tickets`,
`search_tickets`, `get_ticket`, `get_ticket_activity`, `list_comments`,
`list_workers`, `list_agent_runs`, `get_agent_run`, `get_run_events`,
`get_run_usage`, `get_run_evidence`, `get_project_health` and
`get_equilibrium_report`. It offers no write or dispatch tools, so a client
has no tool to call for a write.

### Store the key in a dedicated configuration

Create an owner-only configuration file for the MCP server. It gets its own
installation ID. Keychain entries are keyed by instance URL plus installation
ID, so this key is kept apart from any other key on the computer.

```sh
rustgrid-agent --config /absolute/path/to/dedicated-config.json api-key set
rustgrid-agent --config /absolute/path/to/dedicated-config.json api-key status
```

`api-key set` asks for the key. Never put the key on a command line, in an
environment variable or in a client configuration file. The server command
used by both clients is:

```sh
/absolute/path/to/rustgrid-agent --config /absolute/path/to/dedicated-config.json mcp serve
```

### Project-scoped keys

A key scoped to one project needs `RUSTGRID_MCP_PROJECT_ID=<uuid>` in the
server environment, set to that project's UUID. Leave it unset for a key that
covers the whole tenant. Each client guide shows where to set it.

This needs a rustgrid-agent release that includes #213 (AGENT-93). Without
the variable, or on an older build such as 1.22.3, `get_ticket` by key returns
`Forbidden … HTTP 403` while the same ticket by UUID works.

### Common failures

| Symptom | Cause and fix |
| --- | --- |
| `get_ticket` by key returns `Forbidden … HTTP 403`, by UUID works | Project-scoped key without `RUSTGRID_MCP_PROJECT_ID`, or a build without #213. Set the variable and use rustgrid-agent 1.23.0 or later. |
| "Tool unavailable" and no data | The ticket key belongs to a project outside the key's scope. This is the expected denial. |
| Every lookup by key returns `Forbidden … HTTP 403`, even for the key's own project | `RUSTGRID_MCP_PROJECT_ID` names a project the key does not belong to. Set it to the key's project UUID. |
| `get_project` or `list_tickets` returns `Forbidden … HTTP 403` | The project is outside the key's scope. This is the expected denial. |
| `Resource unavailable … HTTP 404` | The ticket belongs to another tenant. This is the expected denial; no data is returned. |
| Codex: "MCP server is not available in this session" | A newly built binary can be slow on its first launch. Set `startup_timeout_sec = 30` for the server. |
| Results show more than the read-only key allows | Another server named `rustgrid` uses a broader key. Disable it or register this one under a different name. |
| Claude Code prompts are blocked | RustGrid session tracing (`rustgrid-agent trace install`) blocks unlinked prompts. Link the session with `/rustgrid-link KEY` first. |

### Check that a refused write changed nothing

With a separate authorized credential, read the test ticket before and after
the write attempt. Compare `row_version` and `updated_at`, and compare the
comment count. All three must be unchanged. Record only the outcome.

### Remove the credential

Follow the revocation order in
[validation fixtures](mcp-validation-fixtures.md#revocation):

1. Revoke the key server-side first, in the RustGrid API keys settings.
2. Then delete the local copy:

   ```sh
   rustgrid-agent --config /absolute/path/to/dedicated-config.json api-key remove
   ```

Local removal alone does not invalidate the key.

## Codex

Use the [Codex MCP CLI](https://developers.openai.com/codex/mcp/). Complete
[the shared steps](#before-either-stdio-client) first. Tested with Codex CLI
0.178.0.

### Record the prior state

```sh
shasum -a 256 ~/.codex/config.toml
codex mcp list
```

Keep the hash and list output to verify the rollback.

### Add and check

```sh
codex mcp add rustgrid -- /absolute/path/to/rustgrid-agent --config /absolute/path/to/dedicated-config.json mcp serve
codex mcp get rustgrid
```

`codex mcp get rustgrid` shows `transport: stdio` and the arguments after
`--`. For a [project-scoped key](#project-scoped-keys), pass
`--env RUSTGRID_MCP_PROJECT_ID=<uuid>` to `codex mcp add`, or add this table
to `~/.codex/config.toml`:

```toml
[mcp_servers.rustgrid.env]
RUSTGRID_MCP_PROJECT_ID = "<uuid>"
```

If the first launch times out, add `startup_timeout_sec = 30` to the
`[mcp_servers.rustgrid]` table.

To try the server once without changing the configuration, pass it with
`-c` overrides:

```sh
codex exec \
  -c 'mcp_servers.<name>.command="/absolute/path/to/rustgrid-agent"' \
  -c 'mcp_servers.<name>.args=["--config", "/absolute/path/to/dedicated-config.json", "mcp", "serve"]' \
  "<prompt>"
```

If another server named `rustgrid` uses a broader key, use a different
`<name>`, or add `-c mcp_servers.rustgrid.enabled=false`, so the check runs
with the read-only key.

### Roll back

```sh
codex mcp remove rustgrid
shasum -a 256 ~/.codex/config.toml
codex mcp list
```

The hash matches the one recorded before adding, and `rustgrid` is no longer
listed. Then [remove the credential](#remove-the-credential).

## Claude Code

From the target project, use the [Claude Code MCP CLI](https://code.claude.com/docs/en/mcp).
Complete [the shared steps](#before-either-stdio-client) first. Tested with
Claude Code 2.1.347.

### Record the prior state

```sh
claude mcp list
```

Keep the output to verify the rollback.

### Add and check

```sh
claude mcp add --scope local rustgrid -- /absolute/path/to/rustgrid-agent --config /absolute/path/to/dedicated-config.json mcp serve
claude mcp get rustgrid
```

`claude mcp get rustgrid` shows `Status: ✔ Connected`. For a
[project-scoped key](#project-scoped-keys), put
`-e RUSTGRID_MCP_PROJECT_ID=<uuid>` after the server name and before `--`.
`-e` takes several values, so placed before the name it swallows the name:

```sh
claude mcp add --scope local rustgrid -e RUSTGRID_MCP_PROJECT_ID=<uuid> -- /absolute/path/to/rustgrid-agent --config /absolute/path/to/dedicated-config.json mcp serve
```

`claude mcp get rustgrid` then lists the variable under `Environment`.

To try the server once without changing the configuration, write a file
such as `rustgrid-mcp.json`:

```json
{
  "mcpServers": {
    "rustgrid": {
      "command": "/absolute/path/to/rustgrid-agent",
      "args": ["--config", "/absolute/path/to/dedicated-config.json", "mcp", "serve"],
      "env": {"RUSTGRID_MCP_PROJECT_ID": "<uuid>"}
    }
  }
}
```

Omit `env` for a tenant-wide key. Then run:

```sh
claude -p "<prompt>" --mcp-config rustgrid-mcp.json --strict-mcp-config
```

`--strict-mcp-config` ignores every other configured server, including
another one named `rustgrid`. If session tracing is installed, link the
session with `/rustgrid-link KEY` before prompting.

### Roll back

```sh
claude mcp remove --scope local rustgrid
claude mcp list
```

The list matches the output recorded before adding. Then
[remove the credential](#remove-the-credential).

## Remote operator setup

Use a dedicated deployment for one mapped subject and tenant. An external
OAuth authorization server handles client registration, login and consent.
The RustGrid service acts as a resource server. Provision a dedicated
project-scoped, read-only API key with `tickets:read` and a separate
introspection client credential via the deployment secret manager. Remote
MCP requires the backend's `GET /api/v1/api-keys/self?project_id=…` contract
(RUSTGRID-170); it does not fall back to a tenant-wide credential or
`/account/me`. Local STDIO is unchanged.

| Environment variable | Value |
| --- | --- |
| `RUSTGRID_MCP_RESOURCE` | Public HTTPS endpoint, for example `https://mcp.example.com/mcp` |
| `RUSTGRID_MCP_ISSUER` | Exact HTTPS issuer |
| `RUSTGRID_MCP_INTROSPECTION_URL` | HTTPS RFC 7662 endpoint accepting client_secret_basic |
| `RUSTGRID_MCP_CLIENT_ID`, `RUSTGRID_MCP_CLIENT_SECRET` | Introspection client credentials |
| `RUSTGRID_MCP_SUBJECT`, `RUSTGRID_MCP_TENANT` | OAuth sub and tenant_id matching the dedicated key's verified user_id and tenant_id |
| `RUSTGRID_MCP_PROJECT_ID` | Required project UUID, verified against the dedicated key at startup |
| `RUSTGRID_MCP_READ_API_KEY` | Dedicated project-scoped read-only backend key for this identity |

Use absolute HTTPS URLs without userinfo, query or fragment. Configure the
agent's HTTPS RustGrid API URL. Set the exact trusted browser origin for
this deployment. The following origin is an example.

```sh
rustgrid-agent mcp http --port 8787 --origin https://client.example.com
```

Terminate TLS at a trusted reverse proxy on the same host. Route the
resource path and `/.well-known/oauth-protected-resource/mcp` for the
example above to the loopback listener. Preserve Authorization, Origin,
MCP-Session-Id and MCP-Protocol-Version. Disable response caching and redact
authorization headers, session identifiers and tool payloads in logs.

Introspection must report an active Bearer token, matching issuer and
resource audience, future expiry, valid optional nbf, subject, tenant_id,
client_id and the rustgrid:read scope. Do not forward the client bearer token
to RustGrid. Verify invalid, expired, wrong-audience and revoked tokens are
denied. Check that a second identity cannot use a session established by
the first.

### What the remote surface can do

The HTTP listener serves every client through one boundary, whatever
credential or client it was started with. RustGrid still checks every
request; these limits hold in the agent as well.

| Limit | Behaviour |
| --- | --- |
| Authentication | Every request to the resource path is introspected before anything else happens. A missing, malformed or inactive token gets 401 with the bearer challenge, a duplicated `Authorization` header 400, a token without `rustgrid:read` 403, and an unreachable issuer 503. None of them gets a session or a tool reply. Only the OAuth metadata document is served without a token. |
| Identity | Only the configured `sub` and `tenant_id` are served. Any other subject or tenant gets 403, and cannot use a session another identity opened. |
| Read-only | Discovery lists `rustgrid_status`, `get_project`, `list_project_members`, `list_tickets`, `search_tickets`, `get_ticket`, `get_ticket_activity` and `list_comments`. No write, dispatch or approval tool exists on this transport, and `--approve-once` does not apply to it. |
| Project, refused locally | Reads are pinned to `RUSTGRID_MCP_PROJECT_ID`. A request that names another project is refused before RustGrid is asked: another project's UUID in a project route or in the `project_id` filter, a project key, and every RustGrid path outside the short list this transport reads. Ticket listings and searches always carry that project as their filter. |
| Project, checked after the read | A ticket UUID does not say which project it belongs to, so the agent has to read the ticket first. The answer is passed on only if it is that ticket and RustGrid places it in the bound project; a ticket of another project is read from RustGrid and then discarded. The ticket's activity and comments are read only after that check. |
| Returned records | A page is passed on whole or not at all. Every ticket in a listing or search result must name the bound project, every comment and activity record must name the ticket that was asked for, every member record and the project record must name the bound project. One record that is missing that field, has a malformed value or names something else refuses the whole answer, including its totals and cursor. An empty page is passed on as an empty list without its totals. |

Every refusal by this boundary reads "Tool unavailable" and says nothing
about whether the object exists.

The worker, agent-run, usage, evidence, project-health and equilibrium tools
are local STDIO tools only. Pass the project UUID, not its key, to
`get_project`, `list_project_members` and the `project_id` filter.

### What has and has not been validated

These limits are proved by the agent's own tests against a synthetic
RustGrid. They are not evidence about a deployment. The remote transport has
never been publicly deployed: the AGENT-92 pilot ran on an isolated VM over
loopback, behind no public ingress, and its wrong-audience evidence is still
outstanding. No MCP client has been validated against this transport; the
[compatibility matrix](mcp-compatibility-matrix.md) holds the status of each
row. Nothing here authorizes a public endpoint, a broader credential or a
production rollout.

### Roll back the remote transport

The remote listener is separate from STDIO. Rolling it back does not
affect Codex or Claude Code sessions started with `rustgrid-agent mcp serve`.

1. Stop the `rustgrid-agent mcp http` process and disable its service unit,
   so it does not restart.
2. Remove the reverse-proxy routes for the resource path and its
   `/.well-known/oauth-protected-resource` metadata, then reload the proxy.
   Check that the public endpoint no longer reaches the listener.
3. In the authorization server, disable or delete the MCP OAuth client and
   revoke its grants, access tokens and refresh tokens. The listener checks
   every request with introspection and caches no verdicts, so a revoked
   token stops working on the next request of any session that is still open.
4. Revoke `RUSTGRID_MCP_READ_API_KEY` in RustGrid and the introspection
   client credential, then delete both from the secret manager.
5. Run `rustgrid-agent mcp serve` from a local client, or use the
   [acceptance checks](#acceptance-checks-for-each-client), to confirm that
   STDIO still works with the local key store.

To restore the service, provision new credentials and repeat the setup above.
Do not reuse revoked values.

### Verify an authorized HTTPS deployment

Use Python 3.9+ from the repository root. Replace the examples with the
approved resource, exact issuer, allowed browser origin and a readable test
ticket. Enter a short-lived OAuth access token at the hidden prompt. Keep
the RustGrid API key and introspection secret on the server.

```sh
python3 scripts/mcp_http_smoke.py --resource https://mcp.example.com/mcp \
  --issuer https://issuer.example.com --origin https://client.example.com \
  --ticket TEST-1
```

The probe checks public metadata, the bearer challenge and rejection of an
untrusted origin before prompting. It verifies authenticated discovery,
read-only tool annotations and identical ticket reads by key and UUID.
It deletes its own temporary MCP session and checks that reuse fails.
No ticket fields or credentials are printed. Run against a stable ticket
because concurrent edits may change the result. A passing probe covers
the server, leaving client sign-in and negative token tests separate.

Run `python3 -B scripts/test_mcp_http_smoke.py` for offline probe tests.

## ChatGPT

Follow the [ChatGPT connection guide](https://developers.openai.com/apps-sdk/deploy/connect-chatgpt/).
From Plugins, use the plus menu to add a custom MCP server. Supply the actual
HTTPS resource URL including its path, choose OAuth, and review the permission
warning and discovered tools before installing. Select the plugin with
`@` in a new conversation. If workspace policy prevents custom plugins,
ask the administrator to review availability. Remove the plugin and revoke
the OAuth grant to disconnect.

## Acceptance checks for each client

1. Record the client version, server commit, transport and test project.
2. Discover tools. Local sessions without credentials should show only
   rustgrid_status. Check the executable path and OS key store if reads are missing.
3. Ask for one authorized test ticket by exact key and compare its UUID with
   the same record read by UUID. Record only the outcome.
4. Verify read-only discovery excludes mutation and dispatch. Never send a
   real write to test a denial. Use the mocked authorization tests instead.
5. For HTTP, verify discovery and authentication separately. Check issuer,
   audience, scope and identity mapping if reads fail. Refresh discovery
   after server changes. Document any untested combination explicitly.
