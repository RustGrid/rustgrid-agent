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

A small body can be given on the command line instead of in a file, in single
quotes so the shell passes it on unchanged:

```sh
rustgrid-agent api POST /tickets/ADD-354/comments --json '{"body":"Done."}'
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
`UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `Stop` and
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
  - **L1 assisted execution:** in a project at autonomy level L1, each
    prompt takes up the cycle a person opened on the run in RustGrid, and
    the turn is reported as that cycle; see [below](#l1-assisted-execution).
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

In a project at autonomy level L1 (RustGrid API 3.38.0), a person owns the
objective and every decision. They give one instruction, the run performs or
recommends one action, reports the result with its evidence, and hands control
back. That is one **cycle** on the run.

RustGrid splits a cycle between two principals:

| Step | Call | Who RustGrid accepts |
|---|---|---|
| Instruct | `POST /api/v1/agent-runs/{run_id}/l1-cycles` (`instruction`, `mode`, `action_kind`) | A person's signed-in session. An API key or a worker credential gets `403 l1_person_required`. |
| Declare the one action | `POST …/l1-cycles/{cycle_id}/action` | The run's worker credential |
| Ask instead of acting | `POST …/l1-cycles/{cycle_id}/clarification` | The run's worker credential |
| Report the result | `POST …/l1-cycles/{cycle_id}/result` | The run's worker credential |
| Hand control back | `POST …/l1-cycles/{cycle_id}/close` (no body) | The run's worker credential |
| Confirm or decline a held action | `POST …/l1-cycles/{cycle_id}/confirm`, `…/decline` | A person's signed-in session holding the action's permission |

`rustgrid-agent` holds the worker credential from `rustgrid-agent login`,
which the hooks and the flush use, and the personal API key from
`rustgrid-agent api-key set`, which `rustgrid-agent api` uses. RustGrid accepts
neither as a person, so **`rustgrid-agent` never opens a cycle, and never
confirms or declines an action.** A person opens each cycle in the RustGrid web
app, on the session's run, and then sends a prompt in Claude Code. The run
holds at most one cycle that has not handed control back, and the next prompt
takes it up.

### Before the turn

When a prompt reaches a linked session, the hook reads the autonomy level of
the ticket's project (`GET /projects/{project_id}/autonomy`; the project is
read once from the ticket). Below L1 nothing else happens. At L1 it reads the
run's cycles (`GET /agent-runs/{run_id}/l1-cycles`) and acts on the one that
has not returned control:

| The run's open cycle | What the hook does |
|---|---|
| None | Writes nothing. Claude tells you that a person must open a cycle for this run in RustGrid first; the turn is traced as usual, not as a cycle. |
| `instructed` | Declares the action before the turn runs (below). |
| `reported` before any action (a limit, a cancellation) | Hands control back (`close`); Claude tells you why nothing ran. |

The person chooses the cycle's action kind when opening it (`action_kind`,
RustGrid API 3.38.0), and every cycle returns it as `chosen_action_kind`. The
hook declares exactly that kind; it never guesses one from the instruction's
words:

- **A kind chosen:** `action` with that kind, its catalogue class, and the
  instruction as `action_summary`. The catalogue is RustGrid's: `inspect`,
  `recommend`, `command`, `ticket_comment`, `ticket_mutation`, `file_change`,
  `publish_to_git`, `pull_request`, `dependency_change`, `ci_deploy_config`,
  `migration`, `protected_path`, `objective_change`; a kind a later RustGrid
  adds is declared without a class, which RustGrid knows. No `action_digest`
  is sent: before the turn there is no concrete patch or request body to
  digest. Any other kind is refused with `409 l1_action_kind_mismatch`, which
  is told like any refusal.
- **No kind chosen** (the person left it open, or RustGrid is older than
  3.38.0): the instruction is not executed. The hook asks RustGrid one
  question instead (`clarification`), telling the person to open the cycle
  again choosing an action kind, hands control back, and Claude tells you the
  question. A `recommend` cycle without a kind declares `recommend`.

RustGrid's answer decides the prompt:

| RustGrid answers the action with the cycle | What happens |
|---|---|
| `executing` or `recommending` | The turn carries the action out. Claude is told the instruction, the declared action, RustGrid's L1 contract (`GET …/l1-contract`) and the status lines to end its reply with. |
| `awaiting_confirmation` | The prompt is held. The hook reads the confirmation request (`GET …/confirmation`) and tells you who must confirm or decline it in RustGrid, and by when. Send the prompt again once it is decided: confirmed, the turn carries it out; declined, expired or cancelled, control is handed back and nothing runs. |
| `reported` (`escalated`, `rejected_unauthorized`, `limit_reached`) | Control is handed back; Claude tells you why nothing ran. |
| A `4xx` with an `l1_…` code | RustGrid's refusal, told with its code; the turn is not part of the cycle. |
| Anything else (`404`, `5xx`, no answer within 8 seconds) | Told once; nothing more is written, and the next prompt tries again. Declaring the same action again is a retry RustGrid answers with the cycle unchanged. |

A cycle is taken up only when its `instructed_by` is the person signed in on
this computer (`GET /users/me`); RustGrid enforces this too. Any other cycle,
or one that names nobody, is told and left alone.

While a turn carries a declared action out, the `PreToolUse` hook holds a call
that is a write of another class before it runs. It fails closed: only what it
recognises is let through.

- Reading tools, and commands recognised as reading (`ls`, `cat`, `grep`,
  `git status`, `git diff`, `gh pr view`, a `curl` GET, …) or as a local build
  or test (`cargo test`, `npm test`, `go test`, `pytest`), are never held.
- File edits and recognised local changes (`git commit`, `cargo fmt`, `mkdir`,
  a redirection into a file, `sed -i`) count as `write_code`, but only inside
  the working tree. A path outside it, one only the shell can tell (`~`, a
  variable, a dot-folder glob), or one in `.git`, `.claude` or `.rustgrid`
  counts as opaque.
- `git push`, `gh pr create`, `curl` or `gh api` requests that send data, MCP
  tools and subagent (`Task`, `Agent`) calls take their own classes.
- Anything the hook cannot tell is opaque and counts as `privileged`, so a
  `write_code` cycle holds it too. That covers scripts (`./x.sh`,
  `bash x.sh`, `source`), inline code (`python -c`, `node -e`, `awk`), shells
  without `-c`, `make`, `cargo run`, `npm run`, installs that run lifecycle
  scripts, `xargs`, `sudo`, Git aliases and `git -c`, an environment
  assignment that may point at another program (`GIT_SSH_COMMAND`, `PATH`,
  `PAGER`), any program or tool the hook does not recognise, and any call
  without a declared class.

A `ticket_comment` cycle covers one comment, and the hook holds every other
way of writing one. The comment passes only when all of this holds:

- the cycle declared the kind `ticket_comment` (a `ticket_mutation` cycle has
  the same class and covers no comment);
- the Bash command is this one call and nothing else, written literally, with
  the JSON in single quotes so the shell passes it on unchanged:

  ```sh
  rustgrid-agent api POST /tickets/ADD-354/comments --json '{"body":"The gate is green."}'
  ```

  A body from a file (`--input`) or a pipe, double quotes, a variable, a
  redirection, another option or a second command cannot be checked and is
  held. No file is written under the cycle, so the comment needs none;
- the path is the comments of the session's own ticket, by key or id;
- the JSON is an object with the one member `body`, a string;
- that string is quoted in the cycle's instruction: the whole of a passage
  between double quotes (`"…"` or `“…”`) or in a ` ``` ` block without a
  language tag. Runs of white space compare equal; nothing else may differ.
  Part of a quoted passage, or words the instruction does not quote, are held.

So the person who opens the cycle writes the comment's text in the
instruction, for example `Post this comment: "The gate is green."`, and that
is what is confirmed and posted. To have Claude draft the text, open a
`recommend` cycle first and quote its draft in the next instruction. Known
limits: the hook keeps no count, so the same comment can be posted more than
once in the turn; and `action_digest` is still not sent, so RustGrid's
confirmation is bound to the instruction, not to a digest of the body.

While RustGrid holds a cycle's action for confirmation
(`awaiting_confirmation`), the hook also holds a write of that action's class,
so the action cannot run before a person confirmed it.

Commands are read through `sh -c`, `eval`, `env` and other wrappers, command
substitutions, here-documents and `git`'s global options. The hook reads only
local session state. During such a turn, if it cannot read that state it
holds every call.

Known gaps: build and test commands run the project's own code, including a
test or build script written earlier in the turn, and Git runs the
repository's hooks and configured drivers on `git commit`, `git push` and
`git diff`. Functions, aliases and variables an earlier command defined in a
persistent shell are not seen either. The result report and RustGrid's own
checks remain the line of defence there.

None of this holds up a session in a project below L1. Only a held action
holds a prompt, and so does a session with a run whose project's autonomy level
cannot be read (including when its project cannot be looked up or the
RustGrid client cannot be built), unless that project was last read below L1.
That covers a session's first prompt, before its level was ever read: it fails
closed until RustGrid answers. A definitive refusal is not a failure to read:
when RustGrid answers 403 or 404 for the project or its level, a session never
read at L1 is left alone and the next prompt asks again, while a session last
read at L1 stays held.

Installs from before this gate match only file edits. `trace status` reports
the guard hook as outdated until `rustgrid-agent trace install` is run again.

### After the turn

When the turn ends (Claude Code's `Stop`, the next prompt, the session's end,
or an unlink), the flush reports it with the worker credential:

1. **The result** (`ReportL1ResultRequest`):
   - `termination_reason`, from the status line Claude ended its reply with
     (`RUSTGRID_AGENT_STATUS: COMPLETED | BLOCKED | ESCALATE |
     NEEDS_CLARIFICATION`): `completed` (`recommended_only` for a
     recommendation), `blocked`, `escalated`. A turn that was interrupted, or
     ended without a status line, is reported `failed` with that as its
     summary; it is never claimed `completed`. `cancelled` and `declined` are
     a person's and are never sent. Once the action is declared it is too
     late to ask (`l1_clarification_after_action`), so a turn that ends
     `NEEDS_CLARIFICATION` reports its question as the result of a `blocked`
     action;
   - `outcome_summary`, from `RUSTGRID_RESULT` or else the reply without its
     status lines;
   - `evidence`: changed files, pull requests, and the command, tool and reply
     events already on the run's timeline (their idempotency keys);
   - `next_recommendation`, from `RUSTGRID_NEXT_STEP`;
   - `action_kind` and `action_class` only when the transcript shows a write
     of another class than the declared one, so RustGrid's scope check sees
     it (a scope violation is never accepted as the result). Reading and
     running commands belong to any action.

   | The turn | `action_kind` | `action_class` |
   |---|---|---|
   | changed files | `file_change` | `write_code` |
   | ran `rustgrid-agent api POST …/comments` | `ticket_comment` | `write_ticket` |
   | ran `git push` | `publish_to_git` | `write_code` |
   | opened a pull request | `pull_request` | `write_code` |
   | called an MCP tool | none | `write_external` |
   | merged a pull request, or published a release or a package | none | `privileged` |
   | made any other `rustgrid-agent api` write | `objective_change` | `objective_changing` |
2. **The handoff:** `close`, once the cycle is `reported`.

No L1 call needs `If-Match`. RustGrid answers each call again with the stored
cycle when it is repeated, so a flush that failed half-way sends them again
without a second report. A `4xx` with an `l1_…` code is a refusal: nothing
more is sent for that cycle, and a cycle RustGrid already ended itself is
still handed back. Anything else, such as `404`, a `403` without an L1 code,
or `5xx`, is an error: the cycle stays unreported and the next flush tries
again. These reach `trace status` through the upload problem described under
[Troubleshooting](#troubleshooting).

Known limit: nothing ties a cycle to the prompt a person meant for it. The
first prompt after a person opens a cycle takes it up, whatever it says.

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
