# MCP compatibility matrix and evidence rules

This document defines the compatibility matrix that every MCP validation ticket
records against, the meaning of each result, and how evidence is captured and
redacted. The client setup steps live in [the client guide](mcp-clients.md);
the local smoke test lives in [mcp.md](mcp.md). The test project, known ticket,
out-of-scope project and tenant, and the read-only credentials every check uses
are recorded in [the validation fixtures](mcp-validation-fixtures.md).

## Matrix

Every client and transport combination has one row. Rows that cannot exist are
still listed so that nobody has to infer their status.

| Client | Transport | Auth mode | Result | Client version | Evidence |
| --- | --- | --- | --- | --- | --- |
| Codex | Local STDIO | Local key store | Unverified | 0.178.0 (guide steps validated; by-key check pending on a release with #213) | AGENT-79 ticket comments |
| Codex | Remote Streamable HTTP | Scoped OAuth | Unverified | Not recorded | Not recorded |
| Claude Code | Local STDIO | Local key store | Unverified | 2.1.347 (guide steps validated; by-key check pending on a release with #213) | AGENT-78 ticket comments |
| Claude Code | Remote Streamable HTTP | Scoped OAuth | Unverified | Not recorded | Not recorded |
| ChatGPT | Local STDIO | Not applicable | Unavailable | Not applicable | See [known-unavailable rows](#known-unavailable-rows) |
| ChatGPT | Remote Streamable HTTP | Scoped OAuth | Blocked | Not recorded | Hosted check pending; see [client guide](mcp-clients.md#chatgpt) |

Result values are set per row, not per client. A client name alone never means
"verified". The table is a summary: the evidence file a row references holds
every field in [row fields](#row-fields), and a row without all of them is not
Verified.

### Row fields

Each row a validation ticket records must include all of these fields:

| Field | Content |
| --- | --- |
| Client version | Exact output of the client's version command, or `Not recorded` with a reason |
| Transport | `Local STDIO` or `Remote Streamable HTTP` |
| Auth mode | `Local key store` or `Scoped OAuth`; `Not applicable` only for unavailable rows |
| Prerequisites | Executable path or HTTPS URL, key store or OAuth provider, client plan or plugin allowance |
| Minimum permission set | The read-only scopes or key permissions the test used, nothing broader |
| Environment constraints | OS, server commit, debug or release build, test tenant and project |
| Result | One of the statuses in [status definitions](#status-definitions) |
| Limitations | Every check not run and every behaviour not exercised |
| Evidence reference | Path under the evidence directory, or the ticket comment that holds it |

## Status definitions

| Status | Meaning |
| --- | --- |
| Verified | All checks in [the verified bar](#the-verified-bar) passed for this exact client version, transport, and auth mode. |
| Failed | A required check ran and did not pass. Record the failure and the ticket filed for it. |
| Blocked | A check could not run because of a prerequisite the team controls, such as a missing plugin allowance or unreachable ingress. Name the prerequisite. |
| Unavailable | The client cannot use this transport at all. Record the version and the reason. |
| Unverified | No complete run has been recorded. This is the default for every row. |

Partial success is never verified. Discovery passing with reads missing is
Failed, not Verified. A client that reports "connected" without a discovery and
retrieval run is Unverified.

## The verified bar

A row is Verified only when all of these pass on the same client version,
transport, and auth mode, against the same server commit:

1. **Discovery.** The client lists the server's tools. For a local session
   without credentials, only `rustgrid_status` appears.
2. **Exact retrieval.** One authorized test ticket is retrieved by exact key and
   by UUID, and the two records match.
3. **Denied read-only write.** Through the client under test, attempt one write
   with the read-only credential against the known ticket's UUID, following
   [refused-write evidence](mcp-validation-fixtures.md#refused-write-evidence).
   It must be refused by authorization (403 or the MCP permission error), and a
   re-read with an authorized credential must show the ticket's version and
   comments unchanged. Only the known ticket in the test project is ever the
   target, and only read-only credentials are used, so nothing can be mutated.
   A 400 (for example, a ticket key in a UUID route) is not a denial.
4. **Isolation.** Reads stay inside the test project: the credential cannot
   read the out-of-scope project in the same tenant, and cannot read the
   out-of-scope tenant's ticket.
5. **Redaction review.** The evidence passes the [redaction checklist](#redaction-checklist)
   and the scripted scan, when it is available.

Each check records a pass or fail with a short note. Do not record the content
of a ticket beyond its key, UUID, and title.

## Evidence conventions

- **Location.** Evidence is stored under `docs/evidence/mcp/` in the repository
  only when it has passed the redaction checklist. Otherwise it is attached to
  the validation ticket, never committed. Raw transcripts and client logs stay
  out of the repository.
- **Naming.** `<client>-<transport>-<auth>-<yyyymmdd>.md`, using the lowercase
  slugs `codex`, `claude-code`, `chatgpt`, `stdio`, `http`, `oauth`, `local-key`.
  For example, `claude-code-stdio-local-key-20261217.md`.
- **Content.** Each evidence file holds the full matrix row (every field in
  [row fields](#row-fields)), the checks with pass or fail, the server commit,
  and the client version output. It never holds a raw
  request or response body.
- **Reference.** The row's evidence reference names the file or the ticket
  comment. Each validation ticket links the matrix row it updates.

## Redaction checklist

Review every evidence file and ticket comment before it is saved or posted.
Remove or replace each item that appears:

- [ ] Bearer tokens and `Authorization` headers
- [ ] API keys, including the dedicated MCP key and any key-store output
- [ ] OAuth authorization codes, access tokens, refresh tokens, and client secrets
- [ ] OAuth state, PKCE verifiers, and session identifiers such as `MCP-Session-Id`
- [ ] Cookies and `Set-Cookie` values
- [ ] User email addresses, tenant names, and tenant identifiers other than those recorded in [the validation fixtures](mcp-validation-fixtures.md)
- [ ] Ticket titles, descriptions, comments, and attachment names beyond the test ticket's key and UUID
- [ ] Local absolute paths that reveal a person's account name
- [ ] Hostnames or URLs that include credentials or query strings

Replace removed values with a placeholder such as `<redacted:bearer>`. Keep the
placeholder kind so the reviewer can tell what was removed.

## Redaction scan

A scripted scan is not yet built; AGENT-83 adds it with the regression suites. Until it lands,
the redaction checklist above is the required review, and each validation ticket
records that the review was done by hand. When the scan exists, it runs before
any evidence is committed or posted, and a hit blocks the commit until the
evidence is redacted.

## Known-unavailable rows

These combinations are not verified. Do not present them as verified in
a matrix, release note, or ticket.

### ChatGPT, local STDIO

- **Client version:** Not applicable. ChatGPT is a hosted client.
- **Reason:** ChatGPT connects to custom MCP servers only over a public HTTPS
  endpoint, as described in the [ChatGPT connection guide](https://developers.openai.com/apps-sdk/deploy/connect-chatgpt/).
  It cannot launch a local executable.
- **Result:** Unavailable. No STDIO check is run for this client.

### Remote rows not yet tested

Remote Streamable HTTP with scoped OAuth is listed for Codex and Claude Code,
and is Unverified for both. A row changes to Verified only after a full
validation run. It does not change because the client is able to reach the
endpoint.
