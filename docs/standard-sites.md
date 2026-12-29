# Standard source mode (AGENT-114)

How the worker reads a Standard site's source and hands it back, on the
managed route of rustgrid ADD-731. The contract below is the backend's, read
from rustgrid `main` at `7f4952036a38695af2af60e17f4b83dfb6aa50ce`
(`crates/ticket-http/src/agents/standard_source.rs`,
`docs/standard_sites.md`, `apps/openapi.current.json`), and checked against
that backend running: see [Proof](#proof).

Standard is off by default, and this worker cannot yet finish a Standard
run: see [What is not here](#what-is-not-here). Nothing in this mode
advertises a capability, routes work, provisions a VM or spends money.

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
2. Reads the source. A refusal ends the run (above).
3. Checks the tree it was served (paths by the contract's rule, which also
   keeps every file inside the site's folder; valid hexadecimal; no path
   twice or both file and folder) and writes it into a private temporary
   folder. A tree that fails the check is not written at all.
4. Runs the site step on that folder. The step is given the folder and
   nothing else: no client, no credential, no configuration. It answers
   with a summary of the change for the owner (1 to 300 characters).
5. Reads the folder back as the whole new tree. A link, a device or a name
   the contract does not allow refuses the tree; nothing is left out
   silently. A tree or summary that holds the worker's own credential is
   never submitted.
6. Submits it on the head it read, and reports the typed outcome.

Only fixed diagnostics and the typed outcome (`outcome`, `replayed`) reach
the step log. Route bodies, file contents, paths and RustGrid's own error
messages do not.

The worker holds at most 32 MiB of source for one site (the contract
allows 250 MB; see below).

## What is not here

- **The site step.** The step that lets the run's model change the tree is
  not part of this worker yet. As shipped, `standard::execute` has none, so
  a Standard run fails with "This worker has no step that changes a
  Standard site's source yet" before it makes a single request, with or
  without the opt-in. Everything else above is exercised through that step's
  seam by the tests.
- **A hand-over that selects the mode.** The backend at the commit above
  puts nothing in a run's manifest or policy that marks it as a Standard
  step, and routes no Standard step to a hosted VM. The `source_mode:
  standard` policy field is this worker's expectation of that hand-over,
  not something RustGrid sends today.
- **A second submission in one run.** The read answers the head the run was
  admitted on, not the run's own later build, so the worker submits once
  per run.

## Contract notes for the backend

Seen while reconciling; none is worked around here.

- The read answers `409 standard_run_not_admitted`, but the OpenAPI lists
  no `409` for `GET` (and for `POST` names only `source_head_moved` and
  `idempotency_key_reused` among the `409`s).
- A site may be 250 MB, but it travels as hexadecimal in one JSON body
  under the server's request body limit (`HTTP_BODY_LIMIT_BYTES`, 1 MiB in
  the backend's CI settings), so a site over about half that limit cannot
  be submitted (`413`).

## Proof

`tests/fixtures/standard_source/` holds exchanges recorded by the real
backend while this worker's own client and mode ran against it, and says
how to record them again. `cargo test --locked --lib standard::tests`
replays them: for each scenario the worker must send, byte for byte, the
requests that backend answered, and must read its real answers.

Recorded on 2026-12-29 against rustgrid `7f495203`, PostgreSQL 18.7, with
synthetic sites, runs and workers (no hosted VM, model, provider or
production data): an admitted first build (`built`), the same work again
(`replayed`), a later run's change outside the output (`unchanged`), a run
that was not admitted (`409`), another run's worker (`403`), a head that
moved (`409`), a refused build (`400`, `forbidden_file`) and a reused key
(`409`). Result: 18 passed, 0 failed, 1 ignored (the live capture itself,
which passed when run against the backend).

This does not exercise VM bootstrap, a model, a real hand-over, or a
hosted run. A hosted test needs the owner's separate approval.
