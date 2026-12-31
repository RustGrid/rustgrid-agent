# Standard source mode (AGENT-114)

How the worker reads a Standard site's source and hands it back, on the
managed route of rustgrid ADD-731. The contract below is the backend's, read
from rustgrid `main` at `7f4952036a38695af2af60e17f4b83dfb6aa50ce`
(`crates/ticket-http/src/agents/standard_source.rs`,
`docs/standard_sites.md`, `apps/openapi.current.json`), and checked against
that backend running: see [Proof](#proof).

Standard is off by default. With the opt-in, a delivered Standard run goes
through the same runner entry as every run: the run's agent session changes
the site in a private folder, and the worker hands the folder to RustGrid to
build. RustGrid does not deliver such a run yet: see
[What the backend must emit](#what-the-backend-must-emit). Nothing in this
mode advertises a capability, routes work, provisions a VM or spends money
by itself.

## The route

One route, relative to the worker API base, with the worker credential as
the bearer token:

| Call | Body | Answer |
| --- | --- | --- |
| `GET /agent-runs/{run_id}/standard-source` | none | `{"head": <revision or null>, "files": [{"path", "content_hex"}]}` |
| `POST /agent-runs/{run_id}/standard-source` | `{"expected_head", "files", "summary", "idempotency_key"}` | `{"revision", "release_id", "outcome", "version_id", "replayed"}` |

- The source is a whole file tree, never a patch. A file is its relative
  path and its bytes as lowercase hexadecimal. `head` is the revision the
  run builds on (forty hexadecimal digits), null before the site's first
  build, and it goes back as `expected_head`.
- RustGrid builds the site from the submitted tree (`rustgrid-site.json`
  names the recipe; the only builder takes the output folder as it is).
  No site code runs on the worker.
- `outcome` is `built` (a new preview version serves the new release) or
  `unchanged` (the latest preview already serves exactly this release;
  `version_id` is then null). `replayed` is true when RustGrid had already
  answered this very submission.
- The request has no other field: the backend refuses unknown ones.

## Admission and refusals

RustGrid decides who reaches a site, and the worker learns it on the wire.
A run is admitted to its site in the transaction that hands it to a worker
(ADD-739); the worker never admits itself, and nothing in the manifest or
the run's metadata can grant what the route refuses. The read comes first,
so a refused run ends before any site data exists on the machine: no folder
is made, no site step runs, nothing is submitted.

The worker reads only the `code` of a refusal (and `details.reason` of a
refused build), and reports fixed words of its own:

| Answer | Meaning | The run |
| --- | --- | --- |
| `403 standard_source_not_bound` | Not this run's managed worker (a RustGrid-made hosted VM holding the run under its lease, on a gateway model) | fails |
| `409 standard_run_not_admitted` | The run was not admitted to its site at its hand-over | fails |
| `409 standard_source_lineage_unknown` | The site's current version must be rebuilt by its owner first | fails |
| `409 source_head_moved` | The site moved since `expected_head`; nothing was recorded | fails |
| `409 idempotency_key_reused` | The key was used for another request | fails |
| `409 build_input_erased` | A file the build was made from was erased | fails |
| `400 site_build_refused` | The builder refused the tree; `details.reason` says why (`forbidden_file`, `recipe_missing`, `no_page`, `too_large`, …) | fails, naming the reason |
| `400 validation_failed` | A malformed request (path, hexadecimal, summary, key) | fails |
| `401`, `404`, `413`, `429`, `503 standard_builds_unavailable` | Credential not accepted; no such run or Standard off; body larger than the server takes; rate limited; builds not set up | fails |

A `5xx`, a `429` and a transport error are tried three times before they
are believed. A redirect is never followed: the credential and the site's
data stay on the run's origin.

## Retries and the idempotency key

The key is derived from the work:
`standard-source-<run id>-<sha256 of the head read, the summary, and every
file's path and digest>`. RustGrid compares a repeat by the run, the head,
the files and the summary, so:

- the same work sent again (the answer was lost, or the worker started
  over and reached the same tree) carries the same key and body and is
  answered with the first build, `replayed: true`: one build, not two;
- different work never carries an old key, so `idempotency_key_reused` is
  not an answer the worker expects to see.

Files are sent sorted by path, which keeps the request the same from one
attempt to the next.

## What the worker does

1. Refuses, before any request, unless: `RUSTGRID_STANDARD_ENABLED=1` is
   set on the worker process; the run's validated execution policy sets
   `source_mode` to `standard`, is a dedicated policy (no quality gates, no
   required workflows, not the agents API) and routes through the model
   gateway; and the worker is the disposable hosted VM bootstrapped for
   this very run. `source_mode: standard` in the run's metadata alone
   selects this path only to be refused on it, so an incomplete hand-over
   never falls through to repository work.
2. Reads the source. A refusal ends the run (above). If the response also
   includes the admitted run's accepted `submission`, validates it and ends
   with that delivery instead (see restart readback below).
3. Checks the tree it was served (paths by the contract's rule, which also
   keeps every file inside the site's folder; valid hexadecimal; no path
   twice or both file and folder) and writes it into the run's private site
   folder, `<workspace root>/<run id>/site`. A tree that fails the check is
   not written at all. What an earlier attempt of the run left there is
   deleted first, and the folder is deleted when the attempt ends, however
   it ends.
4. Runs the site step on that folder: the run's agent session (below). It
   answers whether it changed the site, and with a summary of the change
   for the owner (1 to 300 characters).
5. Reads the folder back as the whole new tree. A link, a device or a name
   the contract does not allow refuses the tree; nothing is left out
   silently. A tree or summary that holds the worker's own credential is
   never submitted.
6. Submits it on the head it read, and reports the typed outcome.

The run's states are the usual ones: preparing (the read), executing (the
session), verifying (the folder is checked), publishing (it is submitted),
then awaiting review (the preview RustGrid built waits for the site's
owner) and succeeded; or failed, blocked, cancelled or timed out. The step
log has the session's own steps and one `standard_build` step.

## Restart readback

The final #612 candidate
(`17678c8d2fbb11c94556cebfc3ac74e1e1ca40a9`) adds the opt-in GET query
`with_submission=true`. The bound run's own latest accepted submission is
served with the admitted head but no files. The receipt grants no files,
publication, or further work. A worker that does not opt in receives
`409 standard_submission_exists` instead of source to work on again.

The typed source adapter verifies the source answer and submission
(revision, release reference, outcome, preview-version relationship,
UTC timestamp and the exact preview status). A receipt's preview can be
`current`, `superseded`, `unavailable`, or `none`; these are distinct from
the historical acceptance of the source. A valid receipt is not a new
submission or a replayed POST. No stale/local journal or agent message
attests it, and no GET refusal is reinterpreted as delivery. Legacy
missing metadata is not evidence that a preview remains current.

**Worker candidate, not released:** the runner now asks for the opt-in GET.
A receipt that RustGrid says is `current` uses the existing settlement
through publishing and awaiting review, without executing a new session.
For `superseded`, `unavailable`, `none`, or a legacy receipt without
explicit preview status, a narrowly typed accepted-receipt proof allows
the local journal to finish from preparing. It uses the existing
`succeeded` run outcome with a historical summary, without pretending
there was a fresh publication or review. No ticket status is changed;
a run without a validated receipt cannot use this proof.

This depends on backend #625's server-derived settlement
(draft `505e34d16a80110e4bca082e6cb0cdfb4b796e3f`): completing work a
later preview replaced, or whose preview is gone, must not automatically
launch another step of the older change or ask the owner to review it.
The server holds an intermediate change, or reports a replaced last
step as idle with no retry. A current or unchanged result can progress
under the normal rules. Final merged backend qualification is required
before this worker candidate is reviewed for release.

The source and POST paths apply the final six limits (next section)
without treating a legacy server's fallback bounds as advertised server
capability. Synthetic loopback tests qualify the types and exact request
shape, including all four preview statuses, but are not a recording or
joint acceptance of the final backend.

## A session that changed nothing

Two different things, told apart by what RustGrid served:

| Served | The session | The run | `standard_build` step |
| --- | --- | --- | --- |
| No file (a site that was never built) | added nothing | **fails**: "The Standard site has no source yet and the agent session added none; nothing was built (standard_no_output)". It never reaches publishing or awaiting review, and nothing is submitted | failed, the same words |
| An existing site | verifiably left it as it is | succeeds as **unchanged**: "The agent session left the Standard site unchanged; its existing source and preview stand, and nothing was submitted". It ends from verifying: nothing is published and nothing new waits for review | completed, `outcome: unchanged`, `submitted: false` |

There is no site in the first case, so nothing was delivered and the run
says so, as a repository run whose agent produced no change and no evidence
does not end as delivered either. In the second case nothing is sent: a
submission would have RustGrid record a new revision, under the ticket's
title, that changes nothing, and `unchanged` from the route means "a new
revision whose release the preview already serves", which is not what
happened. The truthful record at RustGrid is the run itself: succeeded,
with the words above and the step's typed `unchanged`. The site's head,
its history and its preview are not touched.

The run's journal on the worker ends where RustGrid was told the run
ended. A run reaches succeeded only through publishing and awaiting review;
the one exception is this unchanged ending, which goes from verifying to
succeeded, and only for a run holding the proof that `standard::run` makes
in exactly this case (`LeftUnchanged`, handed to `Reporter::end_unchanged`).
A repository run has no such proof and cannot end succeeded from verifying.
The no-output run's journal ends blocked, as its last event does.

"Verifiably" is the session loop's own rule for every run: the agent's
no-change declaration counts only with a passing check on the unchanged
tree. A session that ends with neither a change nor that evidence fails as
any session does.

## The site step

The step is the implementation session every run has
(`execution::run_site_session` calls the same session loop as a repository
run): the agent command of the validated policy, a run-scoped model gateway
token, the run user of the disposable VM, the same limits, idle watchdog,
trace, usage report and stop handling. Nothing is a second implementation.

- **What it is given.** The site folder as its working directory, and a
  prompt made of the ticket's key, title and description, the run's
  instructions, and the rules of a site folder (the recipe, plain files
  only, no secrets, nothing outside the folder). Ticket attachments are not
  staged for it yet.
- **What it is not given.** The worker credential, the client, the worker's
  configuration, or any route to the site but the files in the folder. Its
  environment is the policy's allowlist and the gateway token, as for any
  run.
- **How its change is known.** The session loop tells what an agent changed
  by asking Git. For the length of the session the folder therefore has a
  scratch index (`git init`, its own identity, one commit of the tree as
  served). It is the session's change detection and nothing else: the
  worker deletes it before the folder is read back, a `.git` anywhere in
  the folder refuses the tree, and it is never sent. A site is stored and
  exchanged as its files; Git is not its format.
- **How it ends.** With the declaration every session ends with. RustGrid
  builds the site, so the agent defers validation to it
  (`RUSTGRID_FOCUSED_VALIDATION: DEFERRED_TO_WORKER` with a reason); no
  quality gate runs on the worker, and the policy must have none. A session
  that changed nothing is handled as
  [below](#a-session-that-changed-nothing). A session that fails ends the
  run with its own failure, as in any run.
- **The summary** is the ticket's title (whitespace folded, at most 300
  characters), as a repository run's commit is named after its ticket.

## Diagnostics

For the route and the site tree, only fixed words and the typed outcome
(`outcome`, `replayed`) reach the step log, the run's error and the ticket:
route bodies, file contents and RustGrid's own error messages do not. The
agent session reports what every session reports (its messages as ticket
updates, the paths it changed, its usage); that is the agent's own account
of its work, not the route's.

## Size

The final #612 worker contract advertises six independent limits: 8 MiB
raw file bytes, 10,000 files, 900 bytes per path, 20 MiB encoded JSON
request, 300 summary characters and 200 idempotency-key bytes. The worker
clamps advertised values to those local ceilings (never increases them),
rejects incomplete or malformed values, validates the fetched tree before
writing it, bounds its local reads even if a file grows, and checks the
actual serialized request length before sending. The source and JSON caps
are distinct. A legacy server without metadata gets the conservative local
caps; it may still refuse a request below them (older server-wide body
limits were smaller). No limits are learned from a refused response.

## What is not here

- **A hand-over that selects the mode.** See the next section.
- **A second submission in one run.** The read answers the head the run was
  admitted on, not the run's own later build, so the worker submits once
  per run.
- **Attachments, a repair after a refused build, and a capability.** The
  session is not given the ticket's attachments; a build RustGrid refuses
  ends the run instead of starting a repair session; and the worker
  advertises no Standard capability in its heartbeat.

## What the backend must emit

The backend at the commit above delivers no Standard run. For this worker
to take one, exactly this:

1. **The mode, in the signed policy.** The run's execution policy snapshot
   carries `"source_mode": "standard"` at its top level, beside
   `policy_version`: a field of `AgentExecutionPolicy` that is set only in a
   run's snapshot and never in configuration, as `start_commit` (ADD-689)
   and `agent.codex_version` (AGENT-108) are. `execution_policy_sha256`
   then covers it, and the first manifest read fixes it for the run. The
   worker takes the mode from nowhere else: `run.metadata.source_mode` may
   be absent or `standard`, and alone it selects nothing.
2. **A dedicated policy.** `policy_version` 2 with an `agent` block on a
   gateway model (not the agents API runtime); `quality_gates` empty; no
   `quality_gate_policy`; no `start_commit`. Its `timeout_seconds` is the
   session's budget as for any run.
3. **A manifest without a repository.** The manifest route today resolves
   every run to a GitHub App repository binding. For a Standard run it must
   answer without one: `repository_id`, `repository`, `clone_url`,
   `web_base_url`, `installation_id` and `default_branch` absent (or zero
   and empty), `required_workflows` empty, and no `resume_from_run_id` or
   `starting_point` in the run's metadata. The run, project and ticket
   fields are as for any run; `run.input_prompt` may be empty.
4. **Admission at the hand-over.** The run is admitted to its site in the
   transaction that assigns it (`assign_queued_run` calling `admit_run`,
   ADD-739), and it is assigned to a hosted VM made for this run: the
   worker is bootstrapped with this run as its only run, as a disposable
   VM, and with `RUSTGRID_STANDARD_ENABLED=1`. Queue assignment at the
   commit above gives steps to local workers only.
5. **A restart that keeps the run's build.** The final #612 opt-in adapter
   and preview statuses have a candidate worker implementation with
   synthetic runner coverage. Historical settlement depends on final
   merged #625 backend qualification as described above. A legacy
   server can still replay identical work.
6. **One size.** The final #612 source route has its own bounds and the
   worker clamps to those ceilings and enforces the distinct encoded
   request bound. The actual joined backend contract still needs
   qualification; legacy servers' lower limits remain possible.
7. **The documented answers.** The read answers
   `409 standard_run_not_admitted`, but the OpenAPI lists no `409` for
   `GET`; for `POST` it names only `source_head_moved` and
   `idempotency_key_reused` among the `409`s, not
   `standard_run_not_admitted`, `standard_source_lineage_unknown` or
   `build_input_erased`.

## Proof

`tests/fixtures/standard_source/` holds exchanges recorded by the real
backend while this worker's own client and mode ran against it, and says
how to record them again. Recorded on 2026-12-29 against rustgrid
`7f495203`, PostgreSQL 18.7, with synthetic sites, runs and workers (no
hosted VM, model, provider or production data): an admitted first build
(`built`), the same work again (`replayed`), a later run's change outside
the output (`unchanged`), a run that was not admitted (`409`), another
run's worker (`403`), a head that moved (`409`), a refused build (`400`,
`forbidden_file`) and a reused key (`409`).

Two sets of tests replay them, and in both the worker must send, byte for
byte, the requests that backend answered, and must read its real answers:

- `cargo test --locked --lib standard::tests` drives the mode with a test
  step in place of the session.
- `cargo test --locked --lib runner::standard_tests` drives
  `runner::execute_claimed`, the entry every claimed run goes through, with
  a hosted disposable-VM configuration: the manifest is read and validated
  with its policy hash, the journal, reporter, lease supervisor and
  executor are the real ones, and the real session loop runs the policy's
  agent command with a gateway token and checks its completion evidence.
  It covers an admitted run that builds a first site and one that changes a
  served site, a first build whose agent added nothing (not delivered) and
  a served site its agent left unchanged (unchanged, nothing submitted,
  the journal read back from disk as succeeded),
  a restart of the same run with the same work (replayed),
  a run that was not admitted and another run's worker (the agent never
  starts), a head that moved, a refused build, the fixed words, the run's
  states and its step log, and a worker without the opt-in.

What stands in for the real thing in the second set: the agent command is
a stub script (no model is called and nothing is spent); RustGrid is a
loopback server whose Standard source answers are the recorded ones; the
opt-in is set for the test's thread instead of the process environment;
and the run user is the account the tests run as, so the command gets the
run user's shell wrapper without `sudo` in front (a test-only switch in
`executor.rs`).

The readback runner tests additionally construct synthetic pre-opt-in
GET responses from the older recorded POST outcomes: built, unchanged,
malformed and explicit null. The final adapter's synthetic loopback tests
qualify the opt-in query and explicit preview status, invalid or omitted
members, exact encoded request cap, bounded tree collection and fixed
refusal words. The runner tests also drive the four explicit preview statuses, verify
no second model token/session/POST or ticket status mutation, and read
the journal and succeeded summary back. They are not new recordings from
final #612, and do not qualify the actual backend's #625 settlement.

This does not exercise VM bootstrap, a model, the run user's file
permissions on a real VM, a real hand-over, or a hosted run. A hosted test
needs the owner's separate approval.
