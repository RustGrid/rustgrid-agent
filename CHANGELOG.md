# Changelog

All notable changes to rustgrid-agent are documented here. The project follows
Semantic Versioning.

## Unreleased

### Added

- A quality-gate check may report the tests named by a fresh cargo-nextest
  JUnit report (ADD-652). On Unix workers with checkout-visible reports,
  use the final completed command attempt's bounded, newly written XML
  under `target/nextest/<profile>/` or `target/llvm-cov-target/nextest/<profile>/`.
  The check sends up to 2,000 distinct, non-skipped test identifiers with
  `test_ids_total`, or the total alone above that count. An absent, unsafe,
  incomplete, malformed or credential-shaped report omits both fields;
  it never changes the command's verdict. The RustGrid backend repository
  already enables JUnit in `.config/nextest.toml`; other repositories need
  equivalent configuration. This is the run's unverified statement,
  not independent proof of which tests actually executed.

## 1.34.0 - 2026-12-31

### Changed

- Give substantial coding missions a bounded 60-minute no-progress grace and
  default child-output idle threshold (AGENT-122, #296). This applies to
  multi-file/repository-wide missions, or other non-metadata missions with a
  required, applicable signed gate of at least 45 minutes. Existing gate
  command limits, shorter signed limits, remaining session time, hard run
  ceilings, cost/token limits, cancellation and repeated-error handling still
  apply. Ordinary small missions and compact completion handoffs retain their
  existing idle default; heartbeats and self-reported estimates alone do not
  grant more time. Timeout diagnostics contain typed durations, not agent
  command or environment data.

### Fixed

- After interrupting an Agents API adapter (AGENT-121, #295), cancel the existing
  input and make bounded best-effort usage reads before telemetry finalization
  and session deletion. Only a confirmed keyed input and unambiguous root
  authorize accounting. Preserve the timeout or cancellation verdict, retain
  previously observed progress if terminal counters remain unavailable, and
  never infer missing token counts or a final invoiced charge.

## 1.33.0 - 2026-12-31

### Added

- Implement the opt-in Standard site worker source mode (AGENT-114, #291,
  #293). A dedicated signed policy and a run-bound disposable hosted worker
  are required. The ordinary agent session edits a private tree, then the
  worker submits the bounded source to RustGrid for its managed build. No
  repository PR or site code execution is needed on this path. A first build
  without output fails; a verified unchanged existing site completes without
  submission. On recovery, validate the run's accepted receipt and settle it
  without a second model session or POST. Only a current preview awaits
  review; historical receipts finish without implying fresh publication.
  Requires the matching backend admission, source and settlement contracts.
  Standard remains off by default; hosted qualification and owner activation
  are separate from releasing this worker.

### Fixed

- Align the Docker Sandbox configuration example with its existing pinned
  Codex CLI version (AGENT-108, #290), and validate the already-pinned
  container CLI integrity mapping. Qualify exactly two approved historical
  synthetic secret-scan fixtures; no broad credential exception. Ordinary
  OpenAI API-key Codex eligibility and the sandbox template security gate
  remain separate qualification requirements.

### Security

- Update the Linux Secret Service dependency zbus to 6.10.0 for
  RUSTSEC-2026-0740 (#292), with the corresponding locked dependencies.

## 1.32.0 - 2026-12-29

### Added

- Honor an explicitly approved repository local-only completion policy
  (AGENT-119). Required local gates must pass on the delivered source tree,
  including recovery; GitHub workflow evaluation is recorded as not run.
  GitHub merge checks and protection remain independent. Requires backend
  capability-aware admission and a signed explicit policy; omission retains
  the existing GitHub-required completion behavior.
- Report available cumulative root-turn token usage during and at the end of
  self-hosted OpenAI Agents API runs (AGENT-118). Bounded readback obtains
  delayed usage, and durable revisions replace rather than add repeated
  observations after worker restart. Use the approved model identity; never
  invent missing or unavailable token counts. The provider may not expose
  per-call usage, and estimates are not actual invoiced charges. Ambiguous
  aggregate pricing requires the corresponding backend pricing guard.

## 1.31.1 - 2026-12-28

### Fixed

- Preserve valid root-turn token usage from the Agents API completion event
  when the final turn resource's usage is absent or incomplete (AGENT-116).
  A valid final resource still takes precedence; when neither source contains
  valid input and output counts, usage remains unavailable. This does not
  reconstruct historical usage or establish promotional-credit settlement.

## 1.31.0 - 2026-12-27

### Added

- While a quality gate runs, the run's activity shows about once a minute how
  long it has run, the attempt, the current stage, and test counts for
  `cargo xtask ci-gate` (AGENT-111). Counts from a finished test stage are
  marked as earlier. Every update carries the time it was observed and the ID
  of its gate run, which the gate's result carries too, so an update that
  arrives late can be told apart from current progress.
- A quality gate stopped at its time limit without an approved policy is now
  reported as failed in the run's activity.
- A run that ends on a failed quality gate tries to save its code first
  (AGENT-112). The changes are pushed to a separate branch,
  `<branch>-failed-gate-<commit>`, with a draft pull request that says it is
  not ready to merge and shows the failed gate's output. This is best effort,
  and the run's message says what happened: the pull request is called a draft
  and linked to the ticket only once GitHub shows a draft with exactly that
  commit, and if the push or the pull request fails, the message says so and
  names the branch if the code is known to be there. If the run's branch
  already has an open pull request, that one is left unchanged and no second
  one is opened. Without eligible changes nothing is published. A run that is
  stopped publishes nothing further, but a request already sent to GitHub
  can't be taken back. The run still ends failed. Until now the code stayed on
  the machine, and a hosted run lost it. See [saving the code when a gate
  fails](docs/operations.md#saving-the-code-when-a-gate-fails).

## 1.30.0 - 2026-12-27

### Added

- The worker applies a repository's approved quality gate policy and reports
  the `quality_gate_policy` capability. It runs exactly the approved gates,
  checks the approved tooling (`rust`, `node`, `python`, `go`, `postgres`)
  before the first prompt, and reports each result with the policy's version
  and hash and the tree it tested. A gate that never started is reported as
  `not_run`. With an approved policy the run timeout is a hard limit that the
  elastic time budget doesn't extend, and a gate starts only if its whole
  approved timeout fits. Runs without an approved policy choose their gates
  as before.

### Security

- `keyring` is replaced by `keyring-core` and its platform stores, which moves
  the Linux Secret Service adapter to zbus 6 and clears RUSTSEC-2026-0724.
  Credentials keep their service and account names. Reading credentials saved
  by an earlier version from a real store is not verified yet.

### Fixed

- On a disposable hosted VM, stopping or timing out a command now works. The
  command runs through sudo as another user, and the worker's kill ended only
  sudo. The command ran on and held its output open, and the worker waited
  for it to end by itself: a run stopped during a long gate never reported
  anything and ended as `the hosted server stopped responding`. The command's processes
  are now killed through sudo as that user, and a command that still doesn't
  end no longer holds the run for more than about 20 seconds.

- A run stopped at its deadline or by a shutdown keeps renewing its lease
  while the worker checkpoints and reports it. If the worker hasn't reported
  how the run ended after 5 minutes (1 minute on a shutdown), the supervisor
  tries to report it with the reason, instead of leaving the run silent until
  its lease expires. That needs the VM alive and RustGrid reachable.

- The elastic time budget no longer winds down a run whose gate is still
  running within its command limit. An extension is at least one full step
  and covers the gate's remaining time, where an agent estimate of 0 minutes
  used to allow 1 minute. Only an estimate that rose at two extensions in a
  row counts as growing; one that stays at 0 does not. Two decisions are never
  made within a sample interval, or within a minute if that is shorter. A gate step's
  duration history is used once it holds 3 passing runs; until then its limit
  is at least the cold-cache allowance.

- Time budget decisions made while a gate runs show in the run's activity at
  once, not only after the gate.

## 1.29.3 - 2026-12-27

### Fixed

- On a disposable hosted VM, quality-gate commands run through the captured
  executor now receive the run's extra environment, such as `DATABASE_URL`.
  sudo keeps only the variables set on its own command line, so a gate's
  database migrations failed on a fresh database. Docker Sandboxes still get
  these variables through their env file.

- On the OpenAI Agents API route, which takes one prompt per run, a failed
  worker gate or a failed required GitHub check no longer asks the agent for
  a repair, which the route refuses. The run ends for a person with the
  gate's or check's own diagnostics.

- A refused second prompt on that route is reported as
  `agents_api_one_prompt_only`, saying that the run needed a second prompt
  and none was sent. It used to say that the session's spend cap or state
  could not be verified.

- `rustgrid-agent api` prints valid JSON after redaction. A JSON response is
  redacted member by member: string values under credential-like member
  names are hidden whole, at any depth, while numbers, booleans and null keep
  their type and value, so usage counts such as `input_tokens` stay numbers.
  Member names that redact alike no longer overwrite each other.

## 1.29.2 - 2026-12-26

### Fixed

- On the OpenAI Agents API route an idle timeout no longer tries a compact
  handoff prompt, which the route refuses (`agents_api_repair_unsupported`).
  The worker decides from the agent's latest completion message, as after a
  clean exit; with none, the idle timeout fails the run. Silent-handoff
  messages on every route no longer promise that a retained workspace holds
  the work.

- On the OpenAI Agents API route, a session that ended cleanly without
  complete delivery evidence no longer tries a completion handoff, which that
  route refuses (it takes one prompt per run). The run used to end with
  "the Agents API session's spend cap or state could not be verified". When
  the agent left a diff and declared the implementation complete, and only
  its focused validation is missing, the worker's quality gates now validate
  the change. It is committed only if a gate ran in full and passed on the
  final tree and those gates cover every changed path; otherwise, or when the
  agent's latest completion message is incomplete, the run ends for a person
  and nothing is committed.

## 1.29.1 - 2026-12-26

### Fixed

- The backend gate's Postgres now starts on RustGrid-hosted VMs, which have
  no Docker. Where Docker is missing or its daemon does not answer, the
  worker runs the pinned image's major version natively from the root-owned
  `/usr/lib/postgresql/<major>/bin` that the VM's bootstrap installs from
  PGDG: as the gate's own user, in a private directory, on a random loopback
  port with password logins and no Unix socket. The gate's preparation step
  reports which server ran. Before this change, hosted runs skipped every
  part of `cargo xtask ci-gate` that needs Postgres ("sh: docker: not found").
- On hosted VMs, `cargo sqlx prepare` in the gate no longer cleans the whole
  target directory and rebuilds the workspace from scratch ("Failed minimal
  recompile setup … Failed to update mtime"). The worker clones the
  repository as its own user and the gate runs as the run user, which could
  edit those files but not set their times. Before each gate, the run user
  now takes over the checkout files it does not own (outside `.git` and
  `target`), keeping their content, mode and times. Each copy goes to an
  exclusively created temporary file. A file it cannot take over ends the
  run as an infrastructure failure, not a repair attempt.
- A failed gate's step records the signal that ended it (`signal`), so a gate
  stopped by SIGTERM is told apart from one the OOM killer ended.

- Docker Sandbox runs on Rust repositories no longer stop with "a plain shell
  runs rustc 'not found'" after the toolchain installs. Every command the
  worker runs in a sandbox now has the sandbox user's Cargo `bin` directory
  first on `PATH`, as on hosted VMs; a template's own `PATH` (Docker's Claude
  template, for one) need not contain it (AGENT-106).

## 1.29.0 - 2026-12-25

### Added

- A gateway Codex run whose signed policy names a Codex CLI version
  (`agent.codex_version`, which RustGrid sets for hosted runs) runs a Codex
  reporting exactly that version, from `PATH` or from the absolute paths in
  `RUSTGRID_CODEX_EXECUTABLES`, and is stopped for human intervention before
  the agent starts when there is none. A Docker Sandbox takes only a pin equal
  to `executor.codex_version`. Runs without the field are unchanged.
  RustGrid refuses a hosted VM's agent older than this release when the
  run's route needs a Codex CLI other than the one on `PATH`. (AGENT-108)

### Fixed

- The worker container keeps a Codex CLI that runs on xAI: Codex 0.144.4 is on
  `PATH` again (`CODEX_PATH_VERSION`), and the build's `CODEX_VERSION`
  (0.180.0 by default) is installed beside it under `/opt/codex-openai` for
  runs pinned to it. When the two are equal only the `PATH` CLI is installed.
  Both are the npm registry's tarballs checked against pinned sha512
  integrity, and no npm install script runs. (AGENT-108)

## 1.28.0 - 2026-12-25

### Changed

- The worker container and the Playwright sandbox template install Codex CLI
  0.180.0, at or above the minimums OpenAI gives for GPT-6.3 Astra and GPT-6.2
  Sol with a ChatGPT sign-in. The default `executor.template` and
  `codex_version` are unchanged until a template with
  that version is published: Docker Sandbox workers on the defaults still run
  Codex 0.142.4. (AGENT-108)

## 1.27.0 - 2026-12-24

### Added

- Runs on Rust repositories (a root `Cargo.toml`, `rust-toolchain` or
  `rust-toolchain.toml`) get a working toolchain before the agent starts, with
  the same steps on cloud VMs and in local Docker Sandboxes: a
  checksum-verified `rustup` if missing, the pinned toolchain with its
  components and targets, and locked crates, under the run's `CARGO_HOME` and
  `RUSTUP_HOME` (the isolated `/opt/rust` on hosted VMs, otherwise the run
  user's own home).
  No system package is installed and nothing is written to `/usr/local/bin`:
  the executor image must provide `cc` and `pkg-config`, and a run without
  them stops before the agent starts, naming the missing tool. A repository
  that pins none gets Rust 1.100.1. Three Rust download hosts are allowed for
  that sandbox only. (AGENT-106)

### Changed

- A Rust toolchain that cannot be installed now stops a cloud or Docker
  Sandbox run before the agent starts, with the reason, instead of letting the
  agent write code nobody compiled. (AGENT-106)
- When both toolchain files exist, `rust-toolchain` is used, as rustup does.
  The worker previously read `rust-toolchain.toml`. (AGENT-106)
- A toolchain file whose channel, profile, component or target is not one
  rustup names, such as `--foo` or `1.94;id`, now stops the run with the
  reason instead of reaching `rustup`. (AGENT-106)

## 1.26.0 - 2026-12-23

### Security

- The container image replaces npm's bundled `http-cache-semantics` 4.2.0
  with 4.3.0 (GHSA-f27v-pv5m-c5g6, High), the same way it already patches
  npm's `brace-expansion`, `ip-address`, `tar` and `undici`; the build checks
  the installed version and the npm smoke install still has to pass. The
  scan itself is unchanged.
- The sandbox template image (AGENT-103) moves to Playwright 1.66.1
  (`chromium-1260`, Chromium 161.0.8219.4) and to the
  `docker.io/docker/sandbox-templates` `codex-docker-0.11.0` base
  (`sha256:982f4518e7e5544e92a23e7fb7eaca9cd5ce9c7178782155a628c92ed723d9de`),
  and upgrades the base's installed apt packages before the Chromium smoke
  test. Validation of Playwright 1.61.1 on the earlier base failed the
  high-severity scan, chiefly on its Chromium 149. Playwright 1.61.1 is no
  longer a supported version of the image. The scan itself is unchanged.
- The sandbox template image (AGENT-103) no longer contains the base's Go
  toolchain (`/usr/local/go` and its `go`/`gofmt` links), and replaces the
  base's Node.js 22.23.4 and its bundled npm with the official Node.js
  22.24.0 release, whose linux-x64 and linux-arm64 tarballs are
  pinned by SHA-256 and checked with `sha256sum -c`. Validation run
  50691574258 failed the scan on both. Go repositories' own `go` commands do
  not run in a sandbox from this image. Node.js 22.24.0 bundles the same npm,
  10.9.9, as 22.23.4, so the npm packages that scan flagged inside npm are
  unchanged. The scan itself is unchanged.
- The sandbox template image (AGENT-103) replaces that bundled npm 10.9.9
  with npm 11.21.3 from the npm registry, checked with `sha512sum -c` against
  its pinned registry integrity, which clears the flagged `cross-spawn`,
  `brace-expansion`, `pacote`, `sigstore`, `picomatch` and `ip-address`
  versions; npm 11.21.3 still bundles `tar` 7.5.22, as every npm release does
  so far. It also removes the base's `clipboard-bridge`, which nothing in the
  image or the worker uses. The smoke record now includes `npm_version`. The
  scan itself is unchanged.

### Added

- Codex through the OpenAI Agents API with a self-hosted executor
  (RUSTGRID-200), for an API organization whose ChatGPT API Credits benefit
  refuses Codex CLI on an API key. A version 2 Codex policy that RustGrid
  signs with `agent.runtime` `agents_api_self_hosted` and an
  `agent.exec_server_command` runs the hidden `rustgrid-agent
  agents-api-session` in place of `codex exec`, under the same sandbox user,
  timeouts and idle watchdog. It asks RustGrid's run-scoped gateway
  (`/agent-gateway/openai-agents`) for the run's one session, starts `codex
  exec-server --remote … --environment-id …` in the workspace with only the
  workspace's Agents environment key (`CODEX_API_KEY`) and none of
  RustGrid's variables, opens the event stream, sends the prompt once under
  an idempotency key per attempt, and prints Codex `--json` events, so
  completion, validation evidence and usage accounting are unchanged. Only
  the root turn's `agent.session.turn.completed` counts as success; a failed
  or cancelled turn, a failed session or environment, a dropped stream that
  does not recover, or an exec-server that exits fails the attempt with
  OpenAI's code. A dropped stream is reopened and the turn read back, never
  re-sent. Usage comes from the root turn (`input_tokens`, cached, output,
  reasoning); missing usage stays unknown. A reached spend limit
  (`session_budget_exceeded`, new exit cause `spend_limit_reached`), an
  exhausted credit balance (`credit_balance_exhausted`) and an ineligible
  organization (`codex_agents_api_ineligible`) end the run for a person and
  are never retried. The worker cancels a turn it interrupted (timeout, stop,
  worker-owned command) and deletes the session when the run ends. A policy
  with an unknown `runtime`, or an exec-server command that is not `codex
  exec-server` or carries connection flags, is refused, never run on the
  CLI; a policy without `runtime` is the CLI route, byte-compatible with
  earlier snapshots. The runtime runs only on executors that run commands on
  the host (hosted VMs, the local executor), not in Docker Sandboxes.
  RustGrid assigns such runs only to workers at the release that ships this.
  A session takes exactly one input, ever, bound to the exact prompt: its
  digest is the SHA-256 of the canonical input body (hex, first 32), sent
  as `X-RustGrid-Input-Digest` and in the `Idempotency-Key`
  (`<run>-input-<digest>`), so only a byte-equivalent replay (a restarted
  worker) is deduplicated and may reach the session's turn; RustGrid's
  `codex_agents_api_input_already_sent` (another digest) ends the run for a
  person, as do `codex_agents_api_binding_changed` (the session's OpenAI
  connection or key changed) and `codex_agents_api_session_ended` (RustGrid
  tore the session down). The session's one root turn, read from every page of its turns,
  is the run's turn; two, or one without an id, end the run for a person
  (`agents_api_turn_ambiguous`). Text, commands, usage and the turn's end
  count only from events naming that turn: an unbound turn end only makes
  the worker read the turn's resource, and unbound text and items are
  dropped. After a drop that hid `turn.created`, the worker waits up to
  five minutes for the turn to appear (`agents_api_turn_not_found`); a
  recovered final message must name it. A send that fails without a
  definite answer cancels the turn and stops the run for a person
  (`agents_api_session_unresolved`), never reporting the session's turn;
  after a confirmed send, a refused or lost stream or an error reports the
  turn only if its resource shows it ended, and otherwise stops the same
  way, with no further input. RustGrid's
  `codex_agents_api_session_unresolved`,
  `codex_agents_api_spend_cap_unverified`,
  `codex_agents_api_spend_ceiling_too_small` and
  `codex_agents_api_raw_gateway_refused` end the run for a person (new exit
  cause `agents_api_unverified`); `codex_agents_api_spend_cap_reached` is
  `spend_limit_reached`. An unknown `spend_control.consumed` is never
  reported as zero. On this route a run sends one prompt: a validation,
  CI or gate repair prompt, or a later attempt with a different prompt,
  ends the run for a person (`agents_api_repair_unsupported`) before
  anything reaches the gateway, reporting nothing of the earlier turn.

- A guarded recovery that RustGrid pinned to the commit a person reviewed
  (ADD-689, RustGrid contract 3.93.0) starts from exactly that commit. The
  worker reads it from `execution_policy.start_commit`, which the policy
  hash covers, fetches the starting branch, checks that the commit is on it
  (a branch that moved on from it is fine), checks the branch out at that
  commit and verifies `HEAD` before the agent starts. A commit it cannot
  fetch, or one no longer on the branch because the branch was rewritten,
  ends the run for a person (`failure_kind` `human_intervention`, new
  `start_commit_failure` `unreachable` or `not_on_branch`) before anything
  is checked out or pushed. The worker reports the new `run_start_commit`
  heartbeat capability, so RustGrid hands such a run only to a worker that
  enforces it. RustGrid also names the commit in
  `metadata.starting_point.commit` (accepted now), and the worker refuses a
  manifest whose policy and metadata do not name the same commit, as one
  served by a RustGrid release without start commits does. Older workers
  refuse the unknown field, so no version combination starts a pinned run
  from the branch's head.

## 1.25.0 - 2026-12-20

### Added

- A sandbox template image with Playwright's Chromium installed can be built
  from `packaging/sandbox-playwright/` (AGENT-103): Docker's sandbox
  template, pinned by digest, plus Playwright 1.61.1's Chromium and its
  system packages, installed by the template's non-root user and shown to
  start headless with no network before the build succeeds. The manually
  started `Sandbox template image` workflow builds and scans it for
  linux/amd64 and linux/arm64 with a read-only token. Only when started with
  `publish`, from `main`, after both platforms pass and through the protected
  `sandbox-template` environment, does it publish the scanned images by
  digest to a private package and attest and verify their provenance.
  The workflow is opt-in; this release does not build, publish or enable the
  image. A worker uses it only after an operator verifies and configures a
  published digest. See "Sandbox template with Playwright's
  Chromium" in `docs/operations.md`.
- `scripts/mcp_redaction_scan.py` scans MCP validation evidence for the
  shaped items of the redaction checklist (tokens, keys, OAuth parameters,
  session identifiers, cookies, email addresses, account paths, URLs with
  credentials or a query string) before it is committed or posted (AGENT-74).
  Its report names a file by its position and a line by its number, never
  the matched text or a path. A clean scan does not replace reading the
  checklist.

- `playwright_templates` and `sandbox_guest_platform` (AGENT-103), both
  unset by default, so template matching is off. An operator may list
  digest-pinned sandbox templates that, by the operator's statement, hold the
  browsers of an exact Playwright version. For a sandbox freshly created from
  a listed template, on the configured guest platform, the worker then skips
  its own Chromium install, but only
  after the guest reported that platform and Chromium launched through the
  repository's own Playwright. Other cases follow the ordinary provisioning
  path: reuse a launchable local install or install if needed. The
  `playwright_browser` step names the template fallback reason, and the agent
  and the gates then get the ordinary browser environment. A retained
  sandbox is never reported as template reuse. The digest pin is the only
  statement about where the browsers come from; the launch is a
  compatibility check. The step's receipt (`source: template_matched`) says
  only that the template matched, the launch passed and the worker's install
  was skipped; it does not say which Chromium launched or that nothing was
  downloaded. Tested against a stand-in for `sbx` only: no real
  Docker Sandbox, template image or download has been exercised.

### Changed

- Remote Streamable HTTP MCP now enforces its read-only boundary in the agent
  itself, in addition to RustGrid's own checks (AGENT-98). Every remote client
  is served through one boundary that offers only `rustgrid_status`,
  `get_project`, `list_project_members`, `list_tickets`, `search_tickets`,
  `get_ticket`, `get_ticket_activity` and `list_comments`; refuses every
  write, approval and dispatch; and pins each RustGrid read to the project
  the deployment is bound to. Another project's route or filter and any other
  path are refused before RustGrid is asked; a ticket UUID is read first and
  returned only if RustGrid places it in that project. Answers are checked
  too: a page is passed on only if every ticket, comment, activity record or
  member in it names the bound project or ticket, and otherwise none of it,
  totals and cursor included, reaches the caller. The worker, agent-run and health tools are
  no longer offered over HTTP; they stay available over local STDIO, which is
  unchanged.

### Fixed

- The session trace no longer invents `exit_code: 1` when Claude Code reports a
  command tool error without a process exit code, for example a command that a
  PreToolUse gate held before it ran. The exit code stays empty and the progress
  message reads "The command tool reported an error without a process exit
  code" instead of "A command failed". A command that ran and failed is
  reported as before. This does not resolve AGENT-101, whose key the commit
  borrowed.
- A failed execution manifest read or terminal stale ticket write now reports a stable
  recovery observation without copying the server response (ADD-669). A
  manifest 404 does not diagnose a missing branch or repository binding.
  Existing retry and lease rules are unchanged.
- A recovery journal read or write the worker host refuses now says what
  failed (AGENT-103). The failure names the step, the I/O error kind and the
  OS error code, for example `could not open the recovery journal's temporary
  file journal.json.tmp: permission denied (os error 13)`, where it used to
  drop the cause; the `run_failed` step carries the same as fields. A transient
  refusal is tried three times in all; one that outlasts them ends the run as
  a retryable infrastructure failure, and any other refusal ends it blocked as
  an infrastructure failure instead of returning the ticket to todo to fail
  the same way again. A write that fails before the rename leaves the last
  saved checkpoint as it was; one that fails at the directory sync after it
  is reported as a replaced checkpoint whose durability is unconfirmed, also
  when a later attempt of the same write, or a later write, stops before the
  rename. A
  symbolic link in place of `journal.json.tmp` is refused rather than
  followed. A run whose journal cannot be opened has its terminal update
  attempted without one, which still depends on its lease and on RustGrid
  answering.
- A sandbox is journaled as `retained` only after the executor confirmed it
  stopped (AGENT-103). In two failure paths the stop's result was ignored and
  `retained` recorded regardless; a failed stop is now recorded as
  `retain_failed` and logged apart from a journal that refused the record.
- Installing Playwright's Chromium before a run has its own time budget,
  `playwright_install_timeout_seconds` (1800 seconds unless set, between 60
  and 7200), instead of the run timeout capped at 900 seconds per attempt
  (AGENT-103). Running out of it is reported as a retryable infrastructure
  failure rather than a bare command timeout. A failed install is retried
  only for a transient download failure. If the ordinary launch check passes,
  the worker skips its own install; an install whose Chromium does not launch afterwards
  is reported as unavailable instead of installed. A launch check that times
  out ends the attempt as an infrastructure failure unless the executor
  answers a command afterwards. Fresh sandboxes without a launchable browser
  still need an install. Tested with a stand-in for `sbx` only; not observed with a real
  Docker Sandbox. See
  [Playwright Chromium for runs](docs/operations.md#playwright-chromium-for-runs).

## 1.24.0 - 2026-12-18

### Changed

- Remote Streamable HTTP MCP now requires `RUSTGRID_MCP_PROJECT_ID` and a
  dedicated project-scoped, read-only key with `tickets:read`. At startup it
  checks the key's user, tenant and project with the backend's
  `GET /api/v1/api-keys/self` (RUSTGRID-170) and refuses to listen on any
  mismatch; it no longer uses `/account/me` or falls back to a tenant-wide
  key. Deploy the backend first: an older backend answers 404, which the
  startup error now names, as it names 401 (invalid or revoked key) and 403
  (key not bound to the project or missing `tickets:read`). Local STDIO is
  unchanged.

### Fixed

- A missing Playwright browser stops a run only when every failed test block
  carries its own launch error for that browser, matched by the exact
  `ms-playwright/<browser>-<revision>` directory. A project whose name merely
  contains a browser name no longer counts as missing. If the same gate also
  reports Go test failures, a `cargo fmt --check` diff or Prettier style
  warnings, the run goes to repair instead of stopping. A shared library is
  treated as part of the workspace when its path is inside the checkout,
  absolute or relative, so a library the project builds itself goes to
  repair.

## 1.23.0 - 2026-12-18

### Added

- MCP can run as a separately configured remote Streamable HTTP server with
  OAuth 2.1: tenant-bound scoped tokens, TLS, token validation and
  revocation, origin checks, session isolation and bounded streams. A local
  API key is never forwarded to a client, and STDIO works independently.
  `docs/mcp-clients.md` covers deployment and rollback. The remote transport
  has not been validated in a client or staging yet.
- `RUSTGRID_MCP_PROJECT_ID` scopes MCP ticket-key lookups to one project, so
  a project-scoped API key can read tickets by key (for example `MCPVAL-1`),
  not only by UUID. A malformed value fails closed, and a key from another
  project is refused, never looked up tenant-wide.
- Setup guides for Claude Code and Codex over local STDIO, a client
  compatibility matrix and the local validation fixtures, in
  `docs/mcp-clients.md`.

### Fixed

- A required quality gate that fails only because the machine lacks a
  Playwright browser or a shared library no longer spends repair attempts.
  The run stops for a person with the gate, the signature and the remedy,
  for example "Firefox and WebKit aren't installed; run `playwright install
  firefox webkit` or limit the gate to `--project=chromium`". A Playwright
  gate stops only when every failed test is in a project whose browser is
  missing and nothing else failed; any other failure, and a library built in
  the workspace, still goes to repair. A missing command or toolchain goes
  to repair with a hint naming it. A validation repair session that changes
  nothing and ends with `RUSTGRID_VALIDATION_REPAIR: NO_CHANGE_NEEDED` now
  stops the run for a person with its diagnosis instead of being restarted
  for evidence until the attempts run out.
- A dropped connection, timeout, `408`, `429` or `5xx` from attachment storage
  no longer fails a run: attachment and preview downloads are retried up to
  three times with backoff, each with a fresh signed URL. A download that
  keeps failing is reported as a retryable `attachment_storage` failure that
  names the cause (such as `connection refused` or `returned 503`), never the
  signed URL. Other `4xx` answers and the size caps still fail at once.
- A RustGrid `429` on a run's own calls (manifest, step reports such as
  `workspace_prepare`, publishing and polling lifecycle events) no longer
  fails the run once the standard attempts run out. The worker keeps retrying
  with jittered backoff, honouring `Retry-After`, from one 5-minute budget
  of waiting time that all of the run's calls share. Waits end early when the
  run is cancelled, reaches its deadline or the worker shuts down (a drain
  lets in-flight runs keep waiting), and the manifest fetch stays within a
  third of the lease. Once a wait is refused, the call still gets the
  standard retry attempts. If the rate limit outlasts both, the run fails as
  retryable with `control_plane_rate_limited`, so re-running the group is the
  next step. Other errors are retried as before. Runs the watcher takes up
  together normally start about 2 s apart, at most a sixth of the lease. A
  deploy drain skips the remaining delay for runs this worker already took
  up, letting them start and finish rather than waiting for lease recovery.
  Shutdown still stops a staggered start.

- MCP ticket reads and list or search filters accept exact project keys as
  well as UUIDs.
- A refused `dispatch_agent_run` reports the create-run refusal code
  (`ticket_blocked`, `architecture_approval_pending`, `worker_not_yours`,
  `starting_branch_not_owned`, `ai_provider_not_configured` and the others
  listed in `docs/mcp.md`) instead of a bare HTTP status. The backend message
  and details still never reach the caller.
- A provider refusing the account or organization (for example
  `codex_byok_restricted_by_api_credit_promo`) is reported as that
  restriction, not as an unrecognized local failure, so the run is not
  retried as if the worker were broken.
- A `412` on any ticket status update after a run is re-read, re-validated
  and retried within a bound, without overwriting a concurrent change. A
  conflict that persists is reported as a ticket version conflict.
- Isolated workers whose required gate includes the pinned Rust setup install
  it before coding. An implementation that is already satisfied can finish
  with a reason, provided the checkout stays clean and the required gates
  pass on it.

### Security

- L1 tracer hardening. A session takes up an L1 cycle only when the person
  signed in on the computer instructed it. Subagent, `Task` and `Agent` calls
  count when checking whether a turn went beyond its declared action. A
  `PreToolUse` hook holds a write outside the declared action class before it
  runs, and fails closed. Commands are read through `sh -c`, wrappers,
  substitutions, here-documents and `git`'s options. Scripts, inline code,
  unknown programs and tools, and writes outside the working tree count as
  `privileged`, so a `write_code` cycle holds them. An unreadable session file
  holds every call during a cycle's turn. A session with a run whose autonomy
  level cannot be read holds its prompt unless its project was last read below
  L1, including on its first prompt and when the project lookup or the
  RustGrid client fails. Reinstall tracing to widen the hook's matcher;
  `trace status` reports older installs as outdated.

- The container image moves to Node 24.24.0, which fixes the High-severity
  Node CVEs the image scan reported in 24.22.3 (CVE-2026-143941,
  CVE-2026-143942, CVE-2026-143943 and CVE-2026-143948).

## 1.22.3 - 2026-12-16

### Fixed

- MCP reports HTTP status, selected worker rejection codes, transport failures
  and worker availability without exposing response bodies. Failed writes
  still consume their approval. Check run history before retrying.

## 1.22.2 - 2026-12-16

### Fixed

- Start approved MCP dispatches on the ticket's create-run endpoint. Worker
  availability, cost, duration and retry checks still apply. Run reads include
  the applied duration limit and stop reason.
- Return stale-ETag (412) and conflict (409) responses as distinct MCP tool
  errors without the backend response body. A failed request consumes its
  one-time approval.

### Added

- Validate an authorized HTTPS MCP deployment with a read-only OAuth smoke
  probe that tears down its own session.

## 1.22.1 - 2026-12-16

### Changed

- Allow read-only local MCP reports to certify equilibrium when live observations
  and two fresh, consecutive operator attestations agree for the exact project set.
- Report evidence completeness and cycle references. Missing, stale or mismatched
  evidence prevents certification.
- Expand regression coverage for exact ticket resolution, mutation approvals,
  worker controls and read-only HTTP sessions.

## 1.22.0 - 2026-12-16

### Added

- Serve MCP clients over STDIO with project, ticket, worker and run reads.
  Resolve tickets by UUID or exact key and retrieve their ETags.
- Inspect project health and equilibrium indicators with explicit evidence gaps.
- Authorize one exact local ticket mutation, dispatch or cancellation with a
  private approval file. Default sessions remain read-only.
- Serve a single mapped identity over loopback HTTP behind an HTTPS proxy
  with OAuth introspection and a separate read-only RustGrid credential.
- Validate local discovery with the MCP smoke test and client setup guides.

### Fixed

- Reconcile ticket version conflicts after attaching a pull request.

## 1.21.0 - 2026-12-16

### Added

- Codex runs Grok models through RustGrid's xAI model gateway
  (RUSTGRID-159). A version 2 Codex policy accepts an `xai` gateway token as
  well as an `openai` one, the session step names the vendor it reaches, and
  model calls are reported as `xai` so RustGrid prices them from xAI's rates.
  Codex sessions on xAI run without sub-agents and web search
  (`features.multi_agent=false`, `web_search="disabled"`): xAI's Responses API
  rejects Codex's sub-agent `namespace` tool, and would run Codex's cached-only
  web search live. A token whose gateway path names another vendor than its
  provider is refused.
  RustGrid assigns Grok runs only to workers on 1.21.0 or newer.
- Gemini CLI runs Gemini models through RustGrid's Google model gateway
  (RUSTGRID-160). A version 2 policy may name `provider: "gemini"`. The worker
  starts Gemini CLI headless, with the prompt on stdin, its `stream-json`
  translated into the canonical event stream, and API-key auth pinned to the
  run-scoped gateway token, so it never falls back to a Google login. Docker
  Sandboxes runs use `--approval-mode yolo`, and local runs use `auto_edit`.
  Workers enable Gemini runs with `executor.gemini_template` and
  `executor.gemini_version`, and Gemini runs on workers without them stop for
  human intervention. Policies may not set approval, sandbox, policy,
  extension, session or trust flags, or pass `GEMINI_*` or `GOOGLE_*`
  variables. See [Gemini CLI runs](docs/gemini-cli.md). RustGrid assigns Gemini
  runs only to workers on 1.21.0 or newer.

### Changed

- A shell command counts as focused-validation evidence only when the agent
  reports a zero exit code. Codex and Claude Code always report one; Gemini CLI
  does not.

- On a RustGrid-hosted VM, a run stopped at its workspace limit now names the
  RustGrid settings that size it (`HOSTED_AGENTS_MAX_WORKSPACE_BYTES`,
  `HOSTED_AGENTS_DO_SIZE`) instead of the VM's `agent.json` and a worker
  restart (RUSTGRID-130). Local workers are unchanged.
- Release publication no longer updates the hosted agent on App Platform. A
  stable release's approved job verifies the Linux archive against its
  checksum and the workflow, tag and commit that built it, and produces an
  `agent-release.json` file. RustGrid's backend takes that file through its
  own review, and merging it deploys the hosted agent (#186). The release
  workflow also updates the advertised worker version with the URL and digest
  and names the failing API operation without logging response bodies (#183),
  and a protected manual workflow checks hosted update access (#184, #185).
- The repository rejects React and allows only Vue for front-end code; a CI
  check enforces this (#174).
- ctrlc moves from 3.5.3 to 3.5.4 (lockfile only).

## 1.20.1 - 2026-12-15

### Fixed

- Workers warn before implementation when a checkout lacks Actions workflows.
  Required checks can come from external providers. Missing results require
  attention, and polling reserves time for reporting before the run expires.

- Verification jobs use the dedicated worker claim, recovery, checkout-token
  and result endpoints. Workers recover uncertain claims before reserving
  more work and claim only free execution slots.
- Verification checkout credentials are scoped to one repository and revoked
  after checkout. Preparation and commands stop before the fixed server lease
  deadline, including during control-plane outages.
- Bounded, redacted reports are saved privately before delivery. A restart or
  lost report response replays the same result without repeating checks.
  Preparation errors and commands killed without an exit code now match the
  server result contract.

## 1.20.0 - 2026-12-14

### Added

- `rustgrid-agent setup` offers to configure Claude Code: it proposes the
  documented digest-pinned template and version, checks in a short-lived
  sandbox that the template reports that version, and only then writes the
  pins. Declining leaves the config unchanged. `rustgrid-agent status`
  reports whether the worker is ready for Claude Code runs and the command
  that fixes it when it is not; a run that fails for that reason points to
  the same command.
- L1 assisted execution in traced Claude Code sessions. A person opens each
  L1 cycle in RustGrid, choosing its action kind; the session's hooks take up
  that cycle, declare the chosen kind before the turn runs, then report the
  result and close the cycle. The agent never opens, confirms or declines a
  cycle. An action RustGrid holds for confirmation holds the prompt until a
  person confirms or declines it in RustGrid. Requires RustGrid API 3.38.0 or
  later; projects below L1 are unaffected.

### Fixed

- A refused progress comment no longer fails the run. The update is already
  saved as a run event; mirroring it onto the ticket is now best effort and a
  refusal is logged as a warning.
- serde moves off the yanked 1.0.229 (lockfile only).

## 1.19.4 - 2026-12-08

### Fixed

- A run no longer fails after its quality gate passed because the agent had
  removed a file with `git rm`. The worker committed the agent's changes with
  `git add` on every changed path, and `git add` refuses a path that is gone
  from both the working tree and the index. Such a deletion is already staged,
  so the worker now leaves it as it is and commits it with the rest.

## 1.19.3 - 2026-12-08

### Fixed

- A worker's quality gate no longer hangs when a tool asks a question.
  Captured commands inherited the worker's standard input, often the
  terminal running `rustgrid-agent serve`, so `cargo llvm-cov` asked there
  whether to install `llvm-tools-preview` and waited for an answer. The
  backend gate hung for over 90 minutes and runs were wound down
  mid-gate. Commands now get no input, as on CI.
- The backend gate's preparation also adds the Rust components the CI
  workflow's toolchain step names (`components:`), such as
  `llvm-tools-preview`, so the coverage step runs as it does on CI.

## 1.19.2 - 2026-12-07

### Fixed

- A run is no longer stopped as "stalled" while the worker runs its own
  quality gate. The duration history counted failures that stopped a gate in
  seconds, so a full gate (for example a 20-minute `cargo xtask ci-gate`)
  looked overdue, stopped counting as progress, and the run was wound down
  into a draft pull request mid-gate. Only passing gates are recorded now. A
  gate within its usual duration restarts the stall clock, so the agent's
  next session gets a full window. A gate far past its usual duration still
  ends the run as stalled.
- The duration history moves to `duration-history-v2.json` under the
  worker's `workspace_root`. The old `duration-history.json` held failures
  and is no longer read; it can be deleted.

## 1.19.1 - 2026-12-07

### Fixed

- Workers with Docker Sandboxes CLI (`sbx`) 0.55 can run again. `sbx` 0.55
  removed `--quiet` from `sbx create`, so every run failed before it started
  with "Docker Sandbox ... network admission failed after 3 attempts: ...
  error: unknown flag: --quiet". The sandbox is now created with no output
  flag, which every supported `sbx` (0.34 and newer) accepts; its output was
  only ever read on failure.
- A run whose completion handoff is stopped for running a worker-owned full
  command (such as `npm run build`) keeps its one restart to hand in
  completion evidence. Before, that stop used up the restart, and a run that
  had finished the work failed and lost it.
- Each agent session now reports its own rejected completion, so a run's
  events show what a later session was missing.
- A run that ends without completion evidence fails as "human intervention",
  naming what was missing, instead of "an unclassified local worker operation
  failed". Repeated worker-owned commands end the same way.

### Security

- `serde_json` 1.0.157 fixes RUSTSEC-2026-0649 and RUSTSEC-2026-0650.

## 1.19.0 - 2026-12-06

### Added

- The agent gets its epic and dependency context (AGENT-46). When the
  manifest carries `hierarchy`, the prompt gains an "Epic and dependencies"
  section: the epic's summary and acceptance criteria, blockers with their
  status and pull request, dependents and siblings, across projects. It is
  redacted like other ticket text and bounded to 4 KiB. The agent is told to
  follow contracts set by merged blockers in other repositories and to keep
  sibling tickets' work out of scope. A ticket with no parent and no
  relations gets no section.

- Ask-level guardrails are escalated instead of failing the run (AGENT-57).
  The plan check's escalation lines take `RUSTGRID_ESCALATION_GUARDRAILS`,
  and the worker and the IDE flush hook send those ids as `guardrail_ids`
  (RustGrid API 3.20.0), keeping boundaries in `boundary_ids`; a guardrail
  listed among the boundaries is moved over. A cloud run that hits an `ask`
  guardrail raises the escalation and ends waiting for an architect, and its
  rerun gets the decision; an IDE session gets it with a later prompt.
  Guardrail decisions are shown beside boundary decisions, and
  `guardrail_ids` in escalation responses defaults to empty for older
  servers. When RustGrid refuses the guardrail (`architecture_guardrail_unknown`,
  `architecture_guardrail_not_ask`, or an older server that does not accept
  the field), the run or session says plainly that it could not escalate it
  and why.
- A run can start from an existing pull request branch, an attached patch, or
  both, given by RustGrid as `metadata.starting_point`. The worker advertises
  the `run_starting_point` capability. It fetches the branch and continues on
  it, pushing back with `--force-with-lease` against the fetched head so the
  open pull request is updated rather than duplicated; it applies a patch with
  `git am`, falling back to `git apply --3way`, and commits it before the
  agent starts, stopping the run for a person with the conflicting files when
  it does not apply. Unknown `starting_point` fields are rejected, and the
  worker refuses to work on or push to the default branch. The run summary,
  the `starting_point` run step and the pull request body say what the run
  started from. Runs without `starting_point` are unchanged. (AGENT-50)
- Elastic run time budget, worker v1 (AGENT-51): a `time_budget` module with
  a soft deadline (the run timeout), bounded extensions
  (`run_extension_step_seconds`, default 15 min) and a hard ceiling
  (`run_ceiling_seconds`, default 3× the run timeout, capped at 4 h), plus an
  optional cost ceiling. The manifest may send
  `time_budget: {soft_seconds, max_seconds, step_seconds, max_total_tokens}`;
  it is ignored when absent. A deterministic extension rule extends
  progressing runs and winds down stalled, looping, ceiling-bound or
  ever-growing runs, recording every decision with its inputs. A local
  duration history (`duration-history.json`) gives elastic gate-step limits
  (p90 × 1.5, 3× the configured limit on a cold cache, never below it). The
  agent prompt asks for a `RUSTGRID_PROGRESS:` estimate, used as one signal
  only. The history file is updated under a lock, bounded, and tolerated when
  corrupt. `time_budget::checkpoint` commits the work in progress as
  `WIP: <ticket> checkpoint` (leaving out pre-existing dirty paths, secrets
  and build output), pushes it to the run's branch with a lease or as a
  fast-forward (never the default branch, checked against origin's `HEAD`
  too), opens a draft pull request or updates the checkpoint section of the
  open one with what is done, what is left and the gate status, and gives the
  failure message `timed out with checkpoint: <branch> <PR url>`.
- The elastic time budget now drives live runs (AGENT-52). The supervisor
  stops a run at the budget's moving deadline, capped at its ceiling, instead
  of the fixed run timeout; lease loss and shutdown still stop it at once. A
  background sampler observes the run every `run_sample_interval_seconds`
  (default 60) and again at the checkpoint time: its phase, diff and commits,
  gate test counts (carried forward over a compile failure), failed gate and
  CI repair attempts, token use and the agent's `RUSTGRID_PROGRESS:`
  estimate. Gate steps get elastic limits from the duration history, which
  records each step's duration. A run the budget winds down is checkpointed
  (a `WIP` commit without baseline-dirty paths or secrets, a safe push and a
  draft pull request) and ends timed out with `timed out with checkpoint:
  <branch> <PR url>`. Every extension and wind-down is published as a
  `time_budget` step with its inputs.
- A run the time budget winds down at its hard or cost ceiling while still
  progressing continues automatically (AGENT-52): after its checkpoint is
  pushed with a draft pull request and the run has ended, the worker creates
  a run of the same ticket on itself that starts from the checkpoint branch
  (`starting_point`), with the same model and run metadata, its lineage
  (`continuation_of`, `continuation_index`, `continuation_root_run_id`) and a
  prompt carrying the checkpoint's done and left summary. The ending run's
  message becomes `timed out with checkpoint; continued as run <id>: <branch>
  <PR url>`. At most `max_continuations` (default 3) per chain; never after a
  stall, a loop, lease loss, cancellation, a drain, a policy stop, a failed
  checkpoint, or on a hosted worker. A refused create is logged and the run
  ends with its checkpoint message.

### Fixed

- `cargo-machete` is available to the gate on `aarch64` sandboxes
  (AGENT-49). With no pinned build for the sandbox's architecture, it is
  built with `cargo install --locked` at the workflow's
  `CARGO_MACHETE_VERSION`, outside the repository, and cached with its
  SHA-256. A gate that fails only on the check of a tool that could not be
  prepared is no longer sent to repair: the run is delivered, and its summary
  names the tool, the reason and the skipped check, which CI still runs.
- A temporary RustGrid outage no longer stops `serve`. On a `5xx`, `429`,
  timeout or connection failure, the heartbeat, assigned-run listing, queue
  stream and queue replay, and connecting at startup, are retried indefinitely
  with backoff from 1 to 60 seconds and jitter, per kind of call. One
  `RustGrid unavailable since …; retrying` line is logged when a call becomes
  unavailable (at most once a minute), and another when it is reachable again.
  SIGTERM or Ctrl-C stops the waiting at once. A hosted worker
  (`--exit-after-run`) still gives up at startup after 5 minutes. Other
  answers, such as a `404` or an unreadable response, still exit. Before, the
  queue replay gave up after 6 attempts and the process exited. (AGENT-47)
- Runs in flight ride out short blips: lease renewal is retried every
  heartbeat while the last confirmed lease is inside its safety window, as
  before; a `401` or `403` on the lease now stops the run. (AGENT-47)

### Changed

- An approved release now also rolls out the hosted agent (AGENT-48): after
  the packages, binaries and Homebrew tap are published, the release workflow
  sets `HOSTED_AGENTS_AGENT_DOWNLOAD_URL` and `HOSTED_AGENTS_AGENT_SHA256` on
  the backend's App Platform app to the new Linux archive and waits for the
  deployment. See `docs/release-checklist.md`.
- `serve` and `watch` exit with status 3 and a `[fatal]` message when RustGrid
  refuses the worker's credential (`401`, or `403` on the worker's own
  endpoints), after cancelling active runs. The example systemd unit no longer
  restarts on that status and otherwise never stops restarting. An example
  launchd agent, with a `PATH` that finds Homebrew tools, is in
  `packaging/launchd`. (AGENT-47)

## 1.18.1 - 2026-12-04

### Fixed

- The backend gate gets its pinned tools on `aarch64` sandboxes, such as Docker
  Sandboxes on Apple Silicon. The worker reads an architecture-specific
  checksum (`CARGO_*_SHA256_AARCH64`) next to the `x86_64` one
  (`CARGO_*_SHA256`), downloads the build for the sandbox's architecture, and
  checks it against that pin. A tool with no pin for the architecture is
  reported as "no aarch64 checksum pinned for …" instead of a checksum
  mismatch. A gate that ran only in part also shows on the ticket as a
  `not_run` quality-gate check, so it no longer looks like a pass. (AGENT-43)
- A failing quality gate is no longer taken for one killed for lack of memory
  because its output mentions a kill. Only whole, tool-specific lines count
  (the linker driver's `terminated with signal 9 [Killed]`, Cargo's
  `process didn't exit successfully: … (signal: 9, SIGKILL: kill)`, the
  kernel's `Memory cgroup out of memory: Killed process`, the shell's
  `<pid> Killed` at the start of a line, and cargo-nextest's `SIGKILL [...]`
  status line or `(test aborted with signal 9: SIGKILL)`), besides the gate
  itself exiting from SIGKILL. Before, a
  passing test named like `…_killed_by_sigkill_…`, a panic message quoting
  `signal: 9 (SIGKILL)`, or a compiler error quoting `"out of memory"` made any
  failing gate look killed, so the run blocked asking for more memory instead
  of repairing the code; this repository's own tests did that. When no time is
  left to retry with fewer build jobs, the run still stops, and now says that
  no retry ran. The retry gets what is left of the gate's timeout instead of a
  fresh one, starts only with at least as much time left as the killed run
  took, and if it still runs out of time the run stops as out of memory rather
  than as a generic timeout. Transient-network retries of a gate now share the
  gate's timeout too, and are not started with less than 30 seconds of it
  left. The retry step is completed or failed, and an out-of-memory stop
  during a CI repair keeps the pull request linked. (AGENT-41)
- A quality gate killed for lack of memory (`ld terminated with signal 9
  [Killed]`, or a gate process that exits from SIGKILL) is an
  infrastructure failure, not a code failure, and no longer sends the coding
  agent back. The worker retries the gate once with `CARGO_BUILD_JOBS` set to
  half the sandbox's CPUs. If it is killed again, the run stops for a person
  with a message naming `executor.memory` and what the sandbox had, and the
  workspace is kept. Gates now get a `CARGO_BUILD_JOBS` sized to the sandbox's
  memory, and `serve` warns at startup when `max_concurrency × executor.memory`
  is more than 85% of `executor.capacity_memory`. (AGENT-41)
- A cancelled CI job no longer fails a finished run. A required check that was
  cancelled, timed out, never started, went stale, or failed without a log
  (including a 404/410 from GitHub's job-log endpoint) no longer starts the
  coding agent. The worker asks RustGrid to rerun its failed jobs once per
  commit (`POST /agent-runs/{run_id}/ci-reruns`), because the run's GitHub token
  only reads Actions. It checks first that the pull request's head is still its
  commit and that the run is from its own branch. If the rerun is still red for
  an infrastructure reason, if RustGrid refuses or does not support the rerun,
  or if the pull request head moved, the run stops for a person and names the
  check. The pull request stays open and the ticket goes to `awaiting_review`
  (`failure_kind: ci_needs_attention`), not `blocked`. A real test failure
  after a rerun goes back to the coding agent, within the usual repair limit.
  This needs a RustGrid with RUSTGRID-87. With an older RustGrid (which answers
  `404`), a cancelled required check goes to a person without a rerun.
  (AGENT-42)
- A CI repair ends as "no change needed" only with the explicit
  `RUSTGRID_CI_REPAIR: NO_CHANGE_NEEDED` line. A bare completion with an empty
  diff goes through the usual evidence checks and the remaining repair
  attempts. Declaring no change needed for a real test failure blocks the run
  for a person. (AGENT-42)

## 1.18.0 - 2026-12-04

### Added

- The backend gate really runs. When a repository's gate is
  `cargo xtask ci-gate`, the worker installs the `cargo-nextest`,
  `cargo-llvm-cov`, `cargo-deny` and `cargo-machete` versions its
  `ci-quality-gate.yml` pins, refusing any download whose SHA-256 does not
  match, plus `sqlx-cli`, and starts a migrated disposable Postgres of CI's
  image. The gate gets its own 45-minute timeout. A part that cannot be
  prepared is named in the pull request and the gate falls back to reporting
  what it could not run. `provision_gate_tools: false` turns it off.
  The pins come from a copy of the base commit's workflow taken right after
  cloning, before the agent runs, so nothing the agent writes to the clone
  (refs, replacements, forged objects) chooses them. Host runs install into a
  bin directory of their own, first on `PATH` (also under sudo on
  `disposable_vm`), and share a verified tool cache per repository; both are
  group-writable only on `disposable_vm`. The Postgres port is read from a
  marker line. A repository gate that failed once can no longer publish by
  running out of time or by being classed as unavailable in a later round.
  `max_workspace_bytes` now defaults to 20 GiB. (AGENT-39)
- Verification jobs. The worker advertises a `verification` capability and
  runs `verification` jobs RustGrid assigns through the same queue, lease and
  heartbeat machinery as runs: it checks out exactly the pull request's
  `head_sha` (refusing when the fetched head differs), prepares the sandbox
  like a run without starting Codex or Claude Code, runs the job's commands in
  order until the first failure, and reports each command's exit code,
  duration, log SHA-256 and redacted 200-line log tail to
  `POST /agent-runs/{job_id}/verification-result`. Nothing is committed or
  pushed, and the sandbox and workspace are always removed. A job that needs
  Postgres reports the error "this worker can't provide Postgres" rather than a
  failed check. `rustgrid-agent verify --repository owner/name --sha <sha> --
  <command>...` runs the same flow locally and prints the result. (AGENT-29)

- A conflict when rebasing onto the latest base branch no longer fails the run.
  The worker keeps the rebase in progress, gives the agent the conflicted files
  and the base commits that touched them, and asks it to keep both sides'
  intent, renumbering a colliding migration after the base's highest. It then
  continues the rebase, re-runs the quality gates and publishes. Each attempt is
  a run step, with at most two per run. An unresolved conflict aborts the
  rebase, keeps the workspace and commits, and fails the run with
  `metadata.failure_kind = "merge_conflict"`, `metadata.conflicted_files` and a
  short message without git's output or `hint:` lines. (AGENT-30)
- When the repository declares a full local gate, a `verify` package script or
  `cargo xtask ci-gate`, the worker runs it as the last required quality gate
  before publishing, and the pull request lists parts it skipped for lack of a
  service such as Postgres. (AGENT-30)

### Changed

- When the agent process exits unsuccessfully, the run's failure step and the
  worker log record its exit code or signal and the last 50 lines of its
  stderr (at most 16 KiB), secrets redacted. The failure is classified by its
  cause (out of credits, rate limited, killed by the sandbox, timeout) instead
  of as an unclassified worker failure. An agent that had already reported
  complete delivery and validation evidence, still current for the tree,
  before exiting non-zero no longer fails the run: a warning step records
  "exited with code N after completing" and the quality gates decide whether
  the change is published. (AGENT-34)
- Publication survives GitHub hiccups. Git push and fetch against `origin` and
  pull-request lookup and creation classify GitHub errors as transient (5xx,
  429, rate-limited 403, connection resets, timeouts, DNS failures, and Git
  server faults such as `fatal error in commit_refs_rules`) or permanent (401,
  other 403s, 404, 422, non-fast-forward, protected-branch and ruleset
  rejections). Transient errors retry with jittered exponential backoff from
  5 s, capped at 2 minutes per wait and 10 minutes per step, honouring
  `Retry-After` and `x-ratelimit-reset`, and each retry is logged as a run
  step. A push re-checks the remote head before every attempt. When GitHub
  stays down the run fails with "GitHub was unavailable while publishing: …",
  keeps its commit for the next run to publish, and reports
  `metadata.failure_kind = "external_service_unavailable"` with
  `metadata.external_service = "github"`. Required-workflow polling skips a
  poll on a transient GitHub error instead of failing the run. (AGENT-28)
- Every failed run reports `metadata.failure_kind`: `human_intervention` for
  architecture escalations and other human hand-offs, `resource_limit` for the
  workspace size limit, and `other` otherwise. (AGENT-28)
- A run stopped because its workspace grew past `max_workspace_bytes` is now a
  resource-limit failure instead of an unclassified one. The run blocks for the
  operator, and its error, ticket comment, and worker log read "The run's
  workspace reached the worker's 20.0 GiB limit (max_workspace_bytes in
  <config path>). Raise it and restart the worker, then run the ticket again."
  The exact byte counts stay in the `run_failed` step details. (AGENT-27)
- At startup the worker logs the total size of retained run workspaces when it
  exceeds `max_workspace_bytes`, with steps to remove them. (AGENT-27)
- `README.md` and `docs/operations.md` explain workspace sizing: that Rust
  and other compiled-language repositories usually need 20–40 GiB, that
  interpreted-language repositories usually fit in 5 GiB, that the limit
  applies per run, and how to clean up retained workspaces safely.
  (AGENT-27)

### Fixed

- The backend gate runs with CI's environment. It applies the workflow's
  top-level `env:`: its Cargo build settings, so it no longer builds with full
  debug symbols and gets its linker killed for running out of memory
  (`ld terminated with signal 9`), and the configuration the tests rely on,
  such as `HTTP_BODY_LIMIT_BYTES`, without which tests sending more than
  1 KiB failed with 413. Variables the worker sets itself, ones that choose
  which programs run, and non-literal values are never taken from the
  workflow. (AGENT-41)
- A failed or cancelled run no longer leaves its ticket in a stage status such
  as **Gates running**: the ticket returns to the status it had when the run
  started, or `in_progress`. (AGENT-30)
- A run whose failure report RustGrid refuses no longer stays `running`. Run
  error messages and output summaries are capped at RustGrid's 5,000-byte
  limit, keeping the start and end of the output with an omission marker
  between them, and a terminal update RustGrid still rejects as invalid (400,
  413 or 422) is sent once more with a short fixed message. (AGENT-35)
- A repository gate that fails on a missing tool is now recognised when the tool
  colours its output (cargo's `error: no such command`), so it is reported
  instead of blocking the run. (AGENT-36)
- Editing only documentation after a focused validation no longer makes the
  validation stale. Evidence also records the source tree without `.md`,
  `.mdx` and `.adoc` files and files named `LICENSE` or `COPYING`, and stays
  current while only those change; a code edit, including a `.txt` file,
  still invalidates it. (AGENT-40)
- The idle retry message no longer reads "attempt 4 of 3". Idle attempts are
  counted per phase, the count never exceeds its maximum, and the compact
  handoff that asks for completion evidence gets a single attempt of its own
  instead of being retried with the same prompt. (AGENT-40)
- Finished work is no longer thrown away when that handoff stays silent. If
  the agent's last completion message still passes the same readiness check
  a clean exit needs, the worker runs its quality gates and publishes;
  otherwise the run blocks with a message that the retained workspace holds
  the completed work, instead of a bare idle timeout. (AGENT-40)
- When the agent process exits with an error, the run's error now names its
  exit status instead of the generic "an unclassified local worker operation
  failed", and a clean exit without completion evidence says so. (AGENT-40)

### Security

- Secret redaction also covers RustGrid model gateway tokens (`rgmg_…`), and
  prefixed tokens whose body contains `_` are redacted whole instead of being
  cut short at the underscore. A worker's stderr tail is redacted as a whole,
  so a private key spanning several lines is removed entirely. (AGENT-34)
- The backend gate never takes from its workflow the variables that choose
  which programs run (`PATH`, loader, compiler, linker, runner and wrapper
  settings, toolchains, registries, Git and GitHub), nor non-literal values.
  (AGENT-41)

## 1.17.0 - 2026-12-02

### Added

- Before the agent starts, the worker installs the Playwright Chromium the
  repository's own Playwright version expects (`node_modules/.bin/playwright
  install chromium`, no `--with-deps`), when the lockfile resolves
  `@playwright/test` or `playwright`. Host-run executors share a cache keyed by
  Playwright version and get `PLAYWRIGHT_BROWSERS_PATH`; Docker Sandboxes keep
  their own cache. If the install fails, the run continues and the agent and
  the run summary say browser tests couldn't run. (AGENT-22)
- When a repository has `rust-toolchain.toml` or `rust-toolchain` and `rustup`
  is available, the worker installs that toolchain and its components
  (`--profile minimal --no-self-update`), runs `cargo fetch --locked`, and
  sets `SQLX_OFFLINE=true` for the agent and quality gates when `.sqlx` exists.
  Failures are reported the same way. (AGENT-23)

### Changed

- When the agent defers validation to the worker and no worker quality gate
  exercises the changed files, the run says so: the run summary and the pull
  request description state that the change wasn't validated, and the ticket
  gets a failed quality gate result whose check is `not_run`. A deferral that
  a gate covers behaves as before. (AGENT-24)
- A Claude Code session traced on a ticket attaches a pull request to that
  ticket only when the pull request's branch carries the ticket key, as the
  branch the session is moved to does. Other pull requests the session opens
  still appear on the run as `ide.pull_request` events but no longer move the
  ticket. (AGENT-26)

### Security

- The container image keeps npm's bundled `tar` on 7.x (7.5.24) and installs a
  package with the patched npm during the build, so a patch that breaks npm
  fails the build. `.grype.yaml` accepts GHSA-25mm-r35j-6hgm for npm's bundled
  `tar` only: it affects synchronous extraction, which npm doesn't use, and
  `tar` 8 drops the streaming API npm relies on. (AGENT-25)

## 1.16.0 - 2026-12-01

### Added

- `rustgrid-agent api` can update versioned resources, such as assigning a
  ticket or changing its status. `--if-match <ETAG>` sends `If-Match`
  unchanged, `--if-match-from <PATH>` reads that path first and sends its
  `ETag`, and `--show-etag` prints the response `ETag` on stderr. A 412 exits
  non-zero with a `conflict:` error that says to re-read the resource; it is
  never retried. Linked Claude Code sessions are told how to use it.
  (AGENT-21)

## 1.15.0 - 2026-12-01

### Added

- `rustgrid-agent api <METHOD> <PATH>` calls the RustGrid API with your own
  API key, stored once with `rustgrid-agent api-key set` in the OS keychain.
  The key is never printed, put in the environment, or shown to Claude, so a
  Claude Code session no longer needs it pasted into the chat or exported.
  `trace install` asks for the key once, without echoing it. `/rustgrid-link`
  tells the session to use the command, and when no key is stored Claude
  gives the one command that stores it. `trace status` shows whether a key is
  stored. `api-key status` and `api-key remove` manage the
  key. (AGENT-20)
- Comments on a linked ticket now reach the Claude Code session working on
  it. When someone writes or edits a comment after `/rustgrid-link`, the next
  prompt passes it to Claude as steering for the work, and Claude tells you
  about it. Your prompts still come first: when a comment conflicts with what
  you asked, Claude asks which to follow. Comments from before the link are
  not repeated, and `trace check` shows new comments too. (AGENT-18)

### Fixed

- Codex runs report token usage for each model call as it happens, even while
  Codex is running a long command and printing nothing. Before, a call made
  just before such a command was reported only when the command finished. The
  total still settles when the turn ends. When the usage receiver cannot
  start, the run now shows a step with the error instead of only a warning on
  the worker's stderr. (AGENT-19)
- A worker that sat idle for hours no longer fails its next run when the
  first `sbx ls --json` prints something besides JSON. The call is retried up
  to three times, a JSON document with a notice around it is accepted, and a
  persistent failure is reported as transient infrastructure, so RustGrid
  retries the run instead of blocking the ticket on a person. The error now
  includes a redacted excerpt of the output. (AGENT-17)

### Dependencies

- Update `sha2` to 0.11.3. 0.11.2 was yanked from crates.io, which fails the
  dependency policy check.

## 1.14.2 - 2026-11-29

### Fixed

- A pull request opened from a Claude Code session that `/rustgrid-link`
  moved onto the ticket's branch can be merged from the RustGrid console
  again. The session's run kept the branch the session started on, so
  RustGrid refused the merge with `agent_pull_request_branch_mismatch`. After
  switching, the link now records the ticket's branch and head on the run. A
  failed update does not block the link: the next prompt retries it, and
  `trace status` shows the failure. A checkout made before a pull request is
  opened is reported the same way.

### Dependencies

- Update `anyhow` to 1.0.105, `clap` to 4.6.10, `ctrlc` to 3.5.3, `regex` to
  1.13.2, `sha2` to 0.11.2, `uuid` to 1.29.3, and `zeroize` to 1.9.2.
- Update `anchore/scan-action` to 7.4.3, `anchore/sbom-action` to 0.24.4, and
  `EmbarkStudios/cargo-deny-action` to 2.1.4, each pinned to its commit.

## 1.14.1 - 2026-11-26

### Fixed

- An IDE session linked under 1.13 or earlier no longer announces old
  architect decisions as news after the upgrade. When the link's list of
  decisions was full, decisions older than it were told again on the first
  check; the cutoff now comes from RustGrid's times for the decisions the link
  had.
- The architect decisions in `architecture.md` stay newest first. Decisions
  kept from an earlier version now take the time RustGrid sends, so later
  decisions no longer list below them, and decision times are compared as
  times, so offsets and fractions of a second order correctly.

## 1.14.0 - 2026-11-25

### Added

- IDE sessions keep Claude out of the architecture contract's protected
  paths. A new `PreToolUse` hook blocks file edits to `read_only` paths, and to
  `ask` paths until an architect approves an escalation for the boundary. It
  reads only the contract the link wrote and lets the edit through on any
  problem. Run `rustgrid-agent trace install` again to add the hook;
  `trace status` says when it is missing.
- Claude Code IDE sessions hear about architect decisions while they work.
  On every prompt the trace hook polls RustGrid's
  `GET /agent-runs/{run_id}/updates` (RustGrid API 2.3.0) with a 3-second
  timeout. When an escalation on the ticket was decided or raised, or the
  ticket's title, status or description changed, it rewrites `architecture.md`
  and `ticket.md` and tells Claude in plain terms, for example "Architect
  approved protected-1,3,4,5,6 for RUSTGRID-33: …". If RustGrid can't be
  reached, the session keeps its copy and says so once per outage.
- `rustgrid-agent trace check` runs the same check by hand.

### Security

- The container image moves to Node 24.22.3, which fixes the High-severity
  Node CVEs the image scan reported in 24.22.1.
- `url` moves to 2.5.9 for RUSTSEC-2026-0592, a stack overflow in
  `Url::origin()` on nested `blob:` URLs. The agent never calls
  `Url::origin()`, but the advisory failed the dependency policy check.

### Fixed

- The worker's diff check now enforces the contract's protected paths, which
  were only in the prompt. A change to a `read_only` path fails the run as a
  human-intervention block, even after an approval; a change to an `ask` path
  raises an escalation unless an architect already approved that boundary.
  Both apply when the ticket declares no boundaries.

## 1.13.0 - 2026-11-18

### Added

- Claude Code IDE sessions work under the project's architecture contract.
  `/rustgrid-link` writes it to `architecture.md` next to `ticket.md` and gives
  Claude its guardrails and protected paths. When a reply ends with the plan
  check's escalation lines, the trace hook raises the escalation for an
  architect. A failure is kept in `architecture.error`.

### Fixed

- A run after an architecture escalation was decided now gets the decision.
  The manifest's new `decided_escalations` (RustGrid API 2.2.0) reaches the
  prompt and, for IDE sessions, the linked context, with the architect's
  resolution. An approved escalation's boundaries count as declared in the diff
  check. Before, the second run never saw the decision: after an approval its
  diff check raised the same escalation again and blocked, and a rejection's
  guidance never reached the agent.
- Agents now see the contract's guardrails and protected paths. The worker
  dropped them, and the boundaries' `access` and the contract's `standard`,
  when it read the manifest.

## 1.12.0 - 2026-11-14

### Added

- The Git config key `rustgrid.branchPrefix` sets the prefix of ticket branches,
  per repository or with `--global`. `/rustgrid-link` and cloud runs both use
  it, so `git config rustgrid.branchPrefix rustgrid` gives
  `rustgrid/add-437-<title>`. Without it, branches start with `agent/` as
  before.

### Changed

- Ticket titles in branch names are cut at the last whole word within 48
  characters instead of mid-word (`…-and-registration`, not
  `…-and-registration-d`).
- Every new Claude Code conversation (startup or `/clear`) starts unlinked
  from RustGrid, even on a branch named after a ticket. The first prompt asks
  for `/rustgrid-link`. A branch name no longer links a session by itself.
  `/clear` in a linked session closes that ticket's run at the clear. Resumed
  and compacted conversations keep their link.

### Fixed

- A trace flush running while a session was relinked no longer drops the
  earlier ticket's run before it is ended.
- New and recovered Docker Sandboxes allow Playwright's browser download CDNs
  and redirect targets, npm, and Ubuntu/Debian system package repositories.
  Codex and Claude Code can install Playwright and matching browsers inside
  their sandbox without changing the host's global network policy.

## 1.11.0 - 2026-11-11

### Changed

- Cloud runs report token usage once per model call while the session runs,
  instead of once at the end, so RustGrid's consumption and cost over time
  show every call. Claude Code calls come from each `assistant` message's
  usage. Codex calls come from Codex's OpenTelemetry `response.completed`
  logs, which the worker receives on `127.0.0.1` with a per-step token; only
  token counts, model and service tier are kept. In a Docker Sandbox the
  worker allows `localhost:<port>` for that sandbox only.
- When a turn ends, the provider's aggregate usage is reconciled with the
  calls already reported, so totals still match billing. Without a per-call
  source the aggregate is reported as before.
- Budget advisories can fire during a session, since token counts now grow
  as calls complete. Codex turns wait up to 3 seconds at the end for the last
  usage export.

### Security

- The container image pins Claude Code 2.1.251, which fixes
  GHSA-5xjx-9qx6-jcrv (High) in 2.1.246.

## 1.10.0 - 2026-11-09

### Changed

- A cloud run starts from a branch no earlier run has touched. If the ticket's
  branch `agent/<key>-<title>` already exists, locally or on GitHub, the run
  creates `agent/<key>-<title>-<run-id>` from the base branch instead of
  building on the old commits and reusing the old pull request. The existing
  branch is left untouched and reported as stale in the `branch_create` step
  (`stale_branch`), in a "Stale branch" section of the pull request body, and
  in the run summary. A run recovering its own earlier work keeps the branch it
  recorded.

## 1.9.1 - 2026-11-09

### Fixed

- A required GitHub workflow that completes as `skipped` or `neutral`, such as
  CI whose jobs only run when a PR has a `run-ci` label, is treated as not run
  instead of as a failure. Agent runs no longer end blocked on it; the run's
  step reports the workflow as skipped by its trigger conditions.
- Required-workflow failure diagnostics leave out skipped jobs, whose logs
  GitHub cannot serve (404 `BlobNotFound`), and no longer list skipped steps as
  failed steps.

## 1.9.0 - 2026-11-08

### Changed

- `/rustgrid-link KEY` puts the repository on a branch named after the ticket
  (`agent/<key>-<title>`), so a session's work no longer lands on whatever
  branch happened to be checked out. A branch that already names the ticket is
  kept, an existing branch of that name is reused, and otherwise one is created
  from the current commit with uncommitted changes carried over. If git refuses
  the switch, the session stays linked on its branch and Claude says how to
  switch.

## 1.8.2 - 2026-11-08

### Fixed

- `/rustgrid-link KEY` links the session when a file is open in VS Code. The
  extension adds a note about the open file or selection to the prompt, so the
  hook did not recognise the command: the session stayed unlinked, or on the
  ticket it already had, and Claude wrongly said tracing was not installed.
  `/rustgrid-link` without a readable key is now refused with a usage hint, and
  if a link still does not happen Claude points to `rustgrid-agent trace status`.

## 1.8.1 - 2026-11-08

### Fixed

- A traced session no longer stops uploading when RustGrid answers a telemetry
  batch with "idempotency key was reused with different data". That answer
  means an earlier attempt already recorded the batch's events, so the worker
  moves on to the session's prompts, replies and summary.

## 1.8.0 - 2026-11-08

### Added

- `/rustgrid-link KEY` gives Claude the ticket's whole content: title, type,
  status, priority and description, plus the local paths of its attachments,
  which download in the background into the repository's git directory. The
  ticket is also saved as `ticket.md` next to them. Loading stays within the
  prompt hook's time limit; if it can't, the session is still linked.

### Fixed

- A reopened IDE run gets a new summary each time it closes. Every close
  reused the first close's request key, so RustGrid could replay the first
  summary instead of writing one for the latest prompt.
- Signing in again no longer stops a session's uploads. RustGrid refuses writes
  to runs the earlier sign-in started; the failing upload was retried forever
  and blocked the session's later replies and its run's close. Refused
  telemetry is now skipped and the rest of the run still uploads. A run whose
  prompts and replies are refused too stops uploading, and `trace status`
  explains why.

## 1.7.0 - 2026-11-07

### Changed

- A traced IDE session's run closes when the turn that opened a pull request
  finishes, so the ticket shows the agent report and summary right away instead
  of after the session ends or sits idle. Another prompt reopens the run, which
  closes again only when it opens another pull request.

### Added

- Codex can run on the tenant's OpenAI API key through the RustGrid model
  gateway, the same way Claude Code runs on the Anthropic key. RustGrid selects
  this by signing a version 2 policy with `agent.provider: "codex"`; the worker
  gets a run-scoped gateway token for each session and points Codex at it with
  a worker-owned model provider. The key never reaches the worker, and no Codex
  login is needed on it, which lets hosted runs use any Codex model RustGrid
  serves through the API key. Version 1 policies keep using the worker's own
  Codex login unchanged.

## 1.6.4 - 2026-11-07

### Fixed

- Starting a new conversation in the IDE (its **+** button) closes the run of
  the session it replaced, with its summary comment. Claude Code does not report
  the end of that session, so its run used to stay open, its timer still running,
  until RustGrid closed it two hours later. When a session starts, a session in
  the same folder with no turn running for 30 seconds is ended. A session anywhere
  is ended after 30 minutes without activity.
- A session that was ended and gets another prompt reopens its run on the same
  ticket, instead of tracing onto a closed run.
- Ended sessions whose run never closed are retried when a session starts, for
  up to a week.

### Changed

- Background upload problems are kept in `~/.rustgrid/trace/<session-id>.error`
  and shown by `trace status`, instead of being discarded.

## 1.6.3 - 2026-11-07

### Changed

- An IDE session's timeline keeps only Claude's final reply for each prompt,
  recorded as that prompt's outcome when the turn ends. Interim narration and
  read-only tool calls (Read, Grep, Glob) are no longer posted; the activity
  steps already show them.
- `/rustgrid-link` no longer shows up as a blocked prompt. The hook passes the
  link to Claude, which confirms it in one line. A failed link still blocks
  with the reason.
- The `/rustgrid-link` command file is refreshed when it is out of date.

## 1.6.2 - 2026-11-07

### Fixed

- The container image builds again: it now includes the Claude Code command
  and settings templates that `trace install` embeds.

Version 1.6.1 was never released; its release run was cancelled before
publishing anything. Its changes ship in 1.6.2.

## 1.6.1 - 2026-11-07 (not released)

### Added

- `rustgrid-agent trace install` sets up IDE session tracing in one step. It
  writes the Claude Code hooks for the binary's real location into managed
  settings (asking sudo for that step), merges with any settings already there,
  installs the `/rustgrid-link` command, signs the computer in if needed, and
  checks that everything works. `--user` writes your own settings instead.
  Device management can run it as root with `--no-login`.
- `rustgrid-agent trace status` shows whether sessions are traced, where the
  hooks are, whether RustGrid answers, which ticket the current branch links
  to, and the last traced session.
- `rustgrid-agent trace uninstall` removes exactly what `install` added.
- The Homebrew formula tells you how to turn tracing on.

## 1.6.0 - 2026-11-07

### Added

- `rustgrid-agent trace` traces Claude Code sessions in a person's IDE onto
  the RustGrid ticket they work on, as an interactive run: prompts, activity
  steps, commands with their output, edited paths, Claude's replies, priced
  token usage and pull requests, then one summary comment when the session
  ends. Text is redacted before it leaves the machine.
- Sessions link to a ticket from the branch name or with
  `/rustgrid-link ADD-123`; prompts are blocked until a session is linked and
  the computer is signed in.
- `packaging/claude-code/` holds the managed-settings hooks and the
  `/rustgrid-link` command for rolling tracing out so it cannot be turned off.
  Requires RustGrid with interactive runs.

## 1.5.2 - 2026-11-03

### Fixed

- On a RustGrid-hosted VM, the coding agent and quality gates now run with the
  run user's own home. The worker's `HOME`, `USER`, `LOGNAME`, `SHELL`, `MAIL`,
  `TMPDIR` and `XDG_*` variables are no longer carried across `sudo`, so npm,
  git and Claude Code stop failing on the worker's private home
  (`EACCES` on `~/.npm`).

Version 1.5.1 was never released; its tag points at a commit still versioned
1.5.0.

## 1.5.0 - 2026-11-03

### Security

- Update rustls and the other locked dependencies to clear RUSTSEC-2026-0285,
  -0346, -0348, -0349, -0381 and -0382, and replace the yanked
  `async-executor`.
- The container image uses Node 24.22.1 and npm's bundled `brace-expansion`
  5.0.11 and `undici` 6.29.1, clearing the high and critical findings in the
  Node 24.18.1 image.

### Fixed

- A worker no longer stops taking runs after an attempt fails: it holds back a
  ticket only while an attempt for it is in flight, so a RustGrid retry of a
  failed ticket starts instead of occupying the worker's capacity forever.
- Required GitHub workflows that never appear on the pushed commit (not defined,
  or not triggered for the branch) are skipped after a five-minute discovery
  window instead of holding the run until its timeout. The skipped names are
  reported in the `required_workflows` step.
- JavaScript quality gates (`npm`, `npx`, `pnpm`, `yarn`, `bun`) that run in
  the repository root are skipped when the repository has no `package.json`
  instead of failing every validation attempt. Gates that change directory
  still run.
- An idle queue stream read timeout is treated as an idle poll instead of being
  logged as an unavailable stream.
- An execution-protocol event built from an older state is rejected as a
  revision conflict instead of as a mismatched causation id.

### Changed

- Claude Code reaches Anthropic through RustGrid's model gateway. Before each
  Claude session the worker requests a run-scoped token from
  `POST /agent-runs/{run_id}/model-gateway-token` and passes it to Claude Code
  only; the tenant's Anthropic key stays in RustGrid and no Anthropic secret is
  needed in Docker Sandboxes. Claude sandboxes get a sandbox-scoped network
  allow rule for the RustGrid API host. A tenant without a valid Anthropic
  connection stops the run for human intervention.

### Added

- RustGrid-hosted VMs: `rustgrid-agent bootstrap` exchanges the one-time token
  RustGrid places in a VM's user-data for that VM's worker credential and
  writes a single-run configuration, and `serve --exit-after-run` exits once
  the assigned run finishes. The new `disposable_vm` executor treats the VM as
  the isolation boundary and runs the coding agent and quality gates as an
  unprivileged user through sudo, passing only allowlisted and run-scoped
  variables. It refuses to start from a configuration `bootstrap` did not
  write.
- Run Claude Code as the coding agent when RustGrid signs a version 2
  execution policy with `agent.provider: "claude"`. Claude Code's
  `stream-json` output is translated into the worker's agent event stream, so
  worker-owned gate interception, focused-validation evidence, completion
  checks, idle detection, budgets, telemetry, and token accounting apply
  unchanged. Version 1 Codex policies are read exactly as before. See
  [Claude Code runs](docs/claude-code.md).
- `executor.claude_template` and `executor.claude_version` pin the Docker
  Sandboxes template and Claude Code CLI version for Claude runs. Without them a
  worker stops Claude runs for human intervention and keeps running Codex.
- The container image installs the pinned Claude Code CLI
  (`CLAUDE_CODE_VERSION`, default `2.1.246`).

- Read the optional `architecture` contract from the run manifest, validate
  it, and include it in the Codex prompt with a plan check against the
  ticket's declared boundaries.
- Check agent-changed paths against the declared boundaries after every Codex
  session, and raise an escalation through
  `POST /agent-runs/{run_id}/architecture-escalations` instead of crossing a
  boundary. The run then blocks until an architect resolves the escalation.

### Changed

- Token-consumption reports name the run's agent (`codex` or `claude`) instead
  of always `codex`, and telemetry model calls name the agent and vendor.
- Child processes no longer inherit `ANTHROPIC_*` or `CLAUDE_CODE_*`
  variables.
- Image attachments are listed in the prompt with their preview path.

### Removed

- The GitHub Actions execution provider: the `execute` and
  `report-emergency-failure` commands, the hosted orchestrator, execution
  graph, and simulation, the cgroup-v2 command containment used on
  GitHub-hosted runners, the impact-map contract and its generator, the
  canonical `rustgrid-agent.yml` workflow, and the `Candidate` prerelease
  workflow. Use the persistent `serve` worker. Journals that still contain a
  `hosted_execution` checkpoint load without it.

## 1.4.55 - 2026-08-18

### Fixed

- Derive hosted repository-mutation failure identity from the active graph
  node's semantic attempt ordinal so consecutive ValidationRepair mutation
  attempts cannot collide.
- Preserve deterministic exact-replay identity and existing duplicate-event
  protection while allowing the bounded `replace_file` fallback to proceed
  after an earlier `apply_patch` failure.

## 1.4.54 - 2026-08-16

### Fixed

- Keep a validation-repair mutation on its active repair node and repository
  target after a recoverable patch rejection instead of advancing to another
  repair candidate.
- Apply the existing bounded mutation fallback policy to that repair attempt,
  including a serialized `replace_file`-only provider request, then continue
  through repository verification and validation rerun.

## 1.4.53 - 2026-08-16

### Fixed

- Persist completed validation evidence with the existing bounded execution
  graph checkpoint event contract so a non-zero validation exit can continue
  into structured failure diagnosis and validation repair.
- Preserve the normal passing-validation path and the complete captured process
  evidence while keeping backend event validation unchanged.

## 1.4.52 - 2026-08-15

### Fixed

- Preserve an active repository-mutation fallback decision through end-of-turn
  reconciliation so the immediately following provider request cannot restore
  the unrestricted mutation tool set.
- Enforce `force_replace_file` at the serialized provider boundary by exposing
  only `replace_file` with an explicit named tool choice after a rejected patch.

### Dependencies

- Update `base64` to 0.23.1, `clap` to 4.6.5, and `keyring` to 4.1.6.
- Update `actions/attest` to the immutable commit for 4.2.2.

## 1.4.51 - 2026-08-14

### Fixed

- Rank validation-repair targets using the existing planned target role and
  intent together with parsed assertion locations and repository evidence.
- Prefer the exact stale test expectation when the implemented behavior already
  matches the observed value, while avoiding unrelated source files that merely
  contain the same assertion values.

## 1.4.50 - 2026-08-14

### Fixed

- Preserve an active mutation fallback decision through the existing repair
  transition so the immediately following provider request exposes and forces
  only the policy-permitted `replace_file` tool.
- Add a generic hosted golden-path regression covering implementation,
  validation, review, pull-request publication, healthy partial reviewability,
  and canonical-result preservation when terminal callback transport is absent.

## 1.4.49 - 2026-08-11

### Fixed

- Classify the existing authoritative hosted tool checkpoint explicitly so a
  completed validation-repair notebook receives the backend's bounded
  checkpoint allowance instead of the generic event limit.
- Allow verified validation repair to persist its checkpoint and continue into
  the existing validation-rerun scheduling path.

## 1.4.48 - 2026-08-10

### Fixed

- Enforce an active mutation fallback policy in persisted repair-target model
  requests so only the permitted replacement tool is exposed and forced.
- Preserve the normal mutation tool set before and after the bounded fallback
  attempt while preventing a rejected patch tool from being selected again.

## 1.4.47 - 2026-08-10

### Fixed

- Include the structured mutation-fallback attempt ordinal in mutation failure
  identity so separate attempts against the same target cannot collide.
- Preserve strict duplicate failure protection and deterministic event replay
  while allowing each legitimate mutation attempt to record its own failure.

## 1.4.46 - 2026-08-09

### Fixed

- Preserve a bounded, failure-weighted tail when large non-zero validation
  output is summarized for validation diagnosis.
- Keep failing test names, assertion details, and source locations available to
  the existing validation parser instead of retaining only earlier passing-test
  output.

## 1.4.45 - 2026-08-09

### Fixed

- Execute the originating validation command after a successful validation
  repair by consuming its already-scheduled `RunValidation` handoff instead of
  selecting the identical decision again before process launch.
- Prevent a repaired validation gate from repeating `run_validation` until the
  semantic cycle guardrail fires while preserving the existing initial
  validation, repair, failure, and subsequent-gate flows.

## 1.4.44 - 2026-08-09

### Changed

- Define repository mutation as an execution-node capability shared by source,
  test, validation-repair, and diff-review-repair operations instead of
  branching reducers and tool routing on individual node kinds.
- Resolve mutation events through an intent-neutral, target-bound context that
  records the owning node, mutation intent, repository target, and target
  revision producer.
- Give validation-repair provider calls a durable reservation ledger so repair
  attempts are charged only after admitted provider work completes and are
  released without budget consumption when the call does not complete.
- Emit structured capability, mutation ownership, repair admission, active
  target, next target, and idempotent activation telemetry.

### Fixed

- Allow validation and diff-review repair nodes to own repository mutation
  evidence and revisions without reopening or rewriting completed initial
  implementation nodes.
- Make validation-repair activation atomic and replay-idempotent so duplicate
  delivery creates one repair node and event without consuming another attempt.
- Preserve retry and resume identity when mutation capability contracts are
  violated by reporting a structured `OrchestrationContractFailure` instead of
  an unclassified orchestration failure.
- Keep legacy journals replayable while enforcing capability, target identity,
  lifecycle evidence, and repair-accounting invariants for new checkpoints.

## 1.4.43 - 2026-08-09

### Changed

- Represent validation repair as a target-bound graph node with its own
  lifecycle, attempt ledger, budget ownership, operation evidence, target
  revision history, telemetry, and durable resume identity.
- Project implementation completion, active validation repair, and validation
  freshness independently so later repair work does not rewrite historical
  implementation state.

### Fixed

- Keep completed source and test implementation nodes monotonic when a failed
  validation gate selects the same repository target for repair.
- Preserve the implementation barrier and completed-change projection while a
  repair runs, stale only prior validation evidence after a repair mutation,
  and rerun validation against the repaired repository fingerprint.
- Reject contradictory completed-evidence states atomically with
  `OrchestrationStateInvariantFailure / completed_implementation_node_reopened
  / validation_repair` before persistence.
- Resume an active validation-repair node after checkpoint replay without
  replaying implementation or charging implementation-repair allocation.

## 1.4.42 - 2026-08-08

### Fixed

- Express legacy already-applied implementation satisfaction as one minimal
  boolean predicate so the release candidate passes the pinned Rust 1.94
  strict Clippy gate without changing lifecycle behavior.

## 1.4.41 - 2026-08-08

### Changed

- Separate repository-operation verification, implementation-barrier proof,
  validation-gate results, review, completion, and publication evidence into
  explicit lifecycle proof classes.
- Evaluate lifecycle invariants only in the phases where their required
  evidence can legally exist, with startup validation for invariant
  dependencies and a deterministic next-phase resolver.
- Persist one resumability decision containing the reason, next unresolved
  node, and repository fingerprint across terminal projections and callbacks.
- Emit structured invariant, future-evidence suppression, implementation
  barrier, and next-implementation-node telemetry.

### Fixed

- Stop requiring automated validation immediately after an individual
  repository operation is verified while other implementation targets remain.
- Advance multi-target, mutation-fallback, and already-applied executions to
  the next unresolved implementation node without replaying completed work.
- Require current fingerprint-bound validation only for review, completion,
  and publication decisions, and stale prior validation after later repairs.
- Preserve the exact orchestration-state invariant category, specific failure
  code, actual phase, and resumability in runtime and terminal reporting.

## 1.4.40 - 2026-08-08

### Changed

- Reduce every verified repository operation through one authoritative,
  atomic graph transition before selecting another orchestration decision.
- Persist mutation lifecycle from proposal and validation through unverified
  application and deterministic verification, with replay-safe defaults for
  older checkpoints.
- Resolve mutation fallback and validation repair through independent,
  owner-scoped budgets and retain separate planning, review, and artifact
  repair namespaces.
- Emit contract-validated repository reduction, implementation barrier,
  repair-session, cycle reconciliation, and invariant telemetry.

### Fixed

- Complete active nodes and final attempts after verified modifications,
  creations, deletions, moves, renames, and already-applied operations instead
  of leaving successful work Ready, Running, or Superseded.
- Prevent cycle recovery and partial-review dependency overrides from starting
  validation while required source or test mutations remain incomplete.
- Keep recovered failure status separate from execution-node status and
  preserve completed implementation nodes during validation repair.
- Classify repair-accounting and successful-mutation convergence defects with
  typed, resumable orchestration failures instead of initialization or generic
  infrastructure failures.

## 1.4.39 - 2026-08-08

### Changed

- Represent already-satisfied repository operations as typed, immutable
  evidence and converge them through the same execution graph as applied
  mutations.
- Derive orchestration decisions, externally reported phases, retry identity,
  and terminal selection from canonical graph, repository, validation, and
  publication state.
- Track lease renewal independently from semantic progress and bound repeated
  deterministic orchestration cycles with typed cancellation ownership.

### Fixed

- Advance downstream work after an operation is already applied instead of
  repeatedly probing or dispatching the same mutation decision.
- Reconcile stale active-node pointers without changing graph revision and
  preserve useful partial diffs when later validation or infrastructure work
  cannot complete.
- Keep semantic decision identity stable across graph-revision-only changes,
  deduplicate repeated decisions, and stop no-progress cycles after two
  identical observations.
- Preserve validation-repair intent, failure identity, and current repository
  evidence when an already-applied repair proceeds directly to validation.
- Update the pinned Node runtime image to 24.18.1, which contains upstream
  fixes for the newly disclosed high-severity Node vulnerabilities.

## 1.4.38 - 2026-08-05

### Changed

- Derive validation-repair capacity from structured failure assertions,
  implicated targets, gate criticality, target size, and remaining signed
  mission capacity.
- Persist bounded repair-call, repository-write, context-rebuild, reallocation,
  and attempt-identity evidence so recovery and telemetry remain deterministic.
- Represent phase-persistence degradation as a typed, durable condition while
  preserving the canonical worker-domain outcome.

### Fixed

- Prevent repair retries or reallocations from exceeding target, call, cost,
  repository-write, context-rebuild, or mission limits.
- Preserve successful and partial-reviewable terminal outcomes when a late
  phase-transition write fails, reporting degraded health instead of a generic
  infrastructure or initialization failure.
- Bind validation-repair attempts to exact semantic model calls, revisions,
  repository fingerprints, assertions, targets, and validation reruns.
- Require versioned phase-transition payloads and the canonical
  `review_incomplete_diff` decision for repair-to-review transitions.

## 1.4.37 - 2026-08-05

### Changed

- Persist one canonical worker-domain terminal result before callback delivery,
  including typed completion, remaining-work, publication, health, and finality
  evidence with a deterministic result identity.
- Deliver terminal acknowledgements through a durable outbox with deterministic
  idempotency, bounded retry, exact-envelope replay, and restart recovery that
  never reruns an already-finalized mission.
- Separate callback transport health from the mission outcome and emit stable
  lifecycle telemetry for acknowledgement, retry, missing-callback, and
  projection-repair states.

### Fixed

- Prevent callback timeouts, workflow conclusions, runner disappearance, and
  stale reconciliation from replacing a finalized healthy or reviewable result.
- Preserve externally pending review as a healthy terminal outcome and use typed
  evidence precedence when legacy completion fields disagree.
- Validate callback identity, terminal revision, authority, compatibility status,
  and process exit evidence before accepting an acknowledgement.
- Recover the exact persisted callback after worker restart while suppressing
  stale terminal writes and duplicate mission execution.

## 1.4.36 - 2026-08-04

### Changed

- Separate implementation intent from validation-repair intent and require
  assertion-bound evidence before a repair can satisfy a failing validation.
- Persist typed repair attempts, no-change results, target progression,
  independent target state, and terminal repair decisions for deterministic
  recovery.
- Emit structured repair lifecycle telemetry and include unresolved repair
  evidence in draft partial-result summaries.

### Fixed

- Keep failed validation authoritative until a passing rerun instead of
  treating an earlier applied implementation as proof of a later repair.
- Prevent identical or no-change repair output from counting as a successful
  repository write or prematurely ending repair target progression.
- Route exhausted repair with a useful diff through incomplete review and
  healthy draft partial publication rather than initialization failure.
- Preserve the typed hosted lifecycle contract when repair orchestration falls
  back after an unresolved validation failure.

## 1.4.35 - 2026-08-04

### Changed

- Enforce mutation fallback strategies as executable, typed tool policies with
  an exact provider tool surface and tool choice for each target lifecycle.
- Select bounded patching or whole-file replacement from generic repository
  evidence, target size, operation kind, and prior typed application failures.
- Persist replay-safe mutation allowances, repair attempts, rejected responses,
  and verification evidence so recovery preserves the same policy and budgets.
- Explicitly pin patched transitive packages used by the container's npm
  runtime.

### Fixed

- Reject provider responses that violate the selected mutation policy before
  they can affect the repository, including mixed, missing, or disallowed tool
  calls and fallback escalation without recorded typed evidence.
- Keep mutation preparation, application, repair accounting, target
  verification, and audit events consistent across modifications, creations,
  deletions, renames, and moves without ticket-specific handling.
- Preserve healthy blocked, partial-reviewable, cancellation, and terminal
  outcomes when mutation work cannot safely continue.
- Resolve fixable high-severity vulnerabilities in the container's bundled
  `brace-expansion` and `ip-address` packages.

## 1.4.34 - 2026-08-04

### Changed

- Resolve every hosted terminal state through one canonical record containing
  mission outcome, process health, domain status, publication evidence,
  completion evidence, resumability, finality, and a deterministic result ID.
- Separate domain outcomes from worker health so healthy partial, externally
  pending, resumable blocked, and expected cancellation results exit normally.
- Reconcile workflow conclusions as infrastructure metadata and anomalies;
  finalized worker-domain results remain authoritative unless an explicit
  administrative override is applied.
- Project terminal API, UI, telemetry, and compatibility fields from the same
  canonical result and include its ID, revision, and authority in completion
  callbacks for optimistic backend enforcement.

### Fixed

- Prevent a useful published draft or externally pending result from becoming
  a generic process failure merely because work remains or a later workflow
  conclusion reports failure.
- Normalize ambiguous or contradictory completion evaluations using stronger
  deterministic graph, validation, remaining-evidence, and publication facts.
- Preserve branch, commit, pull-request, draft, and publication timestamps
  through infrastructure reconciliation and post-publication failures.
- Persist the canonical terminal result before resolving the process exit and
  keep noncritical terminal-callback failures from reversing healthy domain
  outcomes.

## 1.4.33 - 2026-08-03

### Changed

- Model every planned repository mutation with an explicit typed operation for
  modification, creation, deletion, rename, or move, and reject missing or
  ambiguous operation contracts during planning.
- Prepare target context from a deterministic operation-aware state probe so
  absent create targets and already-applied deletions or relocations are valid
  states rather than generic inspection failures.
- Bind provider mutation tools to the accepted operation and persist
  fingerprint-bound creation intent and created-target evidence for recovery.
- Emit structured target-probe, creation, conflict, and verification telemetry
  with stable operation-aware fields.

### Fixed

- Allow new files to proceed from an absent path through atomic creation,
  deterministic verification, validation, review, and publication without
  attempting to read the nonexistent target as an existing file.
- Prevent create, rename, and move operations from overwriting destinations
  that appear concurrently, including an OS-level no-clobber rename boundary.
- Reconcile matching create and relocation results as `AlreadyApplied` only
  when persisted intent evidence proves the expected content.
- Preserve previously applied graph nodes and reviewable repository changes
  when a later target conflicts, routing the incomplete diff to draft review
  instead of reporting orchestration initialization failure.

## 1.4.32 - 2026-08-03

### Changed

- Parse ANSI-decorated structured validation failures into typed assertion
  evidence containing the test file, suite path, test name, source location,
  assertion kind, expected and received values, implicated paths, and bounded
  diagnostic context.
- Rank validation-repair targets from generic repository evidence: assertion
  specificity, direct test imports, source-versus-test role, value occurrence,
  and normalized semantic overlap. Selection does not depend on ticket names,
  component roles, framework concepts, or specific state values.
- Build repair requests only after refreshing bounded current-fingerprint
  evidence for the selected target, failing test, and implicated changed files.
- Expose typed validation-repair actions and structured parsing, evidence,
  ranking, context-validation, transition-comparison, and incomplete-review
  telemetry.

### Fixed

- Prevent recognized validation failures from silently producing empty failing
  test and implicated-path collections; incomplete primary parsing now emits a
  bounded diagnostic event and uses a conservative structured fallback.
- Prevent validation repair from invoking a model without the selected target's
  current content, content hash, repository fingerprint, diff context, failure
  evidence, and accepted implementation intent.
- Preserve applied mutation status when a focused gate fails, and allow an
  unresolved or no-mutation validation repair to enter the explicit incomplete
  diff-review path without an illegal lifecycle transition.
- Keep incomplete validation review draft-only and partial-reviewable while
  preserving failed and pending gate evidence for recovery and publication.

## 1.4.31 - 2026-08-03

### Changed

- Build compact, deterministic completion-evidence packets from accepted
  changes, verified graph targets, changed paths, relevant validation gates,
  diff-review findings, unresolved failures, and external-review requirements.
- Use a bounded 3,072-token, low-reasoning completion profile and skip the
  provider call when deterministic repository evidence already proves the
  terminal result.
- Publish one canonical terminal result containing the domain outcome, process
  health, reason code, publication details, completion evaluation, and
  remaining work; compatibility events derive from that result.
- Expose discovery, planning, initial mutation, target repair, validation
  diagnosis, validation repair, diff-review, and completion-call accounting in
  terminal telemetry.

### Fixed

- Preserve healthy complete, complete-pending-review, partial-reviewable, and
  blocked outcomes as successful worker exits instead of allowing a later
  compatibility result to report generic uncertainty or process failure.
- Treat selection, cycling, persistence, restoration, fallback, regression,
  and build behavior as automated verification while leaving genuine product,
  design, accessibility, visual, and deployment decisions for external review.
- Prevent optional model interpretation from erasing or downgrading
  deterministic criterion-to-diff evidence.
- Reject completion nodes whose configured cost budget cannot fund one compact
  completion action, while keeping rejected pre-provider admission visible
  without consuming a provider call.
- Keep pull-request draft state independent from process success so completed
  implementation awaiting product or design review remains healthy and draft.

## 1.4.30 - 2026-08-03

### Changed

- Add an explicit incomplete-diff review path that preserves applied work,
  evaluates partial completion, and authorizes only draft publication when
  required validation remains failed or pending.
- Persist structured validation assertion evidence, bounded implicated repair
  targets, typed source-versus-test diagnoses, and typed no-mutation repair
  results for deterministic reconciliation and recovery.
- Separate validation-repair budgets and model-call accounting from completed
  mutation nodes, and emit lifecycle telemetry for parsing, diagnosis, target
  selection, incomplete review, partial evaluation, and draft publication.

### Fixed

- Keep successfully applied source and test mutation nodes applied after a
  focused code-validation failure instead of returning completed work to the
  mutation queue.
- Route a no-mutation validation repair with a non-empty safe diff through
  deterministic review and a partial-reviewable draft rather than reporting an
  orchestration initialization failure.
- Preserve failed and pending required gates, external-review requirements, and
  typed draft-only dependency overrides in recovery and pull-request output.
- Enforce `replace_file` as the only available and accepted mutation tool after
  a replacement fallback is selected, and resume partial runs from validation
  repair without repeating discovery, planning, or applied mutations.

## 1.4.29 - 2026-08-03

### Changed

- Split the hosted runtime and execution graph into bounded modules with
  explicit contracts for orchestration, lifecycle, provider interaction,
  recovery, publication, telemetry, transitions, validation, and persistence.
- Introduce typed sub-effect ports for repository, journal, control-plane, and
  publication operations so orchestration depends on narrow capabilities and
  tests can exercise failure behavior deterministically.
- Replace unstructured cross-module failures with bounded subsystem errors and
  an exhaustive top-level execution-failure taxonomy that carries structured
  retryability, terminal-outcome, and telemetry decisions.
- Add a secret-scanned repository packaging helper for producing a reviewable
  tracked-source archive without local credentials or untracked files.

### Fixed

- Preserve error sources and human-readable context while ensuring sensitive
  authentication values cannot appear in formatted errors or source chains.
- Map cancellation and lease loss explicitly so cancellation cannot become an
  infrastructure failure and a stale lease cannot authorize terminal writes.
- Replace string-based failure classification with compiler-checked mappings
  for terminal outcomes and telemetry codes, including retryable control-plane
  and provider-budget failures.
- Make the incremental stdout/stderr activity regression test independent of a
  machine-specific inactivity deadline while retaining its activity assertions.

## 1.4.28 - 2026-08-02

### Changed

- Split mutation execution into explicit context preparation, target mutation,
  deterministic target verification, and typed repair actions backed by
  append-only graph events and a strongly typed repository fingerprint.
- Build each mutation request from current-fingerprint target content,
  accepted intent and criteria, relevant impact-map areas, related-test
  excerpts, and preservation constraints instead of rediscovering the
  repository.
- Restrict target mutation calls to one exact path and the `apply_patch` and
  `replace_file` tools, with a 4,096-token medium-reasoning profile and no
  parallel tool calls.

### Fixed

- Reuse current target evidence without another model or repository-tool call,
  and emit cache-hit telemetry with the evidence identity, content hash, and
  repository fingerprint.
- Verify successful writes deterministically from target hashes, repository
  fingerprints, and the exact changed path before marking a mutation node
  applied; treat already-applied targets as successful no-ops.
- Reject free-form or no-change mutation responses as `MutationNotProduced`,
  allow at most one repair call, and prevent a localized target from spending
  repeated calls on repository exploration.
- Keep one graph attempt active across context preparation, mutation, and
  verification while preventing later targets from becoming eligible before
  the active target terminates.
- Report action-aware no-progress diagnostics including the active target,
  calls, read paths, cache-eligible duplicates, and mutation tools offered and
  invoked.
- Observe a repository command's completed process state before applying its
  inactivity deadline so a short-lived command cannot be misclassified as idle
  when a slower runner crosses the polling boundary.

## 1.4.27 - 2026-08-02

### Changed

- Give each validation gate a gate-specific execution, inactivity, startup,
  scheduling, and retry policy instead of reusing the graph node deadline as
  the process timeout.
- Build the validation graph deterministically from accepted targets, placing
  dependency bootstrap and focused changed-test gates before broad lint,
  typecheck, suite, build, and browser validation.
- Persist dependency-bootstrap and validation-process evidence, including
  output activity, elapsed time, configured limits, retry count, and precise
  pending, running, code-failure, infrastructure-failure, and timeout states.

### Fixed

- Keep stdout and stderr activity alive independently, enforce a hard absolute
  timeout, and allow one model-free retry for transient validation
  infrastructure failures when the remaining mission budget can fund it.
- Publish useful applied changes as a clearly incomplete draft when validation
  cannot finish because of worker infrastructure, without claiming a test
  assertion failure or discarding authoritative partial-reviewable state.
- Resume timed-out partial executions from validation while preserving applied
  mutation nodes and preventing duplicate source changes.
- Split target inspection from mutation so stale or missing evidence exposes
  only repository read/search tools before a verified mutation action.

## 1.4.26 - 2026-08-02

### Changed

- Split planning into explicit plan construction, plan repair, and concrete
  evidence-gap actions selected from the accepted impact map and persisted
  repository evidence.
- Give plan construction and repair bounded 4,096-token profiles that expose
  and force only `record_implementation_plan`; repository reads are available
  only to an explicit evidence-gap action.
- Build planning context from current-fingerprint discovery excerpts, related
  tests, architecture findings, acceptance criteria, and validation commands
  derived from `package.json`.

### Fixed

- Fund one plan-construction call plus one compact plan-repair call within the
  provisional planning node, and make the repair attempt reachable through a
  typed recoverable planning failure.
- Reuse unchanged single and batch file evidence without rereading repository
  content or allowing duplicate reads to become the planning node's last
  successful action.
- Construct a conservative normally validated implementation plan from the
  accepted impact map when the bounded model calls cannot persist a valid
  plan, then continue through authoritative complexity classification and the
  first ready mutation node.
- Record successful impact-map normalization as non-blocking metadata with no
  artifact failure layer.

## 1.4.25 - 2026-08-02

### Changed

- Split discovery into explicit repository inspection, impact-map finalization,
  and impact-map repair actions selected from persisted evidence and artifact
  state.
- Give each discovery action a bounded provider profile: inspection exposes
  only repository-reading tools, while finalization and repair expose and force
  only `record_impact_map` with a compact output allowance.
- Estimate admission cost from the exact action request and emit the complete
  consumed, reserved, estimated, projected, and limiting cost calculation.

### Fixed

- Admit the third discovery call when the compact finalization request fits the
  remaining node budget instead of reserving a generic high-output request.
- Build a validated conservative impact map from persisted files, searches,
  related tests, acceptance criteria, and architecture findings when even the
  compact finalization request cannot fit.
- Treat localized-discovery policy redirection as an action transition rather
  than a failed repository operation, and prevent duplicate orchestration
  decision application without an intervening graph event or action result.
- Reject incoherent node configurations whose cost budget cannot reasonably
  fund their configured model-call allowance.

## 1.4.24 - 2026-08-02

### Changed

- Track reserved and consumed model calls separately and provision bounded
  discovery and planning bootstrap allowances before authoritative planning.
- Preserve structured healthy blocked outcomes while recording later workflow
  conclusions as infrastructure metadata.

### Fixed

- Admit a call when consumed and reserved usage plus the request exactly equals
  the node call limit, with atomic reservation and reconciliation.
- Keep discovery active until an impact map, deterministic fallback, concrete
  repository blocker, or genuinely exhausted budget is recorded.

## 1.4.23 - 2026-08-01

### Changed

- Separate unfinished orchestration nodes, remaining mutation targets, applied
  mutation targets, and completed validation nodes into strongly typed graph
  projections.
- Use a bounded provisional discovery/planning budget, then classify mission
  complexity authoritatively from the accepted plan and rebuild downstream
  node budgets without resetting consumed calls, cost, or duration.

### Fixed

- Stop treating discovery and planning notebook entries as repository mutation
  targets during lifecycle invariant validation.
- Restrict the applied-target exclusion invariant to source and test mutation
  nodes in applied or completed state, with node-specific invariant diagnostics.
- Keep graph-creation events and compatibility `last_successful_action` values
  from fabricating applied repository targets.
- Normalize legacy discovery/planning-only checkpoints to provisional
  complexity and dispatch the first discovery model request only after the
  fresh graph checkpoint is persisted.

## 1.4.22 - 2026-08-01

### Changed

- Resolve every hosted startup into an explicit fresh-run, graph-resume, or
  recovery-publication mode from compatible persisted state and the checked-out
  repository diff.
- Emit startup and recovery-publication decisions with notebook, graph, branch,
  and selected-next-action evidence for operational diagnosis.

### Fixed

- Start discovery normally on a clean fresh checkout instead of treating the
  manifest branch name alone as evidence of an interrupted publication.
- Resume the next graph node when a compatible execution graph is persisted,
  while reserving recovery publication for an explicit recoverable failure or
  interrupted publication with repository changes.
- Treat recovery publication with no remaining diff as a successful no-op and
  preserve startup and graph-initialization errors under their real failure
  categories instead of misreporting an AI gateway failure before any provider
  request was made.

## 1.4.21 - 2026-08-01

### Changed

- Make a serializable execution graph and its domain-event reducer the
  authoritative lifecycle state for hosted discovery, planning, mutation,
  validation, diff review, completion, and publication.
- Classify missions as tiny, small, medium, or large with deterministic
  per-node and mission-wide model-call, repair, cost, and duration budgets.
- Project graph state back into legacy worker notebooks for compatible resume,
  telemetry, and API behavior without allowing legacy fields to advance work.

### Fixed

- Reconcile hosted decisions through a pure deterministic orchestrator so
  validation, completion, publication, cancellation, and failure routes cannot
  bypass graph dependencies or reuse stale repository evidence.
- Preserve partial work and publish only authorized, validated draft-recovery
  pull requests, then terminate them as successful partial outcomes without
  re-entering the normal diff-review route.
- Bind validation evidence to repository, dependency-lock, command, and
  environment fingerprints and invalidate finalization after remote branch
  reconciliation.
- Add deterministic replay coverage for attempts 17 through 20 and ten mission
  benchmarks, including collective acceptance coverage and multi-target
  duplicate-write recovery.

## 1.4.20 - 2026-08-01

### Changed

- Centralize hosted lifecycle advancement around authoritative target status,
  unresolved mutation failures, changed paths, and required validation gates.
- Preserve deterministic target order after each successful mutation and
  continue through every remaining planned target while call budget remains.

### Fixed

- Reconcile failed mutations as superseded when the target is already applied,
  a later successful mutation satisfies it, or the final diff contains it.
- Return `target_already_applied` for duplicate mutations without entering
  repair or recording a new unresolved failure.
- Add the legal recovery routes from repair to implementation or validation,
  and require validation followed by diff review before completion evaluation.
- Publish passing, useful partial implementations as draft pull requests when
  budget expires with explicit remaining targets.

## 1.4.19 - 2026-08-01

### Changed

- Represent implementation-plan acceptance-criterion references canonically as
  stable `ac-N` IDs while retaining legacy text input for notebook migration.
- Evaluate required criterion coverage across the complete plan and require
  each independently editable change to reference only its relevant criteria.

### Fixed

- Accept plans whose changes collectively cover every required criterion
  without requiring every change to duplicate every criterion.
- Deterministically attach missing criterion coverage to the uniquely most
  relevant existing change using impact-map paths and semantic evidence, then
  revalidate locally without consuming another provider call.
- Replace the original plan candidate with its repaired form before validation,
  persistence, telemetry, and transition into implementation.

## 1.4.18 - 2026-08-01

### Changed

- Track hosted implementation preparation, mutation, repair, and validation
  readiness as persisted substates with productive, neutral, recoverable,
  blocking, and duplicate tool outcomes.
- Drive multi-file work target by target with compact authoritative context,
  bounded preparation, one guided first-write recovery turn, and a shared
  implementation-and-repair budget.
- Cap the five-target hosted fixture at 20 model calls, 10 implementation and
  repair calls, ten minutes, and an estimated EUR 2 while preserving review and
  completion capacity.

### Fixed

- Preserve successful batch-read results, prevalidate every requested path,
  retry failed paths individually, and keep recoverable read failures from
  consuming healthy implementation progress.
- Forbid repository validation when every required target remains planned and
  the source tree is unchanged; return a structured resumable blocked result
  without running tests or replacing terminal telemetry.
- Fingerprint repository identity, HEAD, tracked edits, untracked contents, and
  dependency locks so one-byte changes invalidate tree-bound validation while
  identical trees reuse required-gate evidence exactly once.
- Preserve valid impact-map evidence and planning fragments, prevent
  informational progress reports from faking writes, and keep mutation
  authorization scoped to the current planned target.
- Reconcile committed and dirty target changes together on resumed branches,
  retain useful partial work, and admit matching restored implementation state
  to validation without losing previously applied targets.
- Bound AI requests and transport or registration retries by the execution
  deadline, conservatively account missing provider usage, and preserve
  accurate model-call, cost, token, and tool telemetry through publication.

## 1.4.17 - 2026-08-01

### Changed

- Drive hosted execution through a canonical, validated lifecycle from
  implementation to worker-owned validation, deterministic diff review,
  completion evaluation, and publication.
- Derive remaining work from authoritative per-target state and persist
  source-tree-bound validation evidence, required-gate status, and cancellation
  provenance in the resumable worker notebook.
- Size model-call budgets by ticket complexity, with separate implementation
  and repair ceilings, four-call zero-progress detection, and phase-specific
  compact model context.

### Fixed

- Transition immediately out of implementation when every planned target is
  applied, without waiting for `repository_snapshot`, a model declaration, or
  budget exhaustion.
- Deduplicate focused tests, test suites, builds, and other required gates for
  an unchanged source tree and dependency lock; supersede their evidence only
  after a relevant mutation.
- Bound final validation, focused commands, repair rounds, estimated model
  cost, and wall-clock duration so a healthy implementation cannot enter a
  costly validation loop.
- Preserve useful work, validation evidence, the branch, and an exact resume
  phase on cancellation, partial completion, or a guardrail stop, while keeping
  handled domain outcomes successful at the GitHub Actions process layer.
- Prevent illegal lifecycle transitions and require current required-gate
  evidence before deterministic diff review.

## 1.4.16 - 2026-07-31

### Changed

- Represent hosted implementation-plan targets as structured per-file records,
  with optional logical parent IDs and independently persisted target status.
- Normalize legacy semicolon-separated plan and notebook targets before
  implementation, and expose deterministic `repair_implementation_plan`
  evidence without consuming a model call.
- Emit five-call implementation progress windows with successful-write,
  changed-path, and repeated-failure accounting.
- Include planned-versus-changed path evidence and explicit completed,
  incomplete, root-cause, and resume sections in partial pull requests.

### Fixed

- Authorize concrete mutations by membership in the planned target set instead
  of comparing against a compound serialized target.
- Classify authorization, plan metadata, repository-policy, patch, and content
  failures separately; do not count preflight rejection as an executed write.
- Halt non-retryable mutation strategies immediately and cap genuine content
  repair at four failed writes per target.
- Prevent passing tests from satisfying criteria whose required planned paths
  are unchanged, while preserving successful resumable partial publication.
- Preserve legacy implementation notebooks, including applied or verified
  deletion targets, without repeating discovery or planning.

## 1.4.15 - 2026-07-31

### Changed

- Version and validate the `rustgrid.impact_map.v2` contract across the worker,
  RustGrid ingestion, generated projections, and AgentOps rendering.
- Preserve normalized impact-map evidence and compact deterministic repair
  state across hosted continuation attempts.

### Fixed

- Continue directly to planning when deterministic impact-map recovery is
  sufficient, while rejecting malformed or schema-drifted artifacts before
  persistence.

## 1.4.14 - 2026-07-31

### Changed

- Track planned source changes with stable change IDs and keep ordered write
  attempts as diagnostic history separate from intended-change state.
- Reconcile failed edits against later target writes, the final repository
  diff, implementation declarations, and authoritative validation before
  completion evaluation.
- Add bounded range, unique-symbol, unified-diff, and small-file rewrite tools
  that report before/after hashes, changed ranges, and concise diff summaries.
- Include passed test and build commands in satisfied code-criterion evidence.

### Fixed

- Prevent ambiguous or absent intermediate replacements from making completed,
  changed, and validated work appear incomplete.
- Prevent earlier successful writes and successful no-op writes from
  incorrectly superseding later failures.
- Stop repeated ambiguous replacement loops after one bounded retry and direct
  repair toward deterministic editing strategies.
- Treat published complete, external-review-pending, partial, and blocked
  mission outcomes as healthy GitHub Actions process results while preserving
  nonzero exits for invalid terminal results and publication failures.
- Keep review-pending pull requests normally titled and reserve draft
  `[INCOMPLETE]` presentation for work that needs implementation continuation.

## 1.4.13 - 2026-07-30

### Changed

- Separate mission outcome, implementation completeness, verification
  readiness, evaluator source, and worker process health in hosted completion
  results.
- Classify manual, accessibility, visual, product, and deployment checks as
  pending external review instead of unfinished source implementation.
- Apply project verification policy when deciding whether missing browser E2E
  coverage blocks a theme implementation.
- Reserve more final review and completion-evaluation capacity for 60-call
  missions, retry invalid evaluator results, and reallocate unused
  implementation capacity to finalization.
- Emit cache-observability telemetry that distinguishes cold starts, stable
  prefix changes, tool-order changes, and provider-reported zero cache reads.

### Fixed

- Prevent fully implemented work awaiting human review from being reported as
  an incomplete implementation that must be continued.
- Keep partial-result and resumable semantics limited to missions with actual
  remaining implementation or automated-verification work.
- Reconcile evaluator output with authoritative declarations, changed paths,
  tool failures, acceptance criteria, and validation evidence before reporting
  completion.

## 1.4.12 - 2026-07-30

### Changed

- Allocate a signed 60-call hosted mission as 8 discovery calls, 4 planning
  calls, 45 implementation and repair calls, 2 diff-review calls, and 1
  completion-evaluation call.
- Cap discovery and planning as the hosted budget grows so additional capacity
  funds implementation and repair instead of repeated exploration.
- Keep first-write guardrails anchored to calls 17 and 22 for larger missions,
  matching the local worker's bias toward producing and validating a concrete
  change early.
- Compact raw hosted conversation history to the latest three turn windows
  after notebook checkpointing, while preserving the durable notebook and
  existing diff as the authoritative continuation state.
- Accept internally consistent backend-signed hosted budgets up to 100 calls
  while continuing to enforce the exact signed mission limit.

### Fixed

- Prevent the old phase proportions and raw-history growth from exhausting a
  larger hosted budget before the implementation is complete.
- Add 70% and 90% budget guidance that prioritizes remaining acceptance
  criteria and the smallest complete validated result instead of starting new
  broad exploration.

## 1.4.11 - 2026-07-30

### Changed

- Detect resumable hosted work from the signed base SHA, deterministic branch,
  explicit incomplete draft pull request, and preserved diff before starting a
  later GitHub Actions attempt.
- Restore the draft pull request's remaining-work list and acceptance criteria
  into the worker notebook, preserving an authoritative notebook when one is
  available.
- Resume partial work from planning or the notebook's later phase instead of
  restarting repository discovery.
- Emit `worker.partial_run_detected` with the pull request, changed paths,
  remaining work, and actual resume phase.

### Fixed

- Prevent later hosted attempts from discarding or duplicating valid work when
  notebook metadata is unavailable or stale.
- Refuse to adopt arbitrary draft pull requests, first-attempt branches, or
  branches without changes relative to the signed mission base.

## 1.4.10 - 2026-07-30

### Changed

- Validate the hosted startup request, function-tool schemas, metadata, and
  model-facing options before repository work, then revalidate each exact agent
  and completion-evaluator request immediately before dispatch.
- Validate strict structured-output schemas whenever a request supplies a
  `text.format` configuration.
- Preserve bounded provider diagnostics, request identifiers, adapter and
  payload-schema versions, provider attempts, explicit gateway status, and
  reservation accounting through worker telemetry and terminal results.

### Fixed

- Encode `metadata.model_call_budget` as a string, as required by the provider,
  instead of sending the integer value that caused upstream HTTP 400
  `invalid_type` rejections.
- Derive provider-dispatch failures from authoritative provider evidence
  instead of reusing stale registration-conflict or dispatch-uncertain
  diagnostics.
- Restore phase capacity only when RustGrid explicitly proves that an invalid
  provider request consumed no semantic model call and incurred zero actual
  cost.
- Preserve actionable validation codes and exact paths, including
  `ai_tool_schema_invalid`, `ai_response_schema_invalid`, and request-envelope
  failures when their corresponding request shapes are validated, and retain
  safe provider errors up to the backend contract bounds.

## 1.4.9 - 2026-07-30

### Changed

- Separate the stable semantic AI-call identity from worker-session transport
  attempts, and retry proven pre-dispatch registration failures up to three
  times with bounded jitter without reinitializing the notebook or phase.

### Fixed

- Keep pre-dispatch registration retries outside model-call accounting and
  report precise retry/exhaustion telemetry without inferring safety from
  ambiguous legacy gateway failures.

## 1.4.8 - 2026-07-30

### Changed

- Scope hosted AI registration idempotency to execution ID, execution attempt,
  worker session, and semantic call index so a later attempt cannot replay a
  failed request from an earlier session.

### Fixed

- Restore the worker's phase ledger when RustGrid confirms an AI request failed
  before provider dispatch without consuming call budget, retry only explicitly
  retryable registration failures, and preserve the notebook and active phase.
- Report RustGrid gateway status, upstream provider status, failure stage,
  provider contact, budget consumption, and reservation reconciliation as
  separate safe diagnostics. Legacy `409 ai_provider_request_failed` replays
  are surfaced as `ai_request_idempotency_conflict`.

## 1.4.7 - 2026-07-29

### Changed

- Accept the canonical hosted `model_call_budget` contract together with
  requested, resolved, received, source, and clamp audit fields. Manifest v4
  fails with `execution_budget_mismatch` before the first model request when
  any value differs, while explicit legacy v3 custom budgets remain supported.
- Add a one-call `artifact_repair` phase that can only invoke
  `record_impact_map` and reuses the existing discovery notebook instead of
  repeating repository reads or searches.

### Fixed

- Recover a valid impact map from stored tool arguments, assistant JSON, or
  preserved notebook discovery progress when the primary tool invocation
  fails, and separate semantic production from metadata persistence.
- Treat phase-transition, notebook, and tool-event persistence failures as
  recoverable bookkeeping failures. Retry them idempotently without consuming
  another discovery call, preserve precise artifact diagnostics, and continue
  to planning whenever the impact map remains valid in memory or checkpoint
  state.

## 1.4.6 - 2026-07-29

### Changed

- Enforce hosted model-call budgets through explicit discovery, planning,
  implementation/repair, diff-review, completion-evaluation, validation, and
  publication phases. A signed 40-call mission receives the hard
  `8/4/20/4/4` allocation, while custom budgets use proportional allocation
  and retain at least half of their calls for implementation and repair.
- Require a machine-readable implementation plan between discovery and source
  mutation, and preserve a versioned worker notebook in durable execution
  events for context compaction and continuation.
- Group repository search results by file, reject duplicate and repeated search
  loops, restrict post-discovery inspection to mapped paths, and page complete
  diff review before an implementation declaration can be accepted.
- Require hosted coding missions to provide at least 10 model calls so every
  mandatory phase has viable capacity.

### Fixed

- Prevent discovery and planning from borrowing reserved implementation calls,
  prevent a final model message from bypassing missing phase artifacts, and
  stop zero-write runs at the implementation progress deadline with a precise
  structured blocker.
- Preserve specific AI gateway error codes, active phase, budget consumption,
  tool usage, last successful action, recoverability, and safe underlying
  request diagnostics instead of collapsing every failure into a generic
  `hosted_agent_execution_failed` result.

## 1.4.5 - 2026-07-29

### Changed

- Treat the 25 percent hosted discovery allocation as an advisory telemetry
  target instead of stopping execution when it is reached.
- Retain the complete hosted model turn history until the signed input ceiling
  requires trimming the oldest turns.
- Report discovery and planning consumption against targets, including calls
  consumed beyond each target.

### Fixed

- Allow hosted discovery to continue past the former five-call default until
  the required implementation impact map is complete, while preserving the
  signed overall mission budget and independent completion-review reserve.

## 1.4.4 - 2026-07-29

### Changed

- Attribute hosted-execution commits to the GitHub account that initiated the
  workflow using GitHub's ID-based private commit email format.

### Fixed

- Replace the unmatched `rustgrid-agent@users.noreply.github.com` commit email
  that caused downstream deployment providers to reject agent-created commits.
- Validate the GitHub actor login and numeric account ID before repository work,
  including GitHub App bot identities, and fail closed when either value is
  missing or malformed.

## 1.4.3 - 2026-07-29

### Added

- Add a structured implementation impact map, final diff-review declaration,
  independent completion evaluator, and per-phase model-budget telemetry for
  hosted GitHub Actions executions.
- Preserve partial work in a clearly marked draft pull request and support a
  later continuation attempt on the same deterministic branch.

### Changed

- Separate implementation completeness from technical validation. A hosted
  execution succeeds only when the evaluator proves every mapped acceptance
  criterion from concrete diff evidence and every required technical gate
  passes.
- Reserve model-call capacity for completion review, batch repository
  discovery, reconcile pull-request draft state after continuation, and report
  `partial_result` instead of overloading failure for valid resumable work.

### Fixed

- Prevent passing regression tests or builds from turning a budget-exhausted,
  partial implementation into a successful execution.
- Block automatic success after an unrecovered source-changing tool failure,
  a missing impact map, a stale implementation declaration, or acceptance
  criteria without changed-path evidence.

## 1.4.2 - 2026-07-28

### Added

- Add a bounded exact-text replacement tool for hosted implementation sessions
  so targeted repository edits do not require shell mutation commands.

### Fixed

- Reject shell operators, redirects, heredocs, and command chaining in the
  direct-process focused-command tool, and report non-zero command exits as
  failed tool calls instead of successful results.
- Continue to worker-owned authoritative quality gates when the implementation
  model exhausts its call budget after producing changes, while preserving
  fail-closed behavior for empty implementations and exhausted repair sessions.

## 1.4.1 - 2026-07-28

### Fixed

- Use the shared `https://app.rustgrid.com` control-plane origin for ephemeral
  GitHub Actions execution so the OIDC exchange targets the production API
  instead of the retired `api.rustgrid.com` hostname.

## 1.4.0 - 2026-07-28

### Added

- Add ephemeral `execute --provider github-actions` and
  `report-emergency-failure` commands with GitHub OIDC exchange, mission claim,
  heartbeat, execution-token refresh, event/telemetry reporting, deterministic
  branch and pull-request recovery, validation, and idempotent completion.
- Add a bounded internal Responses function-tool adapter for the RustGrid AI
  gateway, plus the version 3 hosted execution contract and operator runbook.

### Security

- Keep OpenAI credentials server-side and execution/GitHub credentials
  in-memory, zeroize secret buffers, validate all mission endpoints and policy
  hashes, refuse inherited provider credentials, reject symlink escapes, and
  strip GitHub Actions/OIDC/provider credentials from repository subprocesses.
- Isolate every repository-controlled hosted command in a root-owned cgroup-v2
  leaf, attach the blocked child through a bounded privileged write, verify
  membership before execution, and drain all descendants before publication.
- Patch the npm runtime's embedded `brace-expansion` and `tar` packages to
  versions without their fixable container findings.

### Changed

- Upgrade all open Dependabot suggestions for Rust dependencies and
  `actions/checkout`, including the `sha2` and `base64` major-version updates.

### Fixed

- Make hosted cgroup attachment work on GitHub's Ubuntu runners, where moving a
  process from the protected parent requires privilege at the common ancestor
  even if the destination membership file is writable.

## 1.3.0 - 2026-07-23

### Changed

- Remove worker ID and API-key environment authentication. Worker identity now
  comes only from the configuration written by device login, and authentication
  comes only from the OS keychain or owner-only credential-file store.
- Separate Codex reasoning from worker-owned deterministic delivery. Prompts now
  expose focused validation and full-gate ownership, reusable dependency state
  prevents duplicate installs, and gate failures create compact repair sessions.
- Enforce multidimensional mission budgets during provider turns and tool calls,
  derive routine progress from tool activity, and distinguish agent sessions,
  inference turns, context size, and cumulative token usage in telemetry.
- Normalize and summarize worker command output before repair context ingestion
  while retaining complete raw gate evidence and source-tree fingerprints.
- Preserve ticket requirements, changed paths, bounded diffs, validation
  evidence, and budget state across constrained Codex restarts. Completion now
  requires explicit implementation readiness and current focused-validation
  evidence for code changes.

### Fixed

- Connect detailed Codex execution and token telemetry to the live streaming
  path so model-call usage reaches RustGrid instead of leaving only the legacy
  aggregate token report.
- Classify coding missions only after repository checkout, restore complete
  ticket and repository-instruction context, and keep optimization budgets
  advisory so they cannot under-equip or prematurely terminate a valid task.
- Prevent ticket assignment from freezing during Docker Sandbox preparation:
  report preparation progress immediately, make sandbox commands cancellable
  and time-bounded, and verify the Codex version embedded in the pinned template
  instead of installing a different CLI release during every run.
- Prevent duplicate active attempts for one ticket in a worker session, bind
  step idempotency to the exact request body, and retry RustGrid's explicit
  in-flight idempotency conflict without retrying permanent 409 responses.
- Enforce one local `serve`, `watch`, or `run` execution owner per worker
  identity so duplicate processes cannot steal leases or race deterministic
  sandbox names.

## 1.2.0 - 2026-07-19

### Added

- Add versioned execution, phase, turn, model-call, and tool-call telemetry
  snapshots with stable event identifiers and bounded batch delivery to the
  RustGrid telemetry API.
- Add a durable, size-limited telemetry outbox so transient delivery failures
  do not interrupt agent runs and can be retried safely.
- Normalize Codex turn usage into provider-reported token details while
  preserving the existing aggregate token-consumption report.

### Changed

- Refresh the checked-in RustGrid OpenAPI contract for telemetry ingestion and
  related API updates.

## 1.1.0 - 2026-07-19

### Added

- Add `rustgrid-agent setup`, which detects host CPU and memory, recommends a
  concurrent-job count, and derives production Docker Sandbox capacity without
  requiring operators to maintain low-level resource fields manually.
- Add a stable user-level configuration path with an environment override and
  safe import of legacy working-directory configuration and worker identity.

## 1.0.1 - 2026-07-19

### Security

- Move the release runtime to a digest-pinned Node 24.18 image based on Debian
  trixie, upgrade installed operating-system packages, and pin npm 12.0.1 with
  its patched `undici` 6.27.0 dependency.
- Preserve a complete Grype vulnerability report while blocking publication on
  every fixable High or Critical finding. Unfixed distribution findings remain
  visible for deployment review instead of making remediation impossible.

### Fixed

- Update Anchore's scanner action to its Node 24 release, removing the GitHub
  Actions Node 20 deprecation warning.
- Derive the CI Homebrew formula version from Cargo metadata instead of a
  hard-coded release number.

## 1.0.0 - 2026-07-19

Initial stable public artifact release. Production deployment remains subject
to the separate staging certification and approval process.

### Added

- Production-oriented worker supervision, recovery journals, typed outcomes, bounded execution, GitHub token brokering, queue replay, and structured lifecycle reporting.
- Open-source governance, container packaging, deployment guidance, and release certification controls.

### Security

- Production serving requires a preflighted Docker Sandbox executor, digest-pinned template, effective network policy, and aggregate capacity admission. Every concurrent run receives its own microVM.
- Sandbox identities are collision-resistant and journaled; startup removes managed orphans, active execution enforces workspace quotas, and allowlisted secrets use short-lived mode-0600 env files rather than process arguments.
- Server-provided execution policy cannot override worker-enforced Codex sandbox or approval settings.

### Fixed

- Homebrew publication downloads the generated formula from the tagged source
  repository explicitly, even though the workflow checks out the tap in a
  nested directory.
