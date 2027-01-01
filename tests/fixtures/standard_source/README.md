# Standard source route: recorded backend fixture (AGENT-114)

Everything here comes from the real RustGrid backend, repository
`RustGrid/rustgrid`, `main` at `7f4952036a38695af2af60e17f4b83dfb6aa50ce`.

| File | Where it comes from |
| --- | --- |
| `backend_exchanges.json` | Recorded by that backend's own router on 2026-12-29 while this worker's client and Standard mode ran against it (below). Each exchange is the method, path, request body, status and response body as text. No header is recorded, so no credential is. |
| `openapi_extract.json` | `apps/openapi.current.json` at that commit: the path `/api/v1/agent-runs/{run_id}/standard-source` and the schemas it refers to, unchanged. |
| `backend_harness/worker_interop.rs` | The capture harness. It is a backend integration test, kept here because it is not part of the backend repository. |

The route itself is `crates/ticket-http/src/agents/standard_source.rs`; its
rules are in the backend's `docs/standard_sites.md`.

## What was run

The harness builds on the backend's own Standard sites integration world
(`apps/ticket-cmd/tests/it/standard_sites_it.rs`): the real router and
services, PostgreSQL (18.7, a private throwaway instance), the real `git`
binary and local folders for the stores. As everywhere in that suite, the
hosted worker and its session are rows, and a run's admission is the one
the real hand-over makes, called directly. It served the router on loopback
and recorded every exchange on the route.

Against it, `standard::tests::live_backend_interoperability` in this
repository ran the worker's real client (`RustGridClient`) and mode
(`standard::run`) with worker credentials of that throwaway database:

| Scenario | Run | Recorded |
| --- | --- | --- |
| `denied_not_admitted` | a step run never admitted | `GET` → `409 standard_run_not_admitted` |
| `denied_not_bound` | the same run, with another run's worker credential | `GET` → `403 standard_source_not_bound` |
| `first_build` | an admitted run on an unbuilt site | `GET` → empty tree, `POST` → `built` |
| `retry_replays` | the same run, the same work again | `POST` → the same receipt, `replayed: true` |
| `key_reused` | the same run, another body under the first key | `POST` → `409 idempotency_key_reused` |
| `unchanged` | a later run of the site, admitted on the built head, changing only notes outside the output | `GET` → head and tree, `POST` → `unchanged`, no version |
| `head_moved_setup`, `head_moved` | two runs admitted on the same empty head; the second submits after the first | `POST` → `409 source_head_moved` |
| `build_refused` | a tree holding `site/.env` | `POST` → `400 site_build_refused`, `forbidden_file` |

The other tests in `src/standard/tests.rs` replay these: the worker must
send exactly the recorded requests and read the recorded answers.

No hosted VM, model, provider, production data or paid service was used.
The ids in the file are random ids of the throwaway database.

## Recording it again

1. In a checkout of the backend at the commit to check, copy
   `backend_harness/worker_interop.rs` to
   `apps/ticket-cmd/tests/it/standard_sites_it/worker_interop.rs` and add
   `mod worker_interop;` beside the other modules at the end of
   `apps/ticket-cmd/tests/it/standard_sites_it.rs`.
2. Start it with the backend's usual integration-test settings and a new
   mode-0700 empty folder (the file's header has the command). The harness now
   requires `AGENT114_DISPOSABLE_DB=1`, `TEST_DB_PER_PROCESS=1` and a dedicated
   disposable Postgres on a non-default numeric loopback port. It writes
   `session.json` and
   keeps `exchanges.json` up to date.
3. Here, run
   `AGENT114_SESSION=<folder>/session.json cargo test --locked --lib -- --ignored --exact standard::tests::live_backend_interoperability`.
4. Create `<folder>/stop`. Group `exchanges.json` by its `scenario` markers
   into `backend_exchanges.json` and record the backend commit in `source`
   there and in `openapi_extract.json`.

`session.json` holds worker credentials of the throwaway database. Do not
commit it.

## Modern receipt qualification (not yet a recording)

The legacy recording and replay checks above intentionally remain pinned to
`7f495203`. Do not overwrite them with results from a newer backend: that
server supports `GET .../standard-source?with_submission=true`, where a
restart obtains its own accepted receipt instead of performing another POST.
The legacy ignored interoperability test expects a POST replay and is not the
correct test against current backends.

The same backend harness now supports an explicit `AGENT114_MODERN=1`
mode. With it, run the **new** ignored worker test:

```text
AGENT114_SESSION=<disposable folder>/session.json \
  cargo test --locked --lib -- --ignored --exact \
  standard::tests::modern_interop::live_modern_backend_interoperability
```

Use a new mode-0700 empty scratch directory (`umask 077; mktemp -d`),
`AGENT114_DISPOSABLE_DB=1`, `TEST_DB_PER_PROCESS=1`, a dedicated throwaway
Postgres server on an explicit non-default numeric loopback port, and an
explicitly bound `127.0.0.1:<unused port>` for the service. Use the disposable
backend integration database and local stores only. Start the server as in the previous instructions, with
`AGENT114_MODERN=1`; use no proxy, production settings, provider credentials,
model/session invocation or real hosted VM. The worker rejects non-loopback
session endpoints; both endpoints must have the same origin. The test-only
worker API constructor and dedicated Standard transport disable proxies and
redirects. The server requires the explicit disposable-clone settings and
atomically creates the session with mode 0600. These guards do not establish
that a loopback database was actually provisioned as disposable; the operator
must verify its dedicated data directory and port before starting. Stop the
fixture and keep the exact checked-out backend/worker commit and tree, exit statuses
and redacted exchange log separate from the historical capture. Never commit
`session.json` or credentials.

The modern test drives the released source adapter with synthetic folder edits
and then checks the real router's synchronous exchange snapshot. A restart
must produce exactly one opted-in GET, no second edit callback or source POST,
no served files beside the receipt, unchanged revision/release/version
identity, and the typed current/historical result. The sequence covers
unadmitted and cross-worker refusals, first build and current recovery, changed
source with unchanged release (no preview), later-preview supersession, and
actual owner erasure of a pre-seeded admitted input in a separate synthetic
workspace. After the real erasure route, readback must refuse with no identity
or source data, no second callback or POST; the neighboring workspace receipt
must still be current. It also exercises the original head being restored
through the real owner route while a worker callback is in flight: the stale
worker's POST names the same restored head and must be refused by generation,
with no new accepted build or draft, whereas a newly admitted worker reads the
restored source and can build. The fixture's read-only state snapshots check
actual source generation and revision/build/version counts. These new assertions
require a fresh joined run; they are not part of the earlier capture.
It does not prove the actual hosted run-user boundary, live Linux worker,
owner-facing end-state projection or unavailable receipt cases. No supported
owner operation removes a single version while retaining its build's foreign
key; existing backend fault-injection tests cover that exceptional state and
worker synthetic cases cover its historical readback, not a real production
path. This fixture does not relax constraints.
No current backend capture or passed result is asserted by adding the test.
