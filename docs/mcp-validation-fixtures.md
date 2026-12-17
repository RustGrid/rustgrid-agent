# MCP validation fixtures and credential register

Shared starting state for the client and transport validation tickets under
epic AGENT-74. Record **identifiers only**. Never write a credential value,
bearer token, or key here, in a ticket, or in a log. Values live in the OS
keychain, the owner-only credential file, or the operator's secret store.

This register describes the disposable local STDIO fixture, not a staging
deployment. Tenant and workspace identifiers and the operator-designated
cross-tenant ticket are recorded only in the private AGENT-88 evidence.
Remote OAuth is deferred to AGENT-92.

## Fixtures

| Fixture | Purpose | Key | UUID |
| --- | --- | --- | --- |
| Test project (non-production) | In-scope target for local checks | `MCPVAL` | `2c6e1b39-3827-49c5-9853-b01d43a61dfc` |
| Known ticket in the test project | Read and refused-write target | `MCPVAL-1` | `110b3d3f-4118-4d5a-807d-468f420deefd` |
| Out-of-scope project, same tenant | Negative project-isolation check | `MCPVALOUT` | `9fe84bec-0ac7-4397-9829-8cd4bae6e6b6` |
| Out-of-scope tenant | Negative tenant-isolation check | Private AGENT-88 evidence | Not published |

Rules: the test project holds only disposable data; the known ticket's title
and description carry no sensitive content; every API key below is created
with `project_id` set to the test project (RustGrid API keys carry a project,
not a membership), so the isolation checks test a key that is limited to it.

## Credential register

| Name | Auth path | Minimum scopes | Can write | Used by | Created | Revoke |
| --- | --- | --- | --- | --- | --- | --- |
| `mcp-val-readonly-key` | API key, STDIO; `project_id` = test project | `projects:read`, `projects:list`, `tickets:read`, `tickets:list`, `tickets:search`, `comments:read` | No | Codex and Claude Code STDIO checks (AGENT-78, AGENT-79) | 2026-12-17, dedicated `mcp-val-readonly` config | API key revoke, below |
| `mcp-val-oauth-readonly` | Scoped OAuth client (after AGENT-73) | the same read scopes only | No | Claude Code, Codex and ChatGPT remote checks (AGENT-80, AGENT-81, AGENT-82) | Not provisioned; deferred to AGENT-92 | OAuth revoke, below |

Why these scopes: the MCP read tools resolve a ticket key through
`GET /tickets?q=` (`tickets:list`), search through `GET /tickets/search`
(`tickets:search`), and a project key through `GET /projects?q=`
(`projects:list`). Without them, retrieval by key and search fail with 403,
and the matrix would record a credential mistake as a client failure. None of
these scopes can write.

Where a value is stored: each credential is stored with
`rustgrid-agent --config PATH api-key set` against a dedicated config file per
credential, or in the operator's secret store. The register records the config
path alias, never the value.

Never broaden a credential beyond the scopes listed. The AGENT-74 checks need
no credential that can write: refused writes use the read-only credentials
above. If a later check needs more, create a separate credential, add a row,
and name the ticket that requires it.

## Refused-write evidence

For each read-only credential, against the known ticket only, attempt a
write and record the result (HTTP status or MCP error, timestamp, credential
name, ticket key and UUID). Do not paste response bodies that echo secrets.

```sh
rustgrid-agent --config /path/to/readonly-config.json api POST \
  /tickets/<KNOWN-TICKET-UUID>/comments --input comment.json
```

Use the ticket's UUID. The `/tickets/{id}` routes accept only a UUID: a ticket
key such as `ABC-1` is refused with `400 Bad Request` before any permission
check runs, so a 400 is not evidence of a refused write.

Expected: refused with a permission error (403), and the ticket's comments and
version are unchanged on re-read with an authorized credential.

| Credential | Attempt | Result | Date |
| --- | --- | --- | --- |
| `mcp-val-readonly-key` | Comment on `MCPVAL-1` by UUID | 403; version 0 and zero comments unchanged | 2026-12-17 19:45 UTC |
| `mcp-val-oauth-readonly` | Not attempted | Deferred to AGENT-92 | Not run |

## Revocation

1. API key: revoke it server-side first, in the API keys settings or with
   `DELETE /api-keys/{id}`. Then run
   `rustgrid-agent --config PATH api-key remove` to delete the local copy.
   Local removal alone does not invalidate the key.
2. OAuth client: revoke the client and its grants in the authorization
   provider, then delete any stored token from the client's store.
3. Remove any project membership or OAuth grant created for the credential.
4. Confirm: a read with the revoked credential returns 401 or 403.
5. Mark the register row `Revoked` with the date.

Revoke every credential above when epic AGENT-74 closes.

## Version inventory

Capture on the machine that runs the validation, and link this section from
the epic.

| Component | Command | Version |
| --- | --- | --- |
| MCP server / `rustgrid-agent` | `rustgrid-agent --version` | 1.22.3 (release tag resolves to `039b0600`; CLI reports version only) |
| MCP protocol revision | `docs/mcp.md` smoke test | 2025-11-25 |
| Codex | `codex --version` | 0.178.0 |
| Claude Code | `claude --version` | 2.1.347 |
| ChatGPT | Settings, plan and connector UI date | Not exercised on this local STDIO fixture |
| OS | `uname -srm` | Darwin 27.2.0 arm64 |
| Runtime | `rustc --version` | 1.100.1 |

## Follow-ups

Unrelated MCP defects found while validating become separate tickets with
reproduction evidence. Do not add transports or client capabilities to make a
matrix entry pass.
