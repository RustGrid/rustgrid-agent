# Tracing Claude Code IDE sessions

`rustgrid-agent trace` records what Claude Code does in a person's IDE on the
RustGrid ticket they are working on: the same trace an agent run leaves, so
the ticket shows what changed and how.

It needs RustGrid with interactive runs (`POST /api/v1/agent-runs/interactive`)
and `rustgrid-agent` 1.6.1 or later.

## Set up

```sh
brew install RustGrid/tap/rustgrid-agent
rustgrid-agent trace install
```

`trace install`:
- writes the Claude Code hooks for the binary's real location into **managed
  settings**, which users cannot override. That file is shared by everyone on
  the computer, so `sudo` asks for your password for that one step;
- merges with any settings already there, adding or replacing only its own
  hooks;
- installs the `/rustgrid-link` command;
- signs the computer in to RustGrid if it isn't yet;
- asks once for your RustGrid API key, without echoing it, so Claude can call
  RustGrid for you (press Enter to skip);
- runs `trace status` to check that it all works.

Restart Claude Code afterwards.

| Command | What it does |
|---|---|
| `rustgrid-agent trace status` | Shows whether sessions are traced, where the hooks are, whether RustGrid answers, which ticket the current branch names, and the last traced session. |
| `rustgrid-agent trace check` | Checks the ticket linked in this folder for architect decisions, ticket changes and comments now, updates `architecture.md` and `ticket.md`, and prints what changed. `--session <id>` picks another session. |
| `rustgrid-agent trace install --user` | Writes the hooks into your own `~/.claude/settings.json` instead, without sudo. Good for trying it out, but you can remove them. |
| `rustgrid-agent trace uninstall` | Removes exactly what `install` added. |

## Letting Claude call RustGrid

Claude Code never needs your RustGrid API key in the chat or in an exported
variable. `trace install` asks for it once and stores it in the OS keychain;
`rustgrid-agent api-key set` stores or replaces it later.

`/rustgrid-link` tells Claude to call the API with
`rustgrid-agent api <METHOD> <PATH>` (for example
`rustgrid-agent api GET /tickets/ADD-354`). The command reads the key from the
OS keychain, signs the request in its own process, and prints only the
redacted response, so the key never reaches the session's transcript or the
trace. If no key is stored when you link, Claude says so when it confirms the
link and gives you the one command to run; it never asks for the key itself.
The hook has no terminal, so it cannot ask for the key directly. `trace status`
shows whether a key is stored.

Updates to versioned resources, such as assigning a ticket or changing its
status, must carry the version they were read at. Claude is told to add
`--if-match-from`, which reads that path first and sends its `ETag` as
`If-Match`:

```sh
rustgrid-agent api POST /tickets/ADD-354/assign --input body.json --if-match-from /tickets/ADD-354
rustgrid-agent api PATCH /tickets/ADD-354 --input status.json --if-match-from /tickets/ADD-354
```

If the ticket changed in between, RustGrid answers 412 and the command exits
with a `conflict:` error instead of retrying, so Claude re-reads the ticket
and decides again.

## What is recorded

**On the run's timeline:**
- every prompt;
- Claude's replies;
- activity steps ("Searching relevant source files", "Updating implementation",
  "Running focused validation");
- each command, with its exit code and the first 1,500 characters of its output;
- edited file paths;
- the tools Claude used and what they acted on;
- each model call's token usage, priced by RustGrid;
- pull requests Claude Code opened. One is also attached to the ticket when
  it is the ticket's work: its branch carries the ticket key, as the branch
  linking moves the session to does. Other pull requests, such as a helper
  PR from another branch, stay on the run only, so merging them never moves
  the ticket. RustGrid itself ignores a link whose repository isn't bound to
  the ticket's project.

**On the ticket**, when the session ends, one summary comment:
- prompt count, duration, model and cost;
- branch, commits, files changed and the pull request.

**Never sent:** file contents, full command output, thinking, images, and
Claude Code's own system messages.

Text is redacted on the developer's machine before upload, and again by
RustGrid. Redaction covers:
- RustGrid, OpenAI, Anthropic, GitHub, DigitalOcean, Stripe and Slack tokens;
- AWS keys;
- private keys;
- bearer tokens and JWTs;
- passwords in connection URLs;
- `.env`-style secret assignments.

The cases live in `src/trace/redaction_cases.json`, an identical copy of
RustGrid's.

## How it works

Claude Code runs `rustgrid-agent trace hook <event>` for `SessionStart`,
`UserPromptSubmit`, `PreToolUse` (file edits only), `PostToolUse`, `Stop` and
`SessionEnd`.

- **The hook stays fast.** It records the session in `~/.rustgrid/trace`
  (private to the user) and returns at once. It starts a detached
  `rustgrid-agent trace flush`, which reads the session transcript from where it
  last stopped and uploads what is new.
- **Offline is fine.** If RustGrid is unreachable, nothing is lost: the
  transcript offset is only saved once its lines are uploaded, and the next hook
  retries.
- **Linking a ticket:**
  - **Every new conversation starts unlinked.** A new Claude Code chat, or
    `/clear`, has no ticket, even on a branch named after one. Type
    `/rustgrid-link ADD-354`: the hook validates the key with RustGrid and
    links the session. `/clear` in a linked session ends that ticket's run,
    with its summary comment, at the point of the clear. A resumed (`--resume`,
    `--continue`) or compacted conversation keeps its link.
  - **Ticket branch:** linking also puts the repository on a branch
    named after the ticket (`agent/add-354-<title>`), so the session's work
    never lands on a branch belonging to something else. A branch that already
    names the ticket is kept, an existing `agent/add-354-<title>` branch is
    reused, and otherwise a new one is created from the current commit, with
    uncommitted changes carried over. If git refuses the switch (for example,
    local changes the other branch would overwrite), the session stays linked
    on its current branch and Claude tells you how to switch. RustGrid
    records the branch the session was on when it was linked.
  - **Branch prefix:** ticket branches start with `agent/` unless Git config
    sets `rustgrid.branchPrefix`. Set it per repository
    (`git config rustgrid.branchPrefix rustgrid` gives
    `rustgrid/add-354-<title>`) or for every repository with `--global`.
    Cloud runs use the same setting. Titles are cut at the last whole word
    within 48 characters.
  - **Ticket content:** `/rustgrid-link` also gives Claude the ticket's title,
    type, status, priority and description, so the session starts from the
    whole ticket. The ticket is written to
    `.git/rustgrid-agent/tickets/<KEY>/ticket.md` in the repository, which git
    never commits (`~/.rustgrid/tickets/<KEY>/` outside a repository). Its
    attachments download in the background to the `attachments` folder next
    to it: at most 50 files, 25 MB each and 100 MB in total. Files flagged by
    the virus scan are skipped, and each file is checked against its SHA-256
    before it appears. Claude gets each file's path and reads the ones it
    needs. If the ticket's content can't be loaded within the hook's time
    limit, the session is still linked and Claude says so. A download problem
    is kept in `attachments.error` in the same folder. Sessions linked from
    the branch name by older versions are still traced, but their
    content is not loaded.
  - **Architecture contract:** when the project defines one, the session
    works under it like any other run. RustGrid pins the run to the version
    current when the session starts, and the link writes it to
    `architecture.md` next to `ticket.md`, with the plan check Claude follows
    before changing code. Claude gets the Block and Ask guardrails and the
    protected paths inline. When Claude cannot stay inside the ticket's
    boundaries, or the work needs an `ask` guardrail approved (such as a new
    dependency under `scope.dependencies`), it ends its reply with the
    escalation lines from the plan check, and the hook raises the escalation
    for an architect on the run, guardrails in `guardrail_ids` (RustGrid API
    3.20.0). The decision reaches the session with a later prompt through the
    live updates below. An escalation that could not be raised is kept in
    `architecture.error`, and the next prompt tells Claude why, so it says
    plainly that no architect was asked; for example a RustGrid from before
    3.20.0 refuses guardrail escalations.
  - **Protected paths:** before Claude edits a file (`Edit`, `Write`,
    `MultiEdit`, `NotebookEdit`), the `PreToolUse` hook checks it against the
    contract the link wrote. An edit to a `read_only` path is blocked. An edit
    to an `ask` path is blocked until an architect approves an escalation for
    its boundary; Claude is told to raise one. The next prompt picks up the
    decision through the live updates below. The ticket's declared boundaries are not
    enforced here, because the person steers the session. The check reads only
    local files and lets the edit through on any problem. It does not see
    shell commands, so a `Bash` write is not blocked; the runner and review
    remain the authority. Installs from before this hook keep tracing, and
    `trace status` asks for `trace install` to add it.
  - **Live updates:** on every prompt, the hook asks RustGrid what changed on
    the run's ticket since the last prompt
    (`GET /api/v1/agent-runs/{run_id}/updates`, RustGrid API 2.3.0), giving it
    3 seconds per request. When an architect decided one of the ticket's
    escalations, a new escalation was raised, or the ticket's title, status or
    description changed, it rewrites `architecture.md` and `ticket.md` and
    Claude tells you in plain terms, for example "Architect approved
    protected-1,3,4,5,6 for RUSTGRID-33: Add it to core." A comment written
    or edited on the ticket after the link reaches Claude as steering for the
    work, quoted up to 2,000 characters. Claude tells you about it and takes
    it into account, but your prompts come first: when a comment conflicts
    with what you asked, Claude asks you which to follow. Comments from
    before the link are the ticket's history and are not repeated. A new contract
    version is announced but not loaded: the session stays on the version it
    was linked under until a new conversation links again. If RustGrid can't
    be reached, the session carries on with the copy it already has and
    Claude says so once, not on every prompt. `trace check` runs the same
    check by hand; what it finds reaches Claude with the next prompt.
  - **L1 assisted execution:** see [below](#l1-assisted-execution). Today
    nothing changes for a session in an L1 project: it is traced as
    described here.
  - **Unlinked:** until a session is linked, the hook blocks prompts with
    instructions. It also blocks prompts until the computer is signed in.
  - **Relinking:** linking another ticket mid-session ends the first ticket's
    run, with its summary comment, and traces the rest of the session on the new
    ticket.
- **Ending a session:** when it ends, the run closes and RustGrid posts the
  summary.
  - **Pull request:** a pull request is the session's result. When the turn
    that opened one finishes, the run closes with its summary, the pull request
    attached. A later prompt reopens the run, which closes again only when it
    opens another pull request.
  - **New conversation:** the IDE's **+** (new conversation) button starts a
    session without ending the previous one. When a session starts, the run of
    a session in the same folder closes once that session has waited 30
    seconds with no turn running. A session anywhere closes after 30 minutes
    without activity.
  - **Used again:** if a closed session gets another prompt (another tab, or a
    resumed conversation), its run reopens on the same ticket.
  - **Never reported:** RustGrid closes a run after two hours without activity.

## L1 assisted execution

In a project at autonomy level L1 (RustGrid API 3.37.0), a person owns the
objective and every decision. They give one instruction, the run performs or
recommends one action, reports the result with its evidence, and hands control
back. That is one **cycle** on the run.

RustGrid splits a cycle between two principals:

| Step | Call | Who RustGrid accepts |
|---|---|---|
| Instruct | `POST /api/v1/agent-runs/{run_id}/l1-cycles` (`instruction`, `mode`) | A person's signed-in session. An API key or a worker credential gets `403 l1_person_required`. |
| Declare the one action | `POST …/l1-cycles/{cycle_id}/action` | The run's worker credential |
| Ask instead of acting | `POST …/l1-cycles/{cycle_id}/clarification` | The run's worker credential |
| Report the result | `POST …/l1-cycles/{cycle_id}/result` | The run's worker credential |
| Hand control back | `POST …/l1-cycles/{cycle_id}/close` (no body) | The run's worker credential |
| Confirm or decline a held action | `POST …/l1-cycles/{cycle_id}/confirm`, `…/decline` | A person's signed-in session holding the action's permission |

**Not working yet: no cycle is opened from the IDE.** `rustgrid-agent` holds
two credentials: the worker credential from `rustgrid-agent login`, which the
hooks and the flush use, and the personal API key from `rustgrid-agent api-key
set`, which `rustgrid-agent api` uses. RustGrid accepts neither as a person,
so `rustgrid-agent` does not open cycles, and never confirms or declines an
action. How a person's instruction reaches the session is not decided. Until
it is, no turn is tied to a cycle, nothing below runs, and a session in an L1
project is traced like any other.

What is built is the worker's half. For a turn tied to a cycle, when the turn
ends (Claude Code's `Stop`, the next prompt, the session's end, or an unlink),
the flush reports it with the worker credential:

1. **The action** (`ReportL1ActionRequest`). A cycle carries exactly one
   action, so the flush declares the most consequential thing the transcript
   shows the turn did, and counts the rest in `action_summary`:

   | The turn | `action_kind` | `action_class` |
   |---|---|---|
   | only answered, read, searched, used the web, or ran `rustgrid-agent api GET` | `inspect` | `read` |
   | ran a shell command, another local tool, or a subagent | `command` | `analyse` |
   | changed files | `file_change` | `write_code` |
   | ran `rustgrid-agent api POST …/comments` | `ticket_comment` | `write_ticket` |
   | ran `git push` | `publish_to_git` | `write_code` |
   | opened a pull request | `pull_request` | `write_code` |
   | called an MCP tool | none | `write_external` |
   | merged a pull request, or published a release or a package | none | `privileged` |
   | made any other `rustgrid-agent api` write | `objective_change` | `objective_changing` |

   Where the transcript cannot tell two classes apart, the stricter one is
   declared. A subagent's own tool calls are not in the transcript.
2. **The result** (`ReportL1ResultRequest`), when RustGrid answers the action
   with the cycle `executing` or `recommending`:
   - `termination_reason`, from the status line Claude ended its reply with
     (`RUSTGRID_AGENT_STATUS: COMPLETED | BLOCKED | ESCALATE |
     NEEDS_CLARIFICATION`): `completed` (`recommended_only` for a
     recommendation), `blocked`, `escalated`. A turn that was interrupted, or
     ended without a status line, is reported `failed` with that as its
     summary; it is never claimed `completed`. `cancelled` and `declined` are
     a person's and are never sent;
   - `outcome_summary`, from `RUSTGRID_RESULT` or else the reply without its
     status lines;
   - `evidence`: changed files, pull requests, and the command, tool and reply
     events already on the run's timeline (their idempotency keys);
   - `next_recommendation`, from `RUSTGRID_NEXT_STEP`.
3. **The handoff:** `close`, once the cycle is `reported`.

A turn that ended `NEEDS_CLARIFICATION` and did nothing but read sends its
question to `clarification` instead of an action, then closes.

RustGrid answers each of these calls again with the stored cycle when it is
repeated, so a flush that failed half-way sends them again without a second
report.

When RustGrid does not take the report:

| RustGrid answers | What happens |
|---|---|
| The action with the cycle `awaiting_confirmation` | No result and no close are sent. The flush reports once that the cycle waits for a person to confirm in RustGrid, and that its turn already ran. |
| The action with the cycle already `reported` (`escalated`, `rejected_unauthorized`) | The cycle is closed; RustGrid's reason stands. |
| A `4xx` with an `l1_…` code, such as `l1_worker_required`, `l1_cycle_worker_mismatch`, `l1_cycle_second_action`, `l1_clarification_after_action`, `l1_cycle_not_acting` or `l1_evidence_required` | A refusal. Nothing more is sent for that cycle, and the flush reports it once with RustGrid's status, code and message. |
| Anything else, such as `404`, a `403` without an L1 code, or `5xx` | An error, not a refusal. The cycle stays unreported and the next flush tries again. |

These reach `trace status` through the upload problem described under
[Troubleshooting](#troubleshooting).

Known gap in the worker's half: the action is declared after the turn, from
what the turn did. RustGrid expects it before the action runs, so that a
`write_ticket` or `write_code` action can wait for a person's confirmation.
Declaring first needs a hook before every tool call, which is not built.

## Rolling it out to a team

Have your device management tool (Jamf, Intune, …) run, as root:

```sh
brew install RustGrid/tap/rustgrid-agent   # or install the release binary
rustgrid-agent trace install --no-login
```

This writes the managed hooks for everyone on the computer. Each person signs
in once: Claude Code tells them to run `rustgrid-agent login` before their first
prompt.

To also stop people adding their own hooks, set `"allowManagedHooksOnly": true`
in the same managed settings file. The file is at
`/Library/Application Support/ClaudeCode/managed-settings.json` on macOS and
`/etc/claude-code/managed-settings.json` on Linux. The reference copy is
[`packaging/claude-code/managed-settings.json`](../packaging/claude-code/managed-settings.json).

Before relying on it, confirm on a test machine that a user's own
`disableAllHooks` does not disable the managed hooks with your Claude Code
version. `trace status` warns when a user has set it.

## Troubleshooting

- **Problem log:** tracing problems never block a prompt. They are printed by
  the hook as `[rustgrid trace] …`, which Claude Code shows in its hook output.
- **Status:** `rustgrid-agent trace status` is the first thing to run. It shows
  the last upload problem of the latest session.
- **Upload problems:** uploads run in the background, so their last problem is
  kept in `~/.rustgrid/trace/<session-id>.error` until an upload succeeds.
- **Signed in again:** a run belongs to the worker that started it. After
  `rustgrid-agent login` signs the computer in as a new worker, RustGrid
  refuses uploads to runs the earlier sign-in started. Telemetry it refuses is
  skipped, and the rest of the run still uploads. If RustGrid refuses the run's
  prompts and replies too, the session stops uploading to that run instead of
  retrying, and `trace status` says so. New sessions are traced normally.
- **Session state:** each session's state is in `~/.rustgrid/trace/<session-id>.json`.
  Deleting it makes the next flush re-upload the session; RustGrid ignores
  events it already has.
