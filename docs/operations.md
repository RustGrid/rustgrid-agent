# Operating rustgrid-agent

## Deployment

Production uses the standalone Docker Sandboxes CLI. Install `sbx` using
Docker's current instructions for a supported macOS or Ubuntu Linux host,
authenticate Codex through Docker's credential proxy, and configure
`executor.kind` as `docker_sandbox`. To accept Claude Code runs, pin
`claude_template` and `claude_version` with `rustgrid-agent setup --claude`
(`status` prints the exact command) and connect the tenant's Anthropic key in
RustGrid; Claude Code uses RustGrid's model gateway, so the worker needs no
Anthropic credential. See [Claude Code runs](claude-code.md).

Run one `serve` process per worker identity and authenticate it with
`rustgrid-agent login`. GitHub credentials are issued per active run. Use a
dedicated unprivileged OS account and a writable workspace root.

Set `max_concurrency` from measured host capacity. Each claimed run receives its
own microVM with configured CPU and memory limits. The local executor is limited
to one run and is rejected by `serve`.

Set `capacity_cpus` and `capacity_memory` to the capacity reserved for this
worker. Startup rejects configurations where concurrent sandbox allocations can
exceed either ceiling. Pin `template` by verified `@sha256:` digest; tags are
rejected by production readiness. Pin `codex_version` to an exact numeric
release. Use `sbx` 0.34.0 or newer.

Sandbox admission requires the Codex CLI already embedded in the immutable
template to match `codex_version` exactly. The worker never installs or upgrades
Codex while starting a ticket. A mismatch fails quickly with an actionable
configuration error; update the version and template digest together. Claude
Code runs follow the same rule with `claude_template` and `claude_version`; a
worker without them stops Claude runs for human intervention. Gemini CLI runs
follow it with `gemini_template` and `gemini_version`.

### Codex CLI pinned per gateway route

RustGrid can name, in a gateway Codex run's signed policy, the exact Codex CLI
that run needs (`agent.codex_version`, AGENT-108). It does so for hosted runs,
whose VMs install one Codex per route: the OpenAI key's newest models need a
newer Codex than xAI accepts, since Codex 0.180.0 sends `namespace` tools xAI
refuses. The worker then runs a Codex that reports exactly
`codex-cli <version>` and stops the run for human intervention, before the
agent starts, when none does. It looks at the policy's program on `PATH`, then
each absolute path in `RUSTGRID_CODEX_EXECUTABLES` (separated like `PATH`). A
Docker Sandbox runs only its template's Codex, so a pin other than
`executor.codex_version` is refused the same way. A policy without the field
runs its command as before, whatever is installed.

The worker container puts Codex 0.144.4 on `PATH` (`CODEX_PATH_VERSION`), the
version that runs on both routes, and the build's `CODEX_VERSION` (0.180.0)
under `/opt/codex-openai`, named in `RUSTGRID_CODEX_EXECUTABLES`. Each is the
npm registry's platform tarball checked against its sha512 integrity, pinned
in the Dockerfile; a version without a pinned integrity fails the build. With
both set to the same version only one is installed.
JavaScript workspaces always receive registry admission, including when signed
gates invoke npm indirectly.
Before Codex starts, a detected npm, pnpm, Yarn, or Bun lockfile is hydrated
without lifecycle scripts. Transient `gateway.docker.internal` DNS, proxy,
timeout, and connection failures retry the whole install up to three times;
exhaustion is classified as transient worker infrastructure instead of letting
Codex proceed with missing dependencies.

Every new or recovered Docker Sandbox receives sandbox-scoped network rules
for Playwright's current and legacy browser CDNs, download redirect targets,
the public npm registry, and Ubuntu/Debian package repositories (HTTP and
HTTPS). This applies to both Codex and Claude Code, even without a JavaScript
manifest or npm quality gate. The host's global policy is unchanged.
Repository setup or the coding agent can install the project's own Playwright
version and matching browsers inside the VM:

```sh
npm ci
npx playwright install --with-deps
npx playwright test
```

Docker's agent templates provide a writable home and passwordless sudo inside
the VM, so Playwright can populate its browser cache and install system libraries.
Custom templates must provide these capabilities too. The project's Playwright
version must support the template's OS: for example, Playwright 1.56.1 rejects
Ubuntu 26.04 before downloading anything; Playwright 1.65.0 supports it. Pin a
compatible template or update the project's Playwright version in that case.
Browser installation is on demand; admission does not download browsers for
projects that do not use them.
An organization-level deny still takes precedence over sandbox-scoped rules.

Verified matrix (2026-11-11, `sbx` 0.37.0, pinned example template, Ubuntu
26.04 aarch64, non-root `agent` user): Playwright 1.65.0 with Chromium
158.0.8127.18, Firefox 159.0 and WebKit 27.2 installs via
`npx playwright install --with-deps` and launches each browser headless.
Browsers land in the per-sandbox cache `~/.cache/ms-playwright`
(`/home/agent/.cache/ms-playwright`), which lives as long as the sandbox: a
retained sandbox reuses it and a repeated install is a no-op, while a new
sandbox downloads afresh (about 450 MiB for all three browsers plus system
packages; allow several minutes on slow links). Playwright retries a failed
download through its other allowlisted mirrors and exits non-zero with the URL
and error once all fail. If an install fails, run `sbx policy log <sandbox>` on
the worker host: a host listed under blocked requests needs reviewing before it
is allowlisted.

### Playwright Chromium for runs

When a repository's lockfile resolves `@playwright/test` or `playwright`, the
worker makes that version's Chromium available before the coding agent starts
and reports it as the `playwright_browser` step. Host-run executors install
into `<workspace_root>/.cache/ms-playwright/<version>`. A Docker Sandbox
installs into its own `~/.cache/ms-playwright`; nothing is shared between
sandboxes, so every new sandbox downloads Chromium once.

- **Reuse within a sandbox.** The worker first launches Chromium through the
  repository's own Playwright. If it launches, nothing is downloaded
  (`source: already_installed`). That is how a later attempt in a retained
  sandbox avoids a second download. A partial download does not launch and is
  installed again.
- **Install.** Otherwise the executor runs
  `node_modules/.bin/playwright install chromium`. After a successful exit the
  worker launches Chromium again. Only if that launch succeeds is the browser
  reported as installed (`source: installed`). If it fails, the step fails
  with `cause: playwright_launch_unverified`, the run continues, and the
  agent, the summary and the pull request are told that browser tests could
  not run because the installed browser could not be launched. A gate that
  needs the browser is still run, not skipped.
- **Budget.** `playwright_install_timeout_seconds` bounds the install over all
  its attempts, their pauses and the time spent reporting them: 1800 seconds
  unless set, held between 60 and 7200. It is separate from the run timeout
  and never extends the coding agent's time. The run's own deadline and
  cancellation still stop an install, including during a pause. An install
  that does not finish in its budget ends the attempt as a retryable
  infrastructure failure (`cause: playwright_install_budget_exhausted`); the
  worker does not know whether a partial download remains. It is not tried
  again within the attempt. The two launch checks are not part of the budget;
  each may take up to 120 seconds.
- **Retry.** An install that exits non-zero is tried again only when its output
  shows a failed download (a reset, refused or timed-out connection, a name
  lookup failure, an HTTP 5xx), at most three attempts in all, after pauses of
  2 and 4 seconds, and never past the budget. Any other failure, or a third
  failed download, fails the step with `transient` and the output; the run
  then continues and the agent is told browser tests cannot run.
- **Progress.** Each attempt is a step with the attempt number and the budget
  left. While an install runs, a "still installing" step follows at most once
  a minute.

- **A launch check that times out.** A timed-out command stops a Docker
  Sandbox. After a launch check times out the worker runs one command in the
  executor. If it answers, the check counts as "does not launch". If it does
  not, the attempt ends as a retryable infrastructure failure
  (`cause: playwright_launch_check_timeout`) and nothing more is run in that
  executor.

These rules are tested against a stand-in for `sbx` and a synthetic installer
only. Nothing here has been observed with a real Docker Sandbox, a real
Playwright or a real download. Not established: whether a sandbox stopped by
a timed-out install or launch check starts again, and whether the launch
check passes for a working Chromium. Validate on a disposable worker before
relying on this.

### Rust toolchains for runs

When a repository has a root `Cargo.toml`, `rust-toolchain` or
`rust-toolchain.toml`, the worker makes its Rust toolchain ready before the
coding agent starts. RustGrid cloud VMs and local Docker Sandboxes run the
same steps, whatever the quality gates are. Other repositories get no Rust
install and no extra network access.

- **Version.** The toolchain file's `channel` is installed with its `profile`,
  `components` and `targets`; rustfmt and clippy are added when the toolchain
  ships them. A full version such as `1.94.0` gives exactly that version. A
  floating channel such as `1.94` or `stable` gives its newest release at the
  time of the run. A repository that names no channel gets Rust `1.100.1`. If
  both toolchain files exist, `rust-toolchain` is used, as rustup does.
- **Install.** A missing `rustup` is installed at a version pinned in the
  worker and refused unless it matches its pinned SHA-256. It goes into the
  run user's own home (`CARGO_HOME` and `RUSTUP_HOME`, by default `~/.cargo`
  and `~/.rustup`), as do the toolchain and the crates. The worker installs no
  system packages, uses no `sudo`, and writes nothing to `/usr/local/bin` or
  any other system directory.
- **Executor image.** The executor image must provide `cc` and `pkg-config`
  (on Debian and Ubuntu, the `build-essential` and `pkg-config` packages).
  The worker checks for both first: if either is missing, the run stops
  before anything is downloaded and before the agent starts, with a reason
  that names the missing tool. Neither image is defined in this repository:
  the cloud VM image is provisioned by RustGrid's hosted-agent setup, and
  Docker Sandboxes use the configured `sandbox.template` (Docker's own, by
  default). Check that a new image or template provides both before a worker
  uses it for Rust repositories.
- **Validation.** Channels, profiles, components and targets must look like
  the ones rustup names: a channel is `stable`, `beta`, `nightly`, `X.Y` or
  `X.Y.Z`, optionally dated `-YYYY-MM-DD`, optionally followed by a host
  triple; a profile is `minimal`, `default` or `complete`; a component is
  lowercase letters, digits, `-` and `_`; a target is a target triple. No
  value may start with `-`. A toolchain file with any other value stops the
  run before any install, with the value and the reason.
- **Path.** Plain `cargo` and `rustc`, also in a login shell (`sh -l`), are
  checked to be that toolchain, and the run stops with the reason if they
  are not. The run user's Cargo `bin` directory is first on every command's
  `PATH`, after a gate's own tool directory; empty `PATH` entries are dropped.
  A login shell gets it from the profile entry the rustup installer writes.
- **Network.** A Docker Sandbox may additionally reach
  `static.rust-lang.org`, `index.crates.io` and `static.crates.io` on port 443.
  The rule covers that sandbox only and disappears with it.
- **Report.** The `rust_toolchain` step gives the installed version as
  `toolchain_version`.
- **Failure.** Each step is tried three times. If the toolchain is still not
  ready, or its file names none the worker can install (such as a local
  `path`), the run stops before the agent starts and gives the reason. If only
  `cargo fetch --locked` fails, for example on an outdated `Cargo.lock`, the
  `rust_crates` step fails, the agent is told, and the run continues.
- **Local executor.** The development-only `local` executor never installs
  `rustup` or system packages on the host. It uses the host's `rustup` for a
  pinned toolchain and otherwise tells the agent that Rust is unavailable.

The real installation can be checked on a Linux machine with `cc`,
`pkg-config` and `curl` in `/usr/bin`. The test keeps `HOME`, `CARGO_HOME`,
`RUSTUP_HOME` and `TMPDIR` inside one temporary directory, puts neither Rust,
`sudo` nor `ln` on `PATH`, and fails if `/usr/local/bin`, `/usr/bin`,
`/etc/profile.d` or the real home's Cargo directory and shell profiles
changed:

```sh
cargo test --locked --lib installs_real_toolchains -- --ignored
```

That does not cover a sandbox's network rules or a whole run. To certify a
worker, run a ticket in a small Rust repository on a cloud worker and on a
local `docker_sandbox` worker, and compare `toolchain_version` in their
`rust_toolchain` steps.

### Chromium from a digest-pinned sandbox template

Off unless configured. `playwright_templates` lists sandbox templates that,
by the operator's statement, hold the browsers of one Playwright version, and
`sandbox_guest_platform` says what the sandboxes on this host are:

```json
{
  "sandbox_guest_platform": "linux/arm64",
  "playwright_templates": [
    {
      "template": "registry.example/template@sha256:<64 hexadecimal characters>",
      "playwright_version": "1.61.1",
      "platform": "linux/arm64",
      "browsers_path": "/opt/rustgrid/ms-playwright"
    }
  ]
}
```

- `template` must be pinned by a 64-character `@sha256:` digest. A tag or a
  short digest is refused when the configuration is loaded. Templates are
  compared by digest only.
- `playwright_version` is exact, `platform` is `linux/amd64` or
  `linux/arm64`, and `browsers_path` is absolute and optional: leave it out
  when the image keeps the browsers in Playwright's default place.
- The list does not choose a template. Runs keep the template configured
  under `executor` for their agent; the list only says which of those
  templates hold which browsers.
- `sandbox_guest_platform` is the operator's statement. The worker never
  derives it from its own operating system or architecture: on a Mac the
  worker is Darwin and the sandbox is Linux. Docker documents a Linux guest
  for every local sandbox; it does not document the guest's architecture or
  a command that reports it.

What is trusted is the digest pin, and only that: the operator names an
immutable image. The checks below are compatibility checks. A launch that
passes shows that a Chromium this repository's Playwright resolves can start
in this sandbox; it does not show which Chromium that was, where it came
from, or that nothing was downloaded before the check (the dependency
bootstrap runs first).

For a run in a Docker Sandbox on a repository that locks Playwright, the
worker skips its own Chromium install only when all of this holds, in this
order. Otherwise the sandbox installs its own Chromium as described above,
and the final `playwright_browser` step carries
`template: {"install_skipped": false, "reason": ...}`:

| Reason | Meaning |
| --- | --- |
| `feature_off` | `playwright_templates` is empty. |
| `retained_sandbox` | The sandbox was not created for this attempt: it was retained by an earlier one. What it was created from is not known to this attempt. It keeps its own path: a Chromium already installed in it that launches (`source: already_installed`), or its own install. It is never reported as template reuse. |
| `template_not_pinned` | The template the sandbox was created from is not digest-pinned. |
| `guest_platform_unknown` | `sandbox_guest_platform` is not set. |
| `unknown_digest` | No entry has this template's digest. |
| `version_mismatch` | Entries have the digest, none the repository's locked Playwright version. |
| `wrong_platform` | Digest and version match, no such entry is for `sandbox_guest_platform`. |
| `guest_platform_unverified` | The sandbox did not answer `uname -sm`, answered with a failure, or named a system this worker does not know. |
| `guest_platform_mismatch` | The sandbox reported another platform than the entry's. The sandbox's answer can only withdraw a match; it is never the source of the platform. |
| `template_browser_not_launchable` | Chromium did not launch through the repository's own Playwright, with `PLAYWRIGHT_BROWSERS_PATH` set to `browsers_path` when one is given. |

When every check passes, the worker does not run its Chromium install, and
the step says `source: template_matched`, `launch_check: passed`,
`worker_install: skipped` and `template: {"install_skipped": true, ...}` with
the template's digest, the entry's platform and the platform the guest
reported. That receipt means exactly this: a listed template matched, the
launch passed, and the worker-managed install was skipped. It is not
evidence of where the browser came from or that nothing was downloaded;
that is for release validation with a real sandbox. The agent and the
quality gates get `PLAYWRIGHT_BROWSERS_PATH` set to `browsers_path` when the
entry has one.
In every other case the agent and the gates get the ordinary environment,
the one the sandbox's own install used; the template's `browsers_path` is
not set for them.

A platform check or launch check that times out follows the rule above for
a launch check that times out.

A retained sandbox that was created from a template with a `browsers_path`
installs its own Chromium on a later attempt, because that attempt does not
look in the template's directory.

None of this has been observed with a real Docker Sandbox or a real template
image; it is tested against a stand-in for `sbx` only. Not established: that
two fresh sandboxes from a real listed image both skip the download, how
long the template image takes to pull and set up compared with a browser
download, that each sandbox gets its own copy of the template's files, and
that a run then produces a report that opens. Record all of that, with the
platform each guest reported, on a disposable worker before enabling this.

The example systemd unit is in
`packaging/systemd/rustgrid-agent.service`. Prefer logging in once as the
dedicated service account so the credential lands in that account's secret
store or private fallback:

```sh
sudo -u rustgrid-agent rustgrid-agent \
  --config /etc/rustgrid-agent/agent.json \
  login --no-browser --instance https://rustgrid.example.com
```

Long-running workers use only the identity and credential created by
`rustgrid-agent login`. Startup heartbeats that worker and fails closed when the
stored binding does not match. The credential is required for leased run events,
manifests, and run-scoped GitHub token issuance. For containers, bootstrap login
into a private file credential directory and mount that directory read-only;
see `deploy/README.md`.
`RUSTGRID_API_URL` remains the highest-precedence legacy override when a
deployment requires an exact custom API proxy prefix. Rotate and revoke managed
credential-store files through the device login and logout lifecycle.

The configuration file should set `workspace_root` to durable local storage.
Successful workspaces are removed immediately. Failed, blocked, cancelled, and
interrupted workspaces are retained until `failed_workspace_retention_hours`.
Their Docker Sandboxes are stopped without being removed and journaled as
recoverable. If RustGrid retries the same run ID, the worker restarts that
sandbox through `sbx exec` and preserves its installed dependencies and internal
filesystem state. A new run can adopt the retained work from an earlier attempt
when its execution manifest contains an explicit lineage marker:

```json
{
  "run": {
    "attempt": 2,
    "metadata": { "resume_from_run_id": "<failed-run-uuid>" }
  }
}
```

The source must belong to the same ticket, be unsuccessful and terminal, and
have a successfully retained executor. Adoption atomically transfers ownership
of the workspace to the new run, reuses the stopped sandbox, preserves Git and
publication checkpoints, and resets run-scoped event and step sequences. The
worker never guesses a recovery source from ticket history. Successful runs
destroy the sandbox only after the terminal RustGrid update succeeds.

To send an existing pull request back to the worker with a review, RustGrid
gives the new run a `metadata.starting_point` naming the pull request's branch,
an attached patch, or both; workers advertise the `run_starting_point`
capability for it. Unlike `resume_from_run_id`, it needs no retained workspace:
the worker fetches the branch into a fresh clone, applies the patch with
`git am` or `git apply --3way`, and commits it before the agent starts. It
pushes to the same branch with `--force-with-lease`, so the open pull request
is updated instead of a new one being opened, and it never pushes to the
default branch. A branch that no longer exists blocks the run, and so does a
patch that does not apply, with the conflicting files and Git's error: fix
the branch or the patch and run the ticket again. The run's `starting_point`
step and summary name the branch and head SHA, or the patch and its SHA-256.
See [run starting points](worker-api-contract.md#run-starting-points).

Set `max_workspace_bytes` below the host disk alert threshold and use an OS or
host disk quota for enforcement while commands are actively writing.
The worker also monitors workspace growth while sandbox commands run and stops
the sandbox if `max_workspace_bytes` is crossed. Retain a host filesystem quota
as defense against races and writes outside the polling interval.
See [workspace sizing](#workspace-sizing) for choosing the limit.
The worker also applies Unix child limits for address space, individual file
size, open files, CPU time, wall time, and captured output. These limits are
defense in depth for local development and do not replace host quotas.
The coding agent additionally has an output-inactivity watchdog. The signed
execution policy may set `codex.idle_timeout_seconds` (version 1) or
`agent.idle_timeout_seconds` (version 2); when omitted, the worker uses the
smaller of 300 seconds and the total run timeout. Reasoning or thinking-only
output does not count as activity. Crossing that deadline kills the command
process tree and restarts a fresh ephemeral agent process against
the same retained workspace, up to three attempts. Exhaustion reports a
timed-out run and leaves the sandbox recoverable by a later run attempt.
The compact handoff that asks for missing completion evidence gets one attempt
of its own and is never retried with the same prompt. When it stays silent
after the agent declared the work complete, the worker re-checks the agent's
last completion message against the current tree with the same readiness rules
a clean exit uses, and continues with its own quality gates only if it passes;
otherwise
the run blocks for a person with a message saying the retained workspace holds
the completed work.

When the repository is a JavaScript workspace or the signed execution policy
contains an npm-family quality gate, every newly created Docker Sandbox must
pass an `npm ping` against the public registry
before it is admitted for Codex or quality-gate execution. Failed admission
destroys and recreates the sandbox up to three times with bounded backoff.
Exhaustion is reported as transient worker infrastructure failure, not as a
repository defect or human-action blocker. Non-JavaScript runs do not acquire
an npm dependency merely because they share the worker.

Use `rustgrid-agent status --json` from process-manager readiness checks. It
reports configuration, credential presence, tenant scope, workspace location,
and capacity without exposing secrets. It also authenticates to RustGrid and
verifies access to the worker's active-run recovery collection; unhealthy JSON output is still printed before the command
exits non-zero. Local interactive telemetry is colorized; set
`NO_COLOR=1` for plain logs or `RUSTGRID_AGENT_LOG=json` for newline-delimited
structured lifecycle events collected by a service manager.

## Sandbox template with Playwright's Chromium

A Docker Sandbox created from Docker's template has no browser, so every new
sandbox for a repository that locks Playwright downloads Chromium and its
system packages. `packaging/sandbox-playwright/` builds a template that
already holds them: Docker's sandbox template, pinned by digest, with its
installed apt packages brought up to date, plus one exact Playwright
version's Chromium and the operating system packages it needs.

Publishing an image enables nothing. No worker pulls it, and no release or
default configuration refers to it. A worker uses it only when its operator
pins the published digest in that worker's configuration, and only an exact
match counts: the same 64-character digest, the same Playwright version as
the repository's lockfile and the same platform. The platform is that of the
sandbox's Linux guest and its actual architecture (`linux/arm64` or
`linux/amd64`), never that of the worker's host: a macOS host on Apple
silicon runs a `linux/arm64` guest, and that guest is what the worker
compares against. Every other
repository and worker keeps installing Chromium per sandbox as before. The
worker setting that reads this mapping is not part of this version; until it
is released, the image has no effect on any worker.

What the image contains:

- The base, `docker.io/docker/sandbox-templates@sha256:<digest>`. The build
  refuses a base that is not pinned by a full digest, and refuses a base whose
  operating system is not the one recorded for the Playwright version. The
  workflow's default is
  `docker.io/docker/sandbox-templates@sha256:982f4518e7e5544e92a23e7fb7eaca9cd5ce9c7178782155a628c92ed723d9de`,
  the `codex-docker-0.11.0` (and, when it was pinned, `codex-docker`) tag on
  Ubuntu 26.04.
- Codex CLI 0.180.0 in place of the base's 0.165.0, which is too old for
  GPT-6.3 Astra (0.177.1 with a ChatGPT sign-in) and GPT-6.2 Sol (0.166.0).
  The tarball for each platform comes from
  `https://registry.npmjs.org/@openai/codex/` and is checked with
  `sha512sum -c` against the `sha512` integrity the registry lists for it,
  pinned in the Dockerfile. It is newer than the default `codex_version`,
  which matches the default `executor.template`: a worker that uses this image
  sets `template` to its digest and `codex_version` to `0.180.0` together.
- The base's installed apt packages, upgraded from the base's own apt sources
  (Ubuntu, Docker and GitHub CLI) with `apt-get upgrade`, which installs and
  removes nothing.
- No Go toolchain: the base's `/usr/local/go` and its `go` and `gofmt` links
  in `/usr/local/bin` are removed. A Go repository's own validation commands
  (`go test`, `go build`) therefore do not run in a sandbox from this image;
  the base's Go programs installed as apt packages (Docker, containerd, the
  GitHub CLI) stay and are upgraded with the rest.
- Node.js 22.24.0 from `https://nodejs.org/dist/`, in place of the base's
  Node.js 22.23.4 and its npm. The tarball for each platform is checked with `sha256sum -c` against
  the SHA-256 that release's `SHASUMS256.txt` lists, pinned in the
  Dockerfile; a different file fails the build. The base's `node`, `npm`,
  `npx` and `corepack` are removed before the release is unpacked into
  `/usr/local`, and the build checks that the new `node`, `npm` and `npx` are
  the only ones on `PATH`. The base installs no global npm packages (its Codex
  CLI is a standalone binary, replaced as above), so none is reinstalled.
- npm 11.21.3 in place of the npm 10.9.9 that Node.js 22.24.0 bundles, whose
  own dependencies had fixable vulnerabilities. The tarball comes from
  `https://registry.npmjs.org/npm/-/npm-11.21.3.tgz` and is checked with
  `sha512sum -c` against the `sha512` integrity the registry lists for it,
  pinned in the Dockerfile, before it replaces
  `/usr/local/lib/node_modules/npm`; the build checks `npm --version` and
  `npx --version`. npm 12 runs on this Node.js too, but by default refuses git
  and remote tarball dependencies, which a repository in a sandbox may use.
  npm 11.21.3 still bundles `tar` 7.5.22, and no npm release bundles a newer
  `tar`, so the scan's `tar` rows remain.
- No `clipboard-bridge`: the base's `/usr/local/bin/clipboard-bridge`, a Go
  binary Docker installs outside apt, is removed. The base wires it into
  nothing, and the worker, its agent runs and the smoke test do not use it;
  the build fails if a shell start-up file still names it.
- Everything else in the base is as Docker built it.
- Chromium, the Chromium headless shell and FFmpeg for that Playwright
  version, installed with `playwright install --with-deps chromium` by the
  template's non-root `agent` user into `/opt/rustgrid/ms-playwright`. The
  installer comes from the npm registry by the integrity hashes in
  `packaging/sandbox-playwright/versions/<version>/package-lock.json` and is
  removed once the browser has been shown to start.
- `/opt/rustgrid/sandbox-playwright.json` and image labels
  (`com.rustgrid.sandbox.playwright-version`, `.chromium-revision-dir`,
  `.platform`, `.base-template`, `.base-os`, `.browsers-path`) that record
  what was built. `.platform` is the guest platform of that one image; the
  build fails if the base or the running Node disagrees with it.
- No repository code, no credential and no `PLAYWRIGHT_BROWSERS_PATH`
  setting: a sandbox started from the image behaves like one from the base
  (with newer apt packages, the newer Node.js and Codex CLI, and no Go
  toolchain) until
  something points Playwright at the browsers path.

The build fails unless Chromium starts headless and renders a page with the
network taken away, as the headless shell and as the full browser. Browsers
other than Chromium are not installed.

Supported today: Playwright 1.66.1 (`chromium-1260`, Chromium 161.0.8219.4)
on Ubuntu 26.04. Playwright 1.61.1 was removed: its Chromium 149 has
high-severity fixes, some on CISA's known-exploited list, in later Chromium
releases, so its image could not pass the scan. To support another Playwright
version, add `versions/<version>/` with its `package.json`,
`package-lock.json` and `image.json` in a reviewed change. A base with a
different operating system needs Playwright to support that system, and the
build stops if `image.json` names another one.

### Building and publishing

The image is built only by the `Sandbox template image` workflow
(`.github/workflows/sandbox-template.yml`), and only when a person starts it.
No push, pull request, tag or schedule starts it. Its inputs are the
Playwright version, the base template digest and `publish`, which is off
unless the person turns it on. It has two phases.

**Validation** always runs and cannot write anywhere: its token is read-only,
it does not sign in to a registry and it names no environment. For
linux/amd64 and linux/arm64, each on its own runner, it builds the image
(which includes the Chromium launch), reports all vulnerabilities and fails
while a high-severity vulnerability with an available fix is present. A run
with `publish` off ends here, so the real build, launch and scan on both
guest architectures can be approved and run without publishing anything.

**Publishing** runs only with `publish` on, only from `main`, and only after
both validations have passed, so one platform is never published when the
other failed. It is the only job with write permissions (`packages`,
`id-token`, `attestations`) and the only one that names the
`sandbox-template` environment. It does not build: each validation hands
over the image it scanned with its checksum and image id, and the publish job
refuses an image that does not match both. It then pushes the two platform
images, attests each, joins them under one digest, attests that digest, reads
all three back from the registry and verifies their attestations. Only then
does it print the approved template with the digest and unpacked size of each
guest platform's image and the worker mapping, one line per guest platform:

```text
ghcr.io/<owner>/rustgrid-agent-sandbox-playwright@sha256:<64 hex digits>
{"template":"ghcr.io/<owner>/rustgrid-agent-sandbox-playwright@sha256:<64 hex digits>","playwright_version":"1.66.1","platform":"linux/arm64","browsers_path":"/opt/rustgrid/ms-playwright"}
```

If anything after the first push fails, the run's summary says
`NOT APPROVED`. An image may then exist in the package; do not pin any digest
from such a run.

**Prerequisite, before the workflow is ever started with `publish`:** a
repository owner must create the `sandbox-template` environment with required
reviewers and with deployment branches set to selected branches, `main` and
nothing else, and must confirm that in the repository's settings. GitHub
creates a missing environment without any protection the moment a job names
it, so this cannot be left for later. The workflow enforces it as far as it
can: before the publish job is created, and again as that job's first step,
`scripts/check-sandbox-template-environment.sh` reads the environment and its
deployment branch policies through the GitHub API (the run's own token with
`actions: read`) and stops the run unless there is at least one required
reviewer and exactly one deployment branch policy, the branch `main`. An
environment that is missing, unreadable or shaped differently counts as
unprotected. The check does not look at whether administrators may bypass
the environment's rules; decide that when creating it.

What this does and does not enforce: the environment's reviewers and its
`main`-only rule gate the reviewed workflow on `main`. They cannot gate a
copy of the workflow that a person with write access edits on a branch to
drop the environment and the check, because any workflow in the repository
may ask for `packages: write`. Such a run could push to the package, but it
cannot produce an attestation that names this workflow on `refs/heads/main`.
That is why verifying the attestation with `--signer-workflow` and
`--source-ref refs/heads/main`, as below, is required before any digest is
pinned, and why a digest is never taken from the package listing alone.

The scan covers Docker's base as well: if the pinned base has a fixable
high-severity vulnerability, validation fails and nothing is published, and
the answer is a newer base digest, not a weaker scan. The apt upgrade covers
what the base installed as packages, the Go toolchain and `clipboard-bridge`
are removed and Node.js and npm are replaced as above; the Codex CLI, `uv`
and other programs the base copied in outside apt keep the versions Docker
built them with.

The size of the image is not known: it has not been built. Docker's pinned
base alone is about 792 MiB compressed for linux/arm64 and 825 MiB for
linux/amd64 (the sum of its layers in the registry); Chromium, the headless
shell, FFmpeg and their system packages come on top, and the workflow run
prints the unpacked size per platform. A sandbox host that already has the
base pulls only the added layers, a new host pulls everything, so when
comparing against a per-sandbox install, measure the template pull separately
from the browser download it replaces.

The package stays private: the workflow never changes its visibility, and a
new package is private unless the organization's default says otherwise. A
worker host therefore needs read access to the package before Docker
Sandboxes can pull the template. Tags on the package only keep a run's images
from being collected; never configure a tag.

### Verifying before use

On a machine with registry read access, check that the digest was built by
this repository's workflow before pinning it:

```sh
gh attestation verify \
  oci://ghcr.io/<owner>/rustgrid-agent-sandbox-playwright@sha256:<digest> \
  --repo RustGrid/rustgrid-agent \
  --signer-workflow RustGrid/rustgrid-agent/.github/workflows/sandbox-template.yml \
  --source-ref refs/heads/main
```

This is the same check the workflow runs, for the template digest and both
platform digests, before it reports a template as approved, and its summary
prints it for each of the three (`scripts/sandbox-template-verify.sh`
defines it once). Do not leave out
`--signer-workflow` or `--source-ref`: with `--repo` alone, an image pushed
by a copy of the workflow edited on a branch would also pass.

Then compare the labels with what the workflow run printed
(`docker buildx imagetools inspect` shows them per platform). Use the digest
exactly as printed. A different digest, even of an image built from the same
inputs, is a different image and is not matched.

## Workspace sizing

`max_workspace_bytes` caps one run's workspace: the clone, installed
dependencies, caches the repository keeps inside it, and build output. The
default is 20 GiB (`21474836480`), the least the backend gate's tools and
Postgres are provisioned with. JavaScript, Python, and other
interpreted-language repositories usually fit in 5 GiB (`5368709120`); a lower
limit keeps a runaway run from filling a small host disk.

Rust and other compiled-language repositories usually need 20–40 GiB, because
their build output (for example Cargo's `target/` directory with debug and
test artifacts) lives in the workspace. For example, building and testing the
RustGrid backend needs about 20 GiB. For such projects set, for example:

```json
{ "max_workspace_bytes": 21474836480 }
```

(`21474836480` is 20 GiB; `42949672960` is 40 GiB.) Restart the worker after
changing it.

The limit applies to each run separately. With `max_concurrency` runs at once,
active workspaces can use up to `max_workspace_bytes × max_concurrency`, and
each retained failed workspace (below) adds up to one more limit. Size the disk
under `workspace_root` for both.

When a run crosses the limit, the worker stops its sandbox and blocks the
ticket. The run's error, the ticket comment, and the worker log say:

```text
The run's workspace reached the worker's 20.0 GiB limit (max_workspace_bytes in ~/.config/rustgrid-agent/config.json). Raise it and restart the worker, then run the ticket again.
```

The path is the configuration file the worker loaded. The exact byte counts are
in the `run_failed` step details (`max_workspace_bytes`, and `workspace_bytes`
when the worker measured it), and the failure's telemetry code is
`resource_limit_exceeded`.

## Sandbox memory

Each run sandbox gets `executor.memory`. Linking large Rust test binaries with
debug info takes about 2.5 GiB per parallel build job, so the worker sets
`CARGO_BUILD_JOBS` for every quality gate to fit the sandbox's memory, between
one and `executor.cpus` (3 jobs for the default 4 CPUs and 8 GiB). A
`CARGO_BUILD_JOBS` from the repository's CI workflow takes precedence.

When a gate is killed for lack of memory, the worker treats it as an
infrastructure failure, not a code failure, and does not send the coding agent
back to fix it. It recognizes this when the gate itself exits from SIGKILL (or
exit code 137), or when a whole line of its output is one of these reports:

- the compiler driver's: `collect2: fatal error: ld terminated with signal 9
  [Killed]` (also as a rustc `= note:` line), `cc: fatal error: Killed signal
  terminated program cc1`, `clang: error: unable to execute command: Killed`;
- rustc's ``error: linking with `cc` failed: signal: 9 (SIGKILL)``;
- Cargo's ``process didn't exit successfully: `…` (signal: 9, SIGKILL: kill)``,
  on an `error:` line or right after `Caused by:`. This covers rustc, a build
  script, or a test binary the kernel killed while it ran;
- cargo-nextest's, for a test process it ran: the status line
  `SIGKILL [   0.007s] (2/2) crate::it test_name` (also in its summary) or
  `(test aborted with signal 9: SIGKILL)`. Its own timeouts (`TIMEOUT [...]`)
  do not count;
- the kernel's `Memory cgroup out of memory: Killed process …` or `Out of
  memory: Killed process …`, alone or after a dmesg timestamp or a journal
  `kernel:` prefix;
- the shell's `Killed` alone on a line, or `bash: line 1: 4242 Killed …`, at
  the start of the line (an indented `Killed` in a test's captured output does
  not count).

The same words elsewhere do not count: test names (`cargo test` lists every
passing one), a test's panic message (a test whose own child exited with
`signal: 9 (SIGKILL)`), `Cannot allocate memory` from a test or from the
worker's own `max_child_memory_bytes` limit, and source lines quoted in
compiler errors.

The worker retries the gate once with `CARGO_BUILD_JOBS` set to half the
sandbox's CPUs, and below the jobs the first try used (at least one); this
replaces a value from the CI workflow for the retry only. The retry gets what
is left of the gate's own timeout, not a fresh one, and never runs past the
run's deadline. It starts only if at least as much time is left as the killed
run took (and at least 30 seconds); a retry that still runs out of that time
stops the run as out of memory, not as a timeout. Transient-network retries
share the gate's timeout the same way, and one starts only with at least 30
seconds of it left; otherwise the gate's failure is reported as it is. The
`<gate>_out_of_memory_retry` step completes when the retry passes and fails
otherwise. If the retry is killed too, runs out of time, or no time is left
for one (the message says which), the run stops, the ticket is blocked, and the
workspace is kept. A retry that fails on its code goes to the coding agent as
usual. The message names `executor.memory` and how much memory and how many
CPUs the sandbox had. The `run_failed` step details carry
`classification: infrastructure`, `cause: out_of_memory`, `retried`,
`retry_outcome` (`killed_again`, `timed_out` or `not_run`), and the
failure's `metadata.failure_kind` is `resource_limit`. When this happens while
repairing CI, the open pull request stays linked to the run. Raise
`executor.memory` (with `executor.capacity_memory` if the host has room) or
lower `max_concurrency`, restart the worker, and run the ticket again.

At startup `serve` warns when `max_concurrency × executor.memory` is more than
85% of `executor.capacity_memory`. Several runs building at once can then run
the host out of memory. It also warns when `executor.memory` is below the 2.5
GiB one large Rust link needs.

### Retained workspaces

Each run's workspace is a directory under `workspace_root`:

```text
<workspace_root>/<workspace-id>/journal.json
<workspace_root>/<workspace-id>/repo/
```

Failed, blocked, cancelled, timed-out, and interrupted workspaces are kept for
recovery for `failed_workspace_retention_hours` (72 by default) and removed
automatically at the next worker start or queue reconciliation after that.
A run stopped at the workspace limit therefore leaves up to
`max_workspace_bytes` on disk until it expires or is adopted by a retry.

When the worker starts, it logs the number and total size of retained
workspaces if together they use more than `max_workspace_bytes`, with the
steps below. To free the space sooner:

1. Stop the worker (`systemctl stop rustgrid-agent` or SIGTERM), so no run is
   writing to a workspace.
2. Check in AgentOps that no ticket still needs the run's work. Removing a
   workspace discards uncommitted changes and makes recovery with
   `metadata.resume_from_run_id` impossible.
3. Remove the run directories you no longer need, for example
   `rm -rf <workspace_root>/<workspace-id>`. Keep `.worker-*.lock` and
   `.telemetry-outbox`.
4. Remove their stopped Docker Sandboxes with `sbx ls` and `sbx rm <name>`
   (names start with `rustgrid-`). Otherwise the next start removes sandboxes
   whose workspace is gone.
5. Start the worker again.

## External production boundaries

Complete artifact bundles require an artifact-upload endpoint in the RustGrid
worker API. Central OTLP export requires a deployment-selected collector and
credentials. Continuous disk, CPU, memory, and network enforcement belongs to
the host or container runtime; the worker performs bounded capture, policy
validation, and before/after workspace checks. A published release is not
production-approved until it completes credentialed staging against a real
RustGrid project and GitHub App installation.

## Supervision and RustGrid outages

Run `serve` under a service manager that restarts it after a failure:

- **Linux:** the example [systemd unit](../packaging/systemd/rustgrid-agent.service)
  sets `Restart=on-failure`. It sets `RestartPreventExitStatus=3`, so it does
  not restart a worker whose credential RustGrid refused. It never stops
  restarting otherwise (`StartLimitIntervalSec=0`, 10 seconds apart), so a
  failure at boot, such as Docker or the network not being ready yet, does
  not leave the worker down.
- **macOS:** the example [launchd agent](../packaging/launchd/com.rustgrid.agent.plist)
  restarts `serve` after an unsuccessful exit, at most every 30 seconds.
  Point its `ProgramArguments` at the installed binary
  (`command -v rustgrid-agent`: `/opt/homebrew/bin` on Apple silicon,
  `/usr/local/bin` on Intel). launchd starts agents with a bare `PATH`, so the
  plist sets one that includes the Homebrew directories where `docker`, `gh`
  and the agent CLIs live; adjust it if yours are elsewhere. launchd cannot
  skip one exit status, so it also restarts a worker whose credential was
  refused; watch the log for `[fatal]`.

A temporary RustGrid outage does not stop `serve`. While RustGrid answers with
a `5xx` or `429`, times out, or cannot be reached, the worker keeps retrying
its heartbeat, the assigned-run listing, the queue stream and the queue replay
indefinitely, waiting from 1 second up to 60 seconds between attempts, with
jitter. Each kind of call backs off on its own, so one endpoint answering does
not reset another's wait. Each logs one line when it becomes unavailable, at
most once a minute while it stays down:

```text
[warning] RustGrid unavailable since 2026-12-04T10:02:11.000Z (120s); worker heartbeat failed: …; retrying in 41.3s (logged at most once a minute)
```

and `RustGrid is reachable again after …` when it recovers. Startup waits the
same way when RustGrid is down, except on a hosted worker
(`--exit-after-run`), which gives up after 5 minutes as it does when no run
is assigned. New work starts once RustGrid answers again. SIGTERM (a drain) or
Ctrl-C during an outage stops the waiting at once.

Runs in flight ride out a short blip: lease renewal is retried every heartbeat,
and a run keeps working while its last confirmed lease is safely inside its
expiry window (the lease minus two heartbeat intervals; see
[Lease failure semantics](worker-api-contract.md)). Past that window RustGrid
may have expired the claim and given the run to another worker, so the run
stops as lease-lost and RustGrid assigns it again. A `401` or `403` on the
lease also stops it. Other calls a run makes while working, such as publishing
events and steps, keep their bounded retries, so a long outage fails runs in
flight; `serve` itself keeps going and takes new work when RustGrid is back.

`serve` exits only for states that retrying cannot fix:

- RustGrid answers `401`, or `403` on the worker's own `agent-workers/…`
  endpoints: the credential was revoked or expired, or the worker was retired.
  The worker cancels and waits for its active runs, prints
  `[fatal] RustGrid no longer accepts this worker's credential …`, and exits
  with status **3**. Run `rustgrid-agent login` again and restart it. A `403`
  on a single ticket or run is not fatal.
- RustGrid answers something retrying cannot change, such as a `404` from a
  deleted worker or a wrong `api_url`, another `4xx`, or a response the worker
  cannot read. The worker exits with status 1, as before.
- Invalid configuration or failed preflight checks at startup exit with
  status 1.

`watch --once` still fails on the first control-plane error, since its
scheduler retries.

## Elastic run time budget

Every run has an elastic time budget instead of a fixed timeout. The
supervisor stops a run at the budget's moving deadline, never past its
ceiling, and still stops it at once when its lease is lost or the worker is
shut down; a SIGTERM drain and hosted `exit_after_run` behave as before.

A run stopped at its deadline or by a shutdown keeps its lease while the
worker checkpoints it and reports how it ended. If the worker has not done so
after 5 minutes (1 minute on a shutdown), the supervisor reports the run
itself, as failed (cancelled on a shutdown), with the reason, trying up to 5 times. A run
that lost its lease reports nothing, since another worker may hold it.

Stopping a run kills its current command. On a disposable VM the command
belongs to the `run_as` user, so the worker kills its processes through sudo
as that user. A command that survives this for 20 seconds is logged and left
behind, so the run still ends with a report.

A run's budget has a soft deadline (the run's timeout), extensions in steps
of `run_extension_step_seconds` (default 900) and a hard ceiling,
`run_ceiling_seconds` (default three times the soft deadline, at most 4
hours). A manifest's optional `time_budget` (`soft_seconds`, `max_seconds`,
`step_seconds`, `max_total_tokens`) overrides them; nothing passes the ceiling
or the token cost ceiling: a run that reaches the token ceiling winds down.

Near the deadline, a run that is progressing (its diff grew or tests improved
in the last 10 minutes, or a gate is running within its command limit) is
extended by at least one step. While a gate runs, the extension also covers
the time the gate may still take: up to 1.5× its usual duration, or up to its
limit when it is past that or has no history yet. A run winds down instead
when it shows no progress outside such a gate for 20 minutes on ordinary
missions, or 60 minutes during implementation/repair and pre-gate preparation
of substantial coding missions (multi-file/repository-wide, or a non-metadata
mission with a required, applicable signed gate of at least 45 minutes), fails 3 attempts
in a row with the same error (a failure the agent is still repairing counts
once), has the agent's `RUSTGRID_PROGRESS:` estimate rise at two extensions in
a row, or is 10 minutes from a deadline it cannot extend. An estimate that
stays the same, such as 0 minutes once the agent is done, is not rising, and
estimates don't count while a gate runs. Each decision is recorded with the
sample it was based on.

The worker samples each run every `run_sample_interval_seconds` (default
60), and always again at the checkpoint time 10 minutes before the current
deadline, so a long interval cannot carry a run past its ceiling. Two
decisions are never closer than one interval, or one minute if the interval is
longer. A sample
holds the run's phase (from its worker events), its diff and commits against
the base branch (leaving out paths that were dirty before the agent
started), the test counts its gates last reported (a compile failure that
reports none keeps the previous counts), the failed gate and CI repair
attempts with their error signature, its token use and the agent's latest
`RUSTGRID_PROGRESS:` estimate. Preparing the workspace and waiting for
required CI count like a running gate with no measured duration: their own
limits bound them. Every extension and wind-down is published as a
`time_budget` step in the run's activity, with the sample and deadline it was
based on.

Gate-step durations are kept per repository and step, the last 20 of each, in
`duration-history-v2.json` under the worker's `workspace_root`. Each gate
step's command limit comes from it, and its duration is recorded when it
passes. A failing step often stops early, so its duration isn't recorded. A
step's limit is
p90 × 1.5 of its history. Until the history holds 3 passing runs, the limit is
at least three times the configured limit (cold cache). It is never below the
configured limit. Deleting the file
resets the history; a corrupt file is ignored and starts empty. Parallel
runs update the file under a lock on `duration-history-v2.json.lock`, and it is
bounded to 256 repositories with 64 steps each. Versions before 1.19.2 wrote
`duration-history.json`, which also held failures. It's no longer read and can
be deleted.

A gate step running within its command limit counts as progress, however long
it usually takes, so it doesn't make the run look stalled, and the agent's
next session gets its usual stall window after the gate ends. For substantial
missions that window starts at the worker's actual phase entry even if the
sampler missed the transition. The
limit itself ends a step that hangs. Substantial coding missions also have a
60-minute default child-output idle timeout and elapsed-time advisory budget;
explicit signed idle/advisory limits, remaining session time, run deadline and
hard ceiling still apply. The 60 minutes are a stall/idle tolerance, not an
automatic extension, extra retry or spending grant. Compact completion-only retry sessions retain the ordinary default idle
limit. On the one-prompt route an active session drains its terminal usage
without starting another prompt, and the same hard ceilings still apply.
Heartbeats, token growth and self-reported progress do not reset the worker's
no-progress clock.

A run that winds down is checkpointed: the agent's uncommitted work is
committed as `WIP: <ticket> checkpoint` and pushed to the run's branch, never
to the default branch (checked against the manifest and origin's `HEAD`).
The push is a force-with-lease against the head the run last saw, or a plain
fast-forward push when it knows none, so commits it does not have are never
overwritten. Paths that were dirty before the agent started, environment and
credential files (`.env`, keys, `.npmrc`) and build output (`target/`,
`node_modules/`) are left out of the commit. Then a draft pull request is opened (or the open one
updated) saying what is done, what is left and the gate status. The
checkpoint is reported as a `time_budget_checkpoint` step, and the run then
ends timed out with `timed out with checkpoint: <branch> <PR url>` (or why
the checkpoint failed); a follow-up run can start from that branch through
`starting_point`. A run whose lease was lost, that SIGINT stopped, or that
already reached its hard ceiling is not checkpointed.

### Continuing a run from its checkpoint

A run the budget winds down at its hard ceiling (or its cost ceiling, the
manifest's `max_total_tokens`) while it is still making progress is
continued: once the checkpoint commit is pushed and the draft pull request
opened, and the run has ended, the worker creates a new run of the same
ticket with `POST /tickets/{id}/agent-runs` and `starting_point: {branch:
<checkpoint branch>}`. The new run keeps the ending run's model
(`codex_model`) and its other run metadata, names this worker as
`worker_id` when the worker advertises `run_starting_point` (otherwise it
is queued), and records its lineage in the run metadata:
`continuation_of` (the run it continues), `continuation_index` and
`continuation_root_run_id`. Its prompt says which run it continues, from
which branch and draft pull request, and carries the checkpoint's done,
left and gate summary. The ending run's message becomes `timed out with
checkpoint; continued as run <id>: <branch> <PR url>` and the ticket gets a
comment naming the continuation.

A chain of runs is continued at most `max_continuations` times (default 3;
`0` turns continuation off). A run is never continued when it was wound
down for no progress, a repeating error, a growing estimate, a deadline
reached without progress or a ceiling reached without progress; when its
lease was lost or it was cancelled; when the worker is shutting down or
draining; when it ended on a policy, safety or authentication stop; when
the checkpoint push or draft pull request failed; or on a hosted worker or a
single-ticket `run` (no watcher picks the continuation up). Each decision is
published as a `time_budget_continuation` step with its inputs.

RustGrid lets a worker credential create a run only for its own worker
(`worker_id` required), and hands it over leased and running once the
ending run released its claim; the watcher then picks it up like any
assigned run. When the create is refused or fails, the worker logs it,
comments on the ticket, and the run ends with its checkpoint message. A
continued draft pull request stays a draft until a person marks it ready.

### Saving the code when a gate fails

A run that ends on a failed quality gate still ends failed, but its code is
saved first. The changes are committed as `WIP: <ticket> checkpoint`, with the
same rules as a checkpoint: no secrets, build output or paths that were dirty
before the agent started. The commit is pushed to a branch of its own,
`<branch>-failed-gate-<commit>`, never to the run's branch or the default
branch.

A draft pull request is opened from that branch. It starts with a notice that
it is not ready to merge, with the failed gate's output (redacted and cut to
12,000 characters) and the result of each gate. The worker then reads it back.
Only when GitHub shows a draft whose head is the saved commit does the run
call it a draft and link it to the ticket. Otherwise the run's message says
that this isn't confirmed. Either way it names the branch and the commit, and
the outcome is reported as a `failed_gate_checkpoint` step.

An open pull request of the run's branch, draft or not, never gets this code:
it could be marked ready between a check and the push. It keeps its commits,
body and state, no second pull request is opened, and the run's message names
the branch that has the code. When a required GitHub check fails, the code is
in the run's pull request already. That one is left unchanged too, and the
run's message says not to merge it.

This happens when the run's repair attempts are used up, or when its route
takes one prompt per run and so can't repair. A hosted run also saves its code
when a gate times out, runs out of memory, lacks something on the machine, or
the agent declines to change anything, because its machine is destroyed. A
worker that keeps its workspace leaves those changes there, and running the
ticket again picks them up.

Nothing is published after the run was cancelled, lost its lease, reached its
deadline or was stopped with the worker, or when the agent changed nothing.
This is checked again before each change, so a run stopped halfway starts
nothing more, and the step names the branch if the code was already pushed.
The check is best effort: a push or request already sent to GitHub can't be
taken back and may still take effect. If the lease was lost, only the worker's
log says so. If saving fails, the run's
message says why next to the gate failure.

To go on, start a run from the saved branch with `starting_point`. When it
passes, it removes the notice; the pull request stays a draft until a person
marks it ready. A run that starts afresh doesn't use the saved branch, so close
its pull request and delete the branch once they aren't needed. No follow-up
run starts by itself.

## Health and alerts

Alert when any of these conditions occur:

- no worker heartbeat for three configured intervals;
- lease renewal has not succeeded inside the lease safety window;
- queue wait exceeds the service objective;
- progress event publishing repeatedly requires reconciliation;
- retained workspace disk usage exceeds 80%;
- token issuance returns 403, 409, or 502;
- GitHub rate limits repeatedly exhaust all bounded retries;
- the process restarts more than three times in ten minutes;
- the worker exits with status 3 or logs `[fatal]` (refused credential);
- `RustGrid unavailable since …` lines keep appearing for longer than the
  lease.

## Recovery

Each run stores `journal.json` beside its isolated repository. On a repeated
claim for the same run, the agent restores client/server event sequences and
reconciles the existing branch, commit, push, and open pull request. Never edit
the journal manually while the worker is running.

The journal is replaced atomically: the worker writes `journal.json.tmp`,
syncs it, renames it over `journal.json` and syncs the directory. When the
host refuses a journal read or write, the failure names the step, the I/O
error kind and the OS error code, for example `could not open the recovery
journal's temporary file journal.json.tmp: permission denied (os error 13)`,
and the `run_failed` step carries them as `operation`, `step`,
`io_error_kind`, `os_error_code`, `transient`, `attempts` and `checkpoint`
with `classification: infrastructure`. No path and none of the operating
system's own message text is reported.

What `journal.json` holds after a failed write is reported as `checkpoint`.
It follows from every attempt of that write and from the writes before it,
not from the step the last attempt stopped at; `step`, `io_error_kind` and
`os_error_code` are the last attempt's.

- `previous_kept`: no attempt got past the rename (each stopped at
  `create_directory`, `open_temporary`, `write_temporary`, `sync_temporary`
  or `replace`), and no earlier write is unconfirmed. The file holds the last
  checkpoint that was saved.
- `replaced_unconfirmed`: at least one attempt renamed the new checkpoint
  over the file and failed at `sync_directory`, and no later attempt
  completed. The file holds the new checkpoint, but the host did not confirm
  that it is durable, so after a crash or power loss it may hold the new
  checkpoint or the one before it. This is reported even when the last
  attempt stopped before the rename.
- `previous_unconfirmed`: no attempt of this write got past the rename, but
  an earlier write of the same run was left `replaced_unconfirmed` and no
  write completed since. The file holds that earlier write, unconfirmed.

A write that completes confirms the file and clears this. The worker keeps
the fact in memory for the life of the run's process, not across a restart.

Whether the write is tried again depends on the error:

- A transient refusal (an interrupted or timed-out call, a busy resource, no
  free file descriptor: `EINTR`, `EAGAIN`, `EBUSY`, `ETIMEDOUT`, `ENFILE`,
  `EMFILE`) is tried again, three times in all with pauses of 25 ms and
  100 ms. If it outlasts them the run ends as a retryable infrastructure
  failure and the ticket returns to todo.
- Every other refusal (`EACCES`, `ENOSPC`, `EROFS`, `EIO`, a symbolic link in
  place of `journal.json.tmp`, and any error not listed above) is not tried
  again. The run ends blocked as an infrastructure failure: repair the
  worker's workspace directory (permissions, free space, mount), then run the
  ticket again.

Neither is counted as a code failure or spent as a coding agent attempt, and
neither is reported as success.

When a run ends unsuccessfully the worker asks the executor to stop its
sandbox and journals the answer. The journal says `retained` only after the
executor confirmed the stop. The worker log tells the cases apart:

- `could not stop sandbox <id>: … It is not confirmed stopped or kept; check
  it on the worker`: the stop failed, and the sandbox may still be running.
  The worker tries to journal `retain_failed`.
- `sandbox <id> is stopped and kept, and the recovery journal could not
  record that: … The journal holds the state before it`: the sandbox is
  stopped, and no attempt to write `retained` got past the rename
  (`checkpoint: previous_kept` above). The journal does not say `retained`,
  so a later run cannot take the sandbox over from it as it is.
- `sandbox <id> is stopped and kept. The recovery journal holds the
  `retained` record, but the host did not confirm it is durable: …`: an
  attempt renamed the record into place and failed at `sync_directory`
  (`replaced_unconfirmed`). The record is in the
  file and a later run can read it, but after a crash or power loss the
  journal may hold that record or the state before it.
- `… could not record that: … The journal holds an earlier write that the
  host did not confirm is durable`: the write of `retained` was not made,
  and the file holds an earlier unconfirmed write (`previous_unconfirmed`).
- The same endings follow `sandbox <id> was not stopped` when the stop
  failed and the write of `retain_failed` failed as well.

Which ending is logged follows the `checkpoint` rules above, across every
attempt of the record.

None of these replaces the error the run ended with.

A run whose journal cannot be opened or written while it is being prepared
has its terminal update attempted anyway, with the same details, without
writing a journal. That update is kept nowhere locally: it reaches RustGrid
only while the run still holds its lease and RustGrid answers. If it does
not, the run ends when its lease expires.

Publication also reconciles concurrent updates to the generated remote branch.
If the remote is ahead of the agent commit, the local branch fast-forwards. If
the histories diverge, the coordinator rebases the runner-owned commit onto the
fetched remote head, reruns all quality gates, atomically checkpoints the new
commit, and retries a normal push up to three times. A conflict aborts the
rebase and retains the clean pre-rebase workspace for a human-assisted retry.

GitHub-side failures during publication are retried. Every GitHub-facing step
(push and fetch against `origin`, pull-request lookup and creation) classifies
its error: HTTP 5xx, 429, 403 with a rate-limit message, connection resets,
timeouts, DNS failures, and Git server faults such as `fatal error in
commit_refs_rules`, `Internal Server Error`, `RPC failed`, or `early EOF` are
transient; 401, other 403s, 404, 422, non-fast-forward, and protected-branch or
ruleset rejections fail immediately. Transient errors wait 5 s, doubling with
jitter to at most 2 minutes per wait and 10 minutes per step, honouring
`Retry-After` and `x-ratelimit-reset`. Each retry is logged as a run step
("GitHub unavailable, retrying in 40 s (attempt 3)"), and every push attempt
first re-reads the remote branch head, so a push GitHub applied but answered
with an error is not repeated. When retries run out, the run fails with "GitHub
was unavailable while publishing: …", returns the ticket to todo, and keeps the
workspace and its commit checkpoint; a re-run adopts it and only publishes.
Required-workflow polling treats a transient GitHub error as a missed poll.

Every failed run's `PATCH /agent-runs/{run_id}` sets `metadata.failure_kind`:
`external_service_unavailable` (with `metadata.external_service: "github"`)
for a GitHub outage, `merge_conflict` (with `metadata.conflicted_files`) for a
conflict with the base branch the agent could not resolve, `human_intervention`
for architecture escalations and other human hand-offs, `resource_limit` for the
workspace size limit, `ci_needs_attention` when an open pull request's required
check needs a person (see the CI repair section below), and `other` otherwise.

A run that ends failed or cancelled never leaves its ticket in a stage status.
The terminal ticket update re-reads the ticket; if it shows
`quality_gate_running` or `pr_opened`, it goes back, with `If-Match`, to the
status it had when the run started, or `in_progress` when that is unknown or was
itself a stage status. Any other ticket moves to `blocked` or `todo` as before.

Publication also fetches the manifest-selected remote base branch immediately
before every initial or CI-repair push and rebases the complete agent commit
range when the base advanced. If the agent branch already exists, the rewritten
history is pushed only with an exact force-with-lease for the previously
observed SHA. A stale lease is a concurrency signal and must not be bypassed
with an unconditional force push.

When that rebase conflicts, the worker keeps the rebase in progress and starts
a focused agent session in the same workspace. The prompt lists the conflicted
files and the base commits that touched them (`git log --oneline
<merge-base>..origin/<base> -- <files>`), and asks the agent to keep both
sides' intent: keep both appended entries, and renumber a colliding migration
after the base's highest migration, updating checksums. The agent may change
nothing else except what the resolution needs, such as renumbered migrations,
checksums or regenerated snapshots, and must not continue, abort or commit the
rebase itself. Once no conflict markers remain, the worker stages the tree,
continues the rebase, re-runs every quality gate and publishes as usual. Each
attempt is a run step ("Resolving conflicts with main in
docs/api_changelog.md"); a run gets at most two attempts, within its usual
timeout. If the agent gives up, markers remain, the attempts run out, or the
gates fail after the resolution, the worker aborts any rebase in progress and
keeps the workspace and commits. The run fails with `failure_kind:
merge_conflict` and a short message such as "This change conflicts with newer
changes on main in docs/api_changelog.md and migrations/checksums.sha256. Run
the ticket again to retry, or resolve the conflict on the branch." Git's full
output is only in the `*_conflict_unresolved` step's details, never in the
message.

When the repository declares its own full local gate, the worker runs it as the
last required quality gate, after the manifest's gates and after any conflict
resolution, so a branch the repository's CI would reject is not published. The
worker recognises a `verify` package script (run with npm, pnpm or yarn
according to the lockfile) and a `cargo xtask ci-gate` task (an `xtask` alias in
`.cargo/config.toml` and an xtask that handles `ci-gate`). A manifest gate that
already runs the same command, for example the CI policy RustGrid derives from
the architecture contract, is not repeated. Its failures go to the same repair
sessions as any gate. When its output reports parts skipped because the sandbox
lacks a service, such as Postgres for integration tests, the pull request
description lists them.

### The backend gate's tools and Postgres

When the repository gate is `cargo xtask ci-gate`, the worker prepares the
sandbox the way the repository's CI does before each run of the gate:

- it installs `cargo-nextest`, `cargo-llvm-cov`, `cargo-deny` and
  `cargo-machete` at the `CARGO_*_VERSION` that
  `.github/workflows/ci-quality-gate.yml` pins at the base commit, from each
  tool's own Linux release archive, and refuses any download, or cached
  archive on every use, whose SHA-256 is not the workflow's `CARGO_*_SHA256`.
  The pins come from a copy of that workflow the worker takes from the base
  commit right after cloning, before the agent runs, and keeps beside the
  clone. Nothing is read from the clone again later: its refs, replacements
  and object store are the agent's to change. A workflow `CARGO_*_URL` is
  ignored. When the workflow pins no build for the sandbox's architecture,
  `cargo-machete` (which publishes no aarch64 build) is built instead with
  `cargo install cargo-machete --locked --version <CARGO_MACHETE_VERSION>`
  outside the repository, and cached with its SHA-256 like `sqlx-cli`; the
  other tools are reported as unprepared. A gate that fails only on the check
  of a tool that could not be prepared is not sent to repair: the run is
  delivered, and its summary names the tool, the reason and the skipped check,
  which CI still runs;
- it installs `sqlx-cli` at the version the workflow installs
  (`SQLX_CLI_VERSION`, or the version on its `cargo install sqlx-cli` line),
  building it outside the repository so its `.cargo/config.toml` does not
  apply, and recording the SHA-256s of the built binaries so a cached build
  is used only while it still matches them;
- when the workflow runs a Postgres service from the official `postgres` image
  or an image pinned by digest, it starts a disposable container of that image
  with Docker under a name of its own on a random loopback port, runs
  `cargo sqlx migrate run --source <dir>` with the workflow's `--source`
  (`migrations` by default), and sets `TEST_DATABASE_URL`, `DATABASE_URL` and
  `TEST_DB_PER_PROCESS=1` for the gate. The port is read only from a marker
  line the start script prints, so `docker pull` output is never mistaken
  for it. The container is removed after each run
  of the gate, also when the gate errors or the run is cancelled.
  Where Docker is not installed or its daemon does not answer, as on
  RustGrid-hosted VMs, the worker runs the image tag's major version natively
  instead: only `/usr/lib/postgresql/<major>/bin` (where Debian, Ubuntu and
  PGDG packages install it, root-owned) is used, never a `pg_ctl` found on
  `PATH`, and the server must report that major version. It runs as the
  user the gate runs as, from a 0700 directory of its own under `$TMPDIR`
  (`/tmp` by default), with password (SCRAM) logins, listening on
  `127.0.0.1` only, on a random port, with no Unix socket; it is stopped and
  its directory removed when the container would be. The step's
  `postgres_server` names what ran: `docker <image>`, or the native server's
  `postgres --version`. A native server matches the pinned image's major
  version, not its exact build: the image digest pins the build only where
  Docker runs it. An image pinned by digest with no version in its tag runs
  only in Docker;
- it sets CI's `NEXTEST_TEST_THREADS=4`, `NEXTEST_PROFILE=ci` and
  `TEST_DB_MAX_CONNECTIONS=20`.
- it gets the workflow's top-level `env:`, as CI's jobs do: its Cargo
  build settings (CI turns debug info off because full debug symbols make
  linking the test binaries run out of memory) and the configuration the
  tests rely on, such as `HTTP_BODY_LIMIT_BYTES` (the server's default is
  1 KiB). Job-level and service `env:` blocks are not read. The worker never
  takes from the workflow the variables it sets itself (`DATABASE_URL`,
  `TEST_DATABASE_URL`, `TEST_DB_PER_PROCESS`, `CARGO_TARGET_DIR`,
  `CARGO_TERM_COLOR`, the nextest settings), nor any that choose which
  programs run (`PATH`, `HOME`, `LD_*`, `DYLD_*`, `RUSTUP_*`, `GIT_*`,
  `GITHUB_*`, `CARGO_HOME`, `CARGO_TARGET_*`, registry and network settings,
  or any name containing `RUSTFLAGS`, `RUSTC`, `LINKER`, `RUNNER` or
  `WRAPPER`), nor values with a `${{ }}` expression, `$(…)`, a backtick or a
  line break.

The versions always come from the repository's base branch, never from the
worker. Tools are cached per version and checksum: in the sandbox's home
directory, and for host-run executors in a worker-owned cache per repository,
`<workspace_root>/.cache/rustgrid-gate-tools/<owner>/<name>`, outside every
run clone and re-verified on each use. In a sandbox the tools go into its
Cargo `bin` directory; on a host-run executor into the run's own
`<workspace>/gate-tools/bin`, which the migrations and the gate get first on
`PATH`, never the operator's `~/.cargo/bin`. On `disposable_vm` that `PATH`
is set inside the run user's shell, since sudo's `secure_path` would replace
it. The cache and `bin` directories are writable only by the worker, except
on `disposable_vm`, where the worker's group (the run user's) can write them
too. The gate itself is not told where the cache is.

On `disposable_vm` the worker clones and writes the repository as its own
user, and every gate runs as the run user, which edits those files through
the shared group but cannot set their times. Before each gate the run user
therefore takes over every regular file outside `.git` and `target` that it
does not own: it copies the file (content, mode and times kept) to a
temporary sibling that `mktemp` creates exclusively, and renames the copy
over it. No existing file is overwritten, and a failed step removes only the
temporary file it created. Without that, `cargo sqlx prepare`'s minimal
recompile fails to set `src/lib.rs`'s mtime, cleans the whole target
directory and rebuilds the workspace from scratch. A file it cannot take
over is a fault of the VM's setup, not of the change: a failed
`worktree_ownership` step (`classification: infrastructure`) ends the run
as an infrastructure failure, without running the gate or spending a
repair attempt on it.

Every preparation step and every attempt of the gate ends before the run's own
deadline, less two minutes for reporting and cleanup. A step that no longer
fits is reported as not prepared, and a gate that no longer fits as not run,
instead of the run timing out mid-gate. A preparation step starts only with
its whole limit left, or ten minutes when its limit is longer. In a Docker
Sandbox, a preparation step that times out or is cancelled stops the run,
since the sandbox is stopped with it; on `local` and `disposable_vm` a
timeout only leaves that part not prepared, and cancellation stops the run.
`sqlx-cli` gets 30 minutes to build. Once the repository gate has failed in a
run, a later attempt it has no time left for fails the run instead of being
reported as not run, a later attempt that fails for want of a tool or
database is not excused as unavailable either, and each agent session gets
only the run's time left.

Migrations that fail on the fresh database are the change's failure and block
the run like a failing gate. Any other part that cannot be prepared (a missing
or malformed pin, a checksum mismatch, a failed download, no Docker) does not
stop the run. The gate runs without it, failures caused by a missing tool or
database the worker did not provide are reported instead of blocking, as for
any repository gate the sandbox cannot run, unless the output also reports a
real failure, and the pull request description names the part and why, for
example "cargo-deny 0.18.2 was not prepared (its download did not match the
SHA-256 in .github/workflows/ci-quality-gate.yml, so it was refused)". Release
archives are published for one CPU architecture per checksum, so on a host
whose sandboxes are not the architecture the workflow pins, such as Apple
silicon, the prebuilt tools are refused this way.

Cost:

- **Time.** The gate itself takes 20–30 minutes for the backend, so it gets its
  own 45-minute timeout, never more than the run's own timeout. Installing the
  tools takes a few minutes the first time in a sandbox (building `sqlx-cli`
  is the slowest part, up to 15 minutes), and Postgres starts in seconds.
- **Disk.** The gate builds the workspace for tests and again with coverage
  instrumentation, so the worker prepares it only when `max_workspace_bytes` is
  at least 20 GiB (`21474836480`); below that it reports the gate as
  unprepared. The tools add about 200 MiB per version to the cache, and the
  Postgres image a few hundred MiB in the sandbox.

To turn it off on a worker, set `"provision_gate_tools": false` in its
configuration and restart it. The gate then runs without the tools and
Postgres, as the worker reports.

Required validation is iterative. Local quality gates collect all required
failures before returning normalized summaries and bounded excerpts to a new
compact Codex repair session, with three total validation attempts. Complete
gate output remains in the audit record. Successful gates are keyed by command
and source-tree hash so an unchanged repair cycle cannot execute them twice.
Successful focused-validation commands observed in the Codex event stream are
also associated with the current source-tree hash. A later code edit
invalidates that completion evidence; edits to documentation-only paths
(`.md`, `.mdx` and `.adoc` files, and files named `LICENSE`, `LICENSE.txt`,
`COPYING` or `COPYING.txt`) do not. Other `.txt` files count as code. Budget, ownership,
idle, and incomplete-completion restarts receive a compact ticket-and-diff
handoff instead of an empty continuation instruction or replayed tool history.
Once a pull request exists, a failed required GitHub workflow starts
up to three CI repair iterations. The worker fetches failed job and step details
and bounded log tails, asks Codex to repair the retained workspace, reruns local
gates, commits the repair, pushes the existing branch, and waits on the new SHA.
If the final attempt still fails, the ticket is marked blocked and the sandbox
is retained for human inspection. Workflow timeouts, cancellation, and lease
loss do not masquerade as code-repair iterations.

Only a real failure, a job that ran and failed with a log, starts a repair. A
required workflow whose failed jobs were `cancelled`, `timed_out`,
`startup_failure` or `stale`, or failed without a log (an empty log, or 404/410
from GitHub's job-log endpoint), is an infrastructure failure: no agent session
starts. The run's GitHub token only reads Actions (`actions: read`), so the
worker does not rerun the workflow itself. It asks RustGrid to, with
`POST /api/v1/agent-runs/{run_id}/ci-reruns` and the body
`{"workflow_run_id": <id>, "head_sha": "<commit>"}`, authenticated as the
worker. Before asking, it checks that the pull request's head is still the
commit and that the workflow run belongs to the worker's branch in this
repository, not a fork. RustGrid checks again and reruns the failed jobs.

- `202`: the worker waits for the workflow run's new attempt. If it passes, the
  run continues. If it fails with a real failure (a log and conclusion
  `failure`), the coding agent repairs it, within the usual three CI repair
  attempts. If it fails again for an infrastructure reason, or no new attempt
  appears within five minutes, or the wait times out while only the rerun is
  open, the run stops for a person.
- `409 ci_rerun_already_requested`: treated as already rerun. RustGrid records
  one rerun per commit, which keeps the "once per commit" rule across worker
  restarts. Within a run, the worker also records each rerun by commit and
  workflow run, and treats a workflow run at `run_attempt` 2 or later on its own
  commit as already rerun.
- `409 ci_rerun_stale_head`, or a pull request head that the worker sees has
  moved: the worker stops waiting on the old commit and the run stops for a
  person, who reviews the pull request at its new head.
- Any other `409` (`ci_rerun_not_applicable`, `ci_rerun_failed`,
  `ci_rerun_unavailable`), `403`, `404` or another `4xx`: the run stops for a
  person, with a message that names the check and RustGrid's answer.
- `503`, `429`, another `5xx`, a response marked `retryable`, or a network
  error: no decision. The worker asks again on its next poll and does not count
  it as the rerun.

The backend rerun needs a RustGrid with RUSTGRID-87. An older RustGrid answers
`404`, so a cancelled or never-started required check goes straight to a
person. It is never rerun in a loop or reported as a code failure.

Stopping for a person over CI keeps the pull request open and attached, and
moves the ticket to `awaiting_review` with a "needs attention" comment
(`failure_kind: ci_needs_attention`) instead of `blocked`.

A CI repair session ends as "no change needed" only when the agent changes
nothing and writes the explicit `RUSTGRID_CI_REPAIR: NO_CHANGE_NEEDED` line; the
repair prompt asks for it. A plain `RUSTGRID_IMPLEMENTATION_COMPLETE: YES` with
an empty diff is not enough. It goes through the usual evidence checks, the
completion restart and the remaining repair attempts. A repair is only started
for a real failure, so when the agent declares no change needed for one, the
run ends `blocked` (`failure_kind: human_intervention`), with a message that the
agent changed nothing for a failing check.

After a process restart, the worker first lists actively leased runs assigned to
its worker ID across every project in the tenant and resumes up to its configured
concurrency before consuming new queue entries. Run cancellation is isolated:
losing one lease stops only that run, while the worker and its other active runs
continue heartbeating.

Lease loss is fail-closed: local execution is cancelled and no terminal ticket
or run update is attempted. The control plane decides whether to requeue or
reassign the run.

SIGTERM requests a drain, stops new claims, and waits for active runs. SIGINT
requests immediate cancellation and terminates the complete Unix child process
group. Captured output is bounded by
`max_command_output_bytes`; the recovery journal retains the terminal diagnostic.

## Upgrade and rollback

1. Drain the worker by stopping new claims.
2. Allow the current run to finish or cancel it explicitly.
3. Replace the binary with the tagged release artifact; verify its published
   SHA-256 checksum and GitHub artifact attestation, and retain the SPDX SBOM.
4. Run `rustgrid-agent status`.
5. Start `serve` and confirm registration, heartbeat, and an empty claim poll.

Manifest version `2` is the current compatibility boundary. A worker refuses
unknown manifest versions. Roll back to the previous binary if registration or
manifest retrieval fails after an upgrade; retained workspaces remain available.

The worker advertises configured concurrency on every heartbeat, consumes the
durable queue stream with replay, and falls back to bounded polling only while
the stream is unavailable. Claimed runs use only the snapshotted server policy
and finish in `awaiting_review` after publishing the pull request.
