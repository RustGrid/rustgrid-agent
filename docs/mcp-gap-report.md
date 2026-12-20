# MCP validation gap report

State of the MCP client validation (epic AGENT-74) on 2026-12-20, written for
its close-out ticket AGENT-85. It lists what is verified, what is not, what
that means for a user, and the step a person has to take for each open item.
The status of each client and transport is in
[the compatibility matrix](mcp-compatibility-matrix.md); this report does not
change any row.

Nothing here is verified by this report itself. Each "verified" below points
at the run that verified it.

## Verified

| What | Evidence | Limits |
| --- | --- | --- |
| Claude Code 2.1.347 over local STDIO with a project-scoped read-only key | AGENT-78 comments, 2026-12-18; matrix row set in #223 | rustgrid-agent 1.23.0 on macOS arm64 only |
| Codex CLI 0.178.0 over local STDIO with a project-scoped read-only key | AGENT-79 comments, 2026-12-18; matrix row set in #223 | rustgrid-agent 1.23.0 on macOS arm64 only |
| The read-only key is refused a write and the fixture ticket is unchanged | AGENT-88 evidence, 2026-12-17; repeated in AGENT-78 and AGENT-79 | Through the API with the same key. Neither client is offered a write tool, so no write was attempted through a client |
| A ticket of another project in the same tenant is refused; a ticket of another tenant returns 404 with no data | AGENT-88, AGENT-78, AGENT-79 | The other tenant's ticket is attested by the operator. A masked 404 does not itself prove that the ticket exists |
| Contract, MCP and CLI regression suites | AGENT-83: 116 tests at `4b2ce7a1` | Source build of that commit. The suites run again in every local check of the repository |
| Setup, credential removal and rollback steps for Codex and Claude Code over STDIO | [client guide](mcp-clients.md), #215 | Written from the 1.22.3 run; the key lookup was repeated on 1.23.0 |

## Not verified

| Gap | Impact on a user | The step a person must take | Tracked in |
| --- | --- | --- | --- |
| Claude Code, Codex and ChatGPT over remote Streamable HTTP with scoped OAuth: no client has been run | Remote MCP cannot be offered or documented as working. Only local STDIO is supported | The operator completes AGENT-92: finish the issuer pilot, including the wrong-audience case, on approved infrastructure; provision the `mcp-val-oauth-readonly` client and a project-scoped read-only backend key in the operator's secret manager; hand the endpoint to the client checks. Then one run per client against [the verified bar](mcp-compatibility-matrix.md#the-verified-bar) | AGENT-92, then AGENT-80, AGENT-81, AGENT-82 |
| ChatGPT cannot reach any RustGrid MCP server | ChatGPT users have no integration at all: it cannot launch STDIO, and no public HTTPS endpoint exists | A decision by the operator to approve a public, allowlisted endpoint (AGENT-100), and a ChatGPT workspace whose administrator allows custom connectors. Until both exist the row stays Blocked | AGENT-82, AGENT-100 |
| Remote access is one fixed identity, tenant and project per deployment | A remote deployment serves one user. Two customers cannot share it | Per-user authorization has to be designed and built on the issuer contract from AGENT-92; it likely needs a backend change | AGENT-99 |
| <a id="local-stdio-on-1240"></a>Local STDIO on rustgrid-agent 1.24.0 has not been rerun with either client | 1.24.0, the current release, is not a verified server version. The STDIO code path did not change in 1.24.0 by intent, but that is not evidence | A person at the validation Mac reruns AGENT-78 and AGENT-79 on 1.24.0, present to answer any macOS Keychain prompt for the `mcp-val-readonly` config, and with a ticket to link the Claude Code session to. See [why it was not rerun](#why-1240-was-not-rerun) | AGENT-78, AGENT-79 (reopen or add a follow-up) |
| No evidence file is committed under `docs/evidence/mcp/` | The matrix points at ticket comments. A reader without ticket access cannot check a row | For each verified row, write the evidence file in the format of the matrix, run `scripts/mcp_redaction_scan.py` on it, read the checklist, and commit it | AGENT-85 |
| The final redaction review has not been done | A leaked identifier in a ticket comment would go unnoticed | A person reads the comments of AGENT-76 to AGENT-96 against the checklist. The scan found nothing in the descriptions and comments of AGENT-74 to AGENT-85, AGENT-88, AGENT-92, AGENT-93, AGENT-95 and AGENT-96 as read through the API on 2026-12-20, but it cannot recognize tenant names, tenant identifiers or ticket content | AGENT-85 |
| `mcp-val-readonly-key` is still active | A read-only key to the fixture project stays valid on one Mac. It was created on 2026-12-17 to expire after 30 days | The workspace owner revokes it in Settings, Agent keys, then runs `rustgrid-agent --config <mcp-val-readonly config> api-key remove`, then confirms that a read with it returns 401 or 403, and marks the register row Revoked | AGENT-85 |
| Guides for ChatGPT and for the remote transport are unvalidated | The remote and ChatGPT sections of the client guide describe intended steps, not tested ones | Rewrite both sections from the runs of AGENT-80 to AGENT-82 once they exist, including removal and rollback as run | AGENT-84 |

## Limits found while validating

These are behaviours of the product, not missing runs. None has a ticket of
its own yet; each needs a person to decide whether it gets one.

| Behaviour | Impact | Recommended follow-up |
| --- | --- | --- |
| A project-scoped key cannot call `GET /projects?q=` | A project key such as `MCPVAL` cannot be used in `get_project`, `list_project_members` or a `project_id` filter; the UUID must be passed | Backend: let a project-scoped key resolve its own project's key, or document the UUID as the only form |
| A ticket read has no `key` field; the ticket key is returned as `project_key` | A client that looks for `key` reports the key as missing (seen in the AGENT-78 run) | Backend: add `key` to the ticket response, or rename in the MCP reply |
| A denied read answers "Tool unavailable" | A user cannot tell a denial from a server fault (raised in the AGENT-78 run) | Decide whether a distinct "not accessible" message is acceptable without revealing that an object exists |
| The STDIO server can stall at `tools/list` while it reads the local key store | A client reports the server as unavailable. First seen with a source build (AGENT-96, cause not established); seen again on 2026-12-20, see below | Give the key-store read a bounded wait and a clear error; establish the cause |
| On a machine with RustGrid session tracing installed, every Claude Code session must be linked to a ticket and is recorded on it | A validation run writes a session record to a real ticket, and an unlinked prompt is blocked | Keep a dedicated ticket in the fixture project for validation sessions, and name it in the fixtures register |

## Why 1.24.0 was not rerun

A rerun of the two STDIO rows was attempted on 2026-12-20 from an unattended
agent session and stopped before any client was started:

- The documented server-process smoke test, with the installed
  rustgrid-agent 1.24.0, the existing `mcp-val-readonly` config and
  `RUSTGRID_MCP_PROJECT_ID` set to the fixture project, answered `initialize`
  and then timed out waiting for `tools/list` (100 seconds). That is the
  point where the server looks up the local credential, before any request
  to RustGrid. The timing alone does not identify a macOS Keychain prompt,
  but nobody was present to answer one, and an agent must not answer one.
  The cause was not investigated further; the symptom matches AGENT-96.
- Claude Code on this machine runs under managed tracing hooks. A validation
  session would have to be linked to a ticket and would be recorded on it,
  which is a write to a real project that the rerun was not allowed to make.

The timeout is an observation about the server process alone. It is not a
client result, it does not show that either client fails on 1.24.0, and it
does not confirm a Keychain cause. No client was run, nothing is claimed for
1.24.0, and the two rows stay Verified for 1.23.0 only.

## What closing the epic needs

AGENT-74 can close when the three remote rows are each Verified, Failed or
knowingly left Blocked by a recorded decision; the evidence files and the
final redaction review exist; the guides are rewritten from the remote runs;
and the validation key is revoked. Every one of those steps needs a person:
the operator for AGENT-92, the endpoint and the credentials, and the
workspace owner for the revocation.
