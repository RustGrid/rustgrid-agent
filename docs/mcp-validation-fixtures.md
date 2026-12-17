# MCP validation fixtures and credential register

Shared starting state for the client and transport validation tickets under
epic AGENT-74. Record **identifiers only**. Never write a credential value,
bearer token, or key here, in a ticket, or in a log. Values live in the OS
keychain, the owner-only credential file, or the operator's secret store.

Fill every `TBD` below when the fixture is created, in the pull request that
records it. A `TBD` means the fixture has not been created yet; no matrix
entry may rely on it.

## Fixtures

| Fixture | Purpose | Key | UUID |
| --- | --- | --- | --- |
| Test project (non-production) | In-scope target for every check | TBD | TBD |
| Known ticket in the test project | Read and refused-write target | TBD | TBD |
| Out-of-scope project, same tenant | Negative project-isolation check | TBD | TBD |
| Out-of-scope tenant | Negative tenant-isolation check | TBD | TBD |

Rules: the test project holds only disposable data; the known ticket's title
and description carry no sensitive content; credentials below are members of
the test project only.

## Credential register

| Name | Auth path | Minimum scopes | Can write | Used by | Created | Revoke |
| --- | --- | --- | --- | --- | --- | --- |
| `mcp-val-readonly-key` | API key, STDIO | `projects:read`, `tickets:read`, `comments:read` | No | Codex and Claude Code STDIO checks | TBD | API key revoke, below |
| `mcp-val-oauth-readonly` | Scoped OAuth client (after AGENT-73) | read scopes only | No | ChatGPT and HTTP checks | TBD | OAuth revoke, below |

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
| `mcp-val-readonly-key` | Comment on known ticket | TBD | TBD |
| `mcp-val-oauth-readonly` | Comment on known ticket | TBD | TBD |

## Revocation

1. API key: in AgentOps, open the key's settings and revoke it, or run
   `rustgrid-agent --config PATH api-key remove` to delete the local copy. Local
   removal alone does not invalidate the key; always revoke it server-side first.
2. OAuth client: revoke the client and its grants in the authorization
   provider, then delete any stored token from the client's store.
3. Remove the credential's project membership if it was granted.
4. Confirm: a read with the revoked credential returns 401 or 403.
5. Mark the register row `Revoked` with the date.

Revoke every credential above when epic AGENT-74 closes.

## Version inventory

Capture on the machine that runs the validation, and link this section from
the epic.

| Component | Command | Version |
| --- | --- | --- |
| MCP server / `rustgrid-agent` | `rustgrid-agent --version` | TBD (commit TBD) |
| MCP protocol revision | `docs/mcp.md` smoke test | 2025-11-25 |
| Codex | `codex --version` | TBD |
| Claude Code | `claude --version` | TBD |
| ChatGPT | Settings, plan and connector UI date | TBD |
| OS | `uname -srm` | TBD |
| Runtime | `rustc --version` | TBD |

## Follow-ups

Unrelated MCP defects found while validating become separate tickets with
reproduction evidence. Do not add transports or client capabilities to make a
matrix entry pass.
