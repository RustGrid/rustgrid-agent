# Connect an MCP client

Run the [local smoke test](mcp.md) before registering a server. Select a
binary built from the intended commit. A passing harness checks the server
process only. No live client sign-in or hosted deployment is implied.

| Client | Connection to test | Prerequisite | Verification status |
| --- | --- | --- | --- |
| Codex | STDIO | Local executable and key store accessible from the client | 0.178.0 app-server discovered tools |
| Claude Code | STDIO | Local executable and key store accessible from the client | 2.1.347 CLI reported connected |
| ChatGPT | Streamable HTTP | Allowed custom plugins, HTTPS ingress and OAuth provider | Hosted check pending |

Local checks used isolated macOS configurations and the debug build of
`5426f22`. Authenticated ticket retrieval and denied writes remain unverified
in each client. The HTTP transport fixture covers these operations in process.
It does not exercise hosted OAuth or ChatGPT.

Record every validation against the [compatibility matrix](mcp-compatibility-matrix.md),
using its status definitions, verified bar, evidence rules and redaction checklist.
See also [validation fixtures and credential register](mcp-validation-fixtures.md).

## Codex

In [Codex MCP settings](https://developers.openai.com/codex/mcp/), set a
local server with this entry in `~/.codex/config.toml`. Replace the path.

```toml
[mcp_servers.rustgrid]
command = "/absolute/path/to/rustgrid-agent"
args = ["mcp", "serve"]
```

Restart the client and inspect the server in MCP settings. For a nondefault
configuration, put `"--config", "/absolute/path/to/config.json"` before
`"mcp"` in the argument list. To remove the server, remove its table and restart.

## Claude Code

From the target project, use the [Claude Code MCP CLI](https://code.claude.com/docs/en/mcp).

```sh
claude mcp add --transport stdio rustgrid -- /absolute/path/to/rustgrid-agent mcp serve
claude mcp list
```

Inspect the connection using `/mcp`. Remove it from the same project with
`claude mcp remove rustgrid`. Do not add a credential to the command line.

## Remote operator setup

Use a dedicated deployment for one mapped subject and tenant. An external
OAuth authorization server handles client registration, login and consent.
The RustGrid service acts as a resource server. Provision a restricted
read-only API key and a separate introspection client credential via the
deployment secret manager.

| Environment variable | Value |
| --- | --- |
| `RUSTGRID_MCP_RESOURCE` | Public HTTPS endpoint, for example `https://mcp.example.com/mcp` |
| `RUSTGRID_MCP_ISSUER` | Exact HTTPS issuer |
| `RUSTGRID_MCP_INTROSPECTION_URL` | HTTPS RFC 7662 endpoint accepting client_secret_basic |
| `RUSTGRID_MCP_CLIENT_ID`, `RUSTGRID_MCP_CLIENT_SECRET` | Introspection client credentials |
| `RUSTGRID_MCP_SUBJECT`, `RUSTGRID_MCP_TENANT` | OAuth sub and tenant_id matching the dedicated key's /account/me user_id and tenant_id |
| `RUSTGRID_MCP_READ_API_KEY` | Dedicated backend key for this identity |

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
