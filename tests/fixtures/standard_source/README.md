# Standard source route: recorded backend fixture (AGENT-114)

The two checked-in legacy recordings come from the real RustGrid backend,
repository `RustGrid/rustgrid`, `main` at
`7f4952036a38695af2af60e17f4b83dfb6aa50ce`. The modern fixture and its
separate historical qualification are described below.

| File | Where it comes from |
| --- | --- |
| `backend_exchanges.json` | Recorded by that backend's own router on 2026-12-29 while this worker's client and Standard mode ran against it (below). Each exchange is the method, path, request body, status and response body as text. No header is recorded, so no credential is. |
| `openapi_extract.json` | `apps/openapi.current.json` at that commit: the path `/api/v1/agent-runs/{run_id}/standard-source` and the schemas it refers to, unchanged. |
| `backend_harness/worker_interop.rs` | The capture harness. It is a backend integration test, kept here because it is not part of the backend repository. |

The route itself is `crates/ticket-http/src/agents/standard_source.rs`; its
rules are in the backend's `docs/standard_sites.md`.

## What was run for the legacy recording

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

## Historical legacy recording recipe

Use this recipe only for the historical pre-opt-in backend, not a current
backend. Keep any regenerated capture separate from the checked-in legacy
files and never overwrite them with a modern capture.

1. In a checkout of the historical backend at `7f495203`, copy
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
4. Create `<folder>/stop`. For a separate historical verification, group
   `exchanges.json` by its `scenario` markers into a scratch capture and
   record the exact backend commit. Do not overwrite the checked-in
   `backend_exchanges.json` or `openapi_extract.json`.

`session.json` holds worker credentials of the throwaway database. Do not
commit it.

## Modern receipt qualification (separate from the legacy recording)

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

The modern test drives the source adapter with synthetic folder edits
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
actual source generation and revision/build/version counts. These assertions
are not part of the legacy checked-in capture.

The expanded modern fixture uses eleven distinct worker identities. In the
disposable synthetic tenant only, it supplies the exact fixture entitlement
for eleven active keys (the Builder plan ordinarily permits ten), without
changing the plan or relaxing credential issuance or scopes. It verifies
that all eleven actual persisted bindings have distinct workers and keys
and exactly the normal worker credential scopes before serving the fixture.

### Historical joined qualification: 2027-01-02 UTC

This is provenance of a completed **local synthetic** joined run, not
a fresh test on every later commit. It used the real RustGrid router,
a fresh private loopback PostgreSQL 18.7 cluster, the worker's actual
source-mode adapter and inert local folder edits. The backend build and
fixture exit and worker test exit were all zero: one backend integration
test passed (4.13 s), and one worker integration test passed (0.40 s).
The fixture verified the eleven credential bindings and stopped the private
database and removed the private session file afterward.

| Evidence | Exact identity |
| --- | --- |
| Backend fixture commit | `20063c170010d2c89ad354fc1b30ff4e38fcb60b` |
| Backend fixture tree | `6c91678ed5759314b376b43c6a71e4172a7d1ff6` |
| Backend product base | `f3874fd642ed7fadb741808daa26af7fb78ee0f8` |
| Worker executable source commit | `898356d9c72d22bccc6a8910589fa5162477f122` |
| Worker executable source tree | `27ca62178670270e59a25c6387f319ce1fe88041` |
| Worker product base | `af3272fc03fcc2f8935d28d7069af910a52cbb84` |
| Worker fixture-copy-only descendant | `381677034746e5ba0f692b374ca131d7e9a62667` |
| Worker fixture-copy-only tree | `7b4b835a9151aad34027c093a1fac869f9ac6d93` |
| Backend integration executable SHA-256 | `2fef91be0e76d3ea8d69ffdc9d3ed11370dd14dc2e81842b8bb390b19eb7d7c8` |
| Worker integration executable SHA-256 | `015866ba74ae79c6588e2623edbf0c0c065963d3289de595d9c81e9f2c77d51e` |
| Redacted route-summary SHA-256 | `6cfca60c4f8c6eaf09eac514100ece24feaf18c9ac03dc5808d90f71e5bce0a7` |

The worker executable was compiled from the named source commit; the
fixture-copy-only descendant synchronized the backend fixture file but
did not change worker code. The backend was built with Rust 1.100.1 and
the worker with Rust 1.94.1. The proof checked first and second builds,
current/none/superseded GET-only receipts, unadmitted and cross-worker
refusals, input-erasure refusal with an unaffected neighboring receipt,
and a same-head source return: generation 1 was admitted, generation 2
built, the real owner restore returned the original head at generation 3,
and the stale callback's single POST was refused with
`409 source_head_moved`. A fresh admission built generation 4, then
recovered its current receipt with one GET and no second POST.

The raw traces, session file, test credentials and redacted summary file are
not part of this repository; the hashes identify the retained historical
evidence. The older checked-in recording remains unchanged. Backend main
`d1160e3cc4846634dd7677f8835920138a4e292e` and later trees were not
tested by this joined run; use the opt-in recipe above for fresh proof
against the intended release.
This qualification does not prove actual hosted Linux bootstrap or the
distinct worker/run-user boundary, a live model or provider call, full
owner end-to-end publication and second-worker acceptance, physical
purge, owner-facing end-state projection or unavailable receipt cases. No supported
owner operation removes a single version while retaining its build's foreign
key; existing backend fault-injection tests cover that exceptional state and
worker synthetic cases cover its historical readback, not a real production
path. This fixture does not relax constraints.
No live provider, production data, or paid service was used.
