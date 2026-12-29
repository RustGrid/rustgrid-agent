# Standard site builds (AGENT-114)

Standard is disabled by default. The worker requires an explicit process
opt-in (`RUSTGRID_STANDARD_ENABLED=1`), a bootstrapped disposable VM bound
to the claimed run and a validated v2 gateway policy. It advertises no new
capability and makes no routing, model, entitlement or provisioning request.
No hosted execution or spend is approved.

## Synthetic contract

This checkout contains neither the ADD-731 routes in its OpenAPI snapshot
nor the ADD-739 / rustgrid #579 hand-over schema. The following wire details
are assumptions used by the loopback doubles. Reconcile them with the
control plane before enabling any worker.

* The existing manifest and policy hash checks apply. A dedicated policy
  has no repository gates or required workflows. It sets `source_mode` to
  `standard` and carries a `standard` object with the claimed `run_id`,
  boolean `admitted`, lowercase `source_sha256`, and string arrays
  `declared_inputs` and `admitted_inputs`. Metadata alone grants no access.
  Repository coordinates and a coding prompt are unnecessary.
* The control plane supplies public, single-line strings under
  `run.metadata.standard_inputs`. Only names in both arrays pass. These
  values are publishable content. Never put credentials or private values
  in a public input. The worker does not resolve values from its environment.
* The coordinator gets a single UTF-8 template from
  `GET /agent-runs/{run_id}/standard/source`, checks its SHA-256 and posts
  the rendered HTML to `POST /agent-runs/{run_id}/standard/build` with a
  per-run idempotency key. Both paths are relative to the worker API base.
  Redirects are refused. Source and artifact are each limited to 256 KiB.
* The only supported build is a static template. Each line is either
  `text <literal HTML>` or `input NAME`, which emits one line verbatim.
  Values are unescaped, so they must be suitable for publication as HTML.
  The worker runs a fixed interpreter as the VM run user with a cleared
  environment. It passes data through anonymous files on standard input
  and output. The language cannot read paths, run commands or access host
  environment variables. Arbitrary build scripts are unsupported.
* Only fixed stage diagnostics reach the step reporter. Route bodies,
  interpreter errors, input values and generated HTML stay out of logs.

## Synthetic proof

Run `cargo test --locked --lib standard::tests`. The suite uses the hosted
configuration constructor, a synthetic gateway manifest and loopback HTTP
responses. A local shell probe replaces the VM user switch. It checks
the environment and argument count before launching the same interpreter.
The tests exercise denial before any route or process, input and credential
sentinels, file and command probes, source integrity, failed routes, build
errors, the submitted artifact and ordinary source selection.

This proof does not exercise VM bootstrap, sudo policy, real route
interoperability or a provider. A hosted test requires separate owner approval.

Recorded local result for AGENT-114 — 6 passed, 0 failed, 1297 filtered out.
The admitted fixture produced a source GET and one HTML POST. Refused
admissions produced zero route requests and zero renderer launches.
