use std::{path::PathBuf, process::ExitCode, time::Duration};

use anyhow::Result;
use clap::{Parser, Subcommand};
use rustgrid_agent::{config::AppContext, runner};

#[derive(Debug, Parser)]
#[command(name = "rustgrid-agent", version, about)]
struct Cli {
    /// Path to the RustGrid agent configuration file.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Serve local Model Context Protocol clients.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    /// Create or update a production-ready worker configuration.
    Setup {
        /// Maximum number of isolated jobs to run concurrently.
        #[arg(long, value_name = "JOBS")]
        max_concurrency: Option<usize>,
        /// Configure Claude Code runs: check the template in a short-lived
        /// Docker Sandbox and write it with its Claude Code version.
        #[arg(long, conflicts_with = "no_claude")]
        claude: bool,
        /// Skip the Claude Code step and leave its settings unchanged.
        #[arg(long)]
        no_claude: bool,
        /// Digest-pinned Claude Code template; implies --claude.
        #[arg(long, value_name = "TEMPLATE", conflicts_with = "no_claude")]
        claude_template: Option<String>,
        /// Exact Claude Code version the template embeds; implies --claude.
        #[arg(long, value_name = "VERSION", conflicts_with = "no_claude")]
        claude_version: Option<String>,
    },
    /// Authenticate this worker using a browser and one-time code.
    Login {
        /// Print the URL without launching a browser.
        #[arg(long)]
        no_browser: bool,
        /// RustGrid control-plane instance URL (the /api/v1 suffix is optional).
        #[arg(long, value_name = "URL")]
        instance: Option<String>,
    },
    /// Deprecated compatibility command. Use `login` instead.
    Register,
    /// Revoke this worker credential and remove it from local secure storage.
    Logout,
    /// Run one RustGrid ticket in the current Git repository.
    Run { ticket_id: String },
    /// Poll RustGrid for tickets and run them one at a time.
    Watch {
        /// Seconds between empty queue polls.
        #[arg(long, default_value_t = 15)]
        interval: u64,
        /// Poll once and exit; useful for schedulers and smoke tests.
        #[arg(long)]
        once: bool,
    },
    /// Run the production worker daemon with continuous supervision.
    Serve {
        /// Seconds between empty queue polls.
        #[arg(long, default_value_t = 15)]
        interval: u64,
        /// Exit once the run assigned to this worker has finished. Used on
        /// RustGrid-hosted VMs, which run exactly one task.
        #[arg(long)]
        exit_after_run: bool,
    },
    /// Run a verification job on this computer and print its result.
    ///
    /// Checks out exactly --sha, runs each command in order in the configured
    /// executor and stops at the first failure. Nothing is committed or
    /// pushed. Each argument after `--` is one command:
    ///
    ///   rustgrid-agent verify --repository acme/widget --sha <SHA> -- "cargo fmt --check" "cargo test"
    #[command(verbatim_doc_comment)]
    Verify {
        /// Repository as owner/name.
        #[arg(long, value_name = "OWNER/NAME")]
        repository: String,
        /// The exact 40-character commit to verify.
        #[arg(long, value_name = "SHA")]
        sha: String,
        /// Fetch this pull request's head and refuse if it is not --sha.
        #[arg(long, value_name = "NUMBER")]
        pull_request: Option<u64>,
        /// Require a disposable Postgres, like a job with environment.postgres.
        #[arg(long)]
        postgres: bool,
        /// Fetch from this Git URL or path instead of GitHub.
        #[arg(long, value_name = "URL")]
        remote: Option<String>,
        /// The commands to run, in order.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        commands: Vec<String>,
    },
    /// Set up a RustGrid-hosted VM from its one-time bootstrap token.
    Bootstrap {
        /// RustGrid control-plane instance URL.
        #[arg(long, value_name = "URL")]
        instance: String,
        /// File holding the one-time token; deleted after it is read.
        #[arg(long, value_name = "PATH")]
        token_file: PathBuf,
        /// Unprivileged user the coding agent and quality gates run as.
        #[arg(long, value_name = "USER")]
        run_as: String,
        /// Directory for the run's repository workspace.
        #[arg(long, value_name = "PATH")]
        workspace_root: PathBuf,
    },
    /// Call the RustGrid API with your stored API key, which is never printed.
    ///
    /// For example `rustgrid-agent api GET /tickets/ADD-1`. Claude Code uses
    /// this instead of asking for the key. Store it once with `api-key set`.
    ///
    /// Updates to versioned resources need the version they were read at:
    ///
    ///   rustgrid-agent api POST /tickets/ADD-1/assign --input body.json --if-match-from /tickets/ADD-1
    ///
    ///   rustgrid-agent api PATCH /tickets/ADD-1 --input status.json --if-match-from /tickets/ADD-1
    ///
    /// A small body can be given on the command line instead of in a file:
    ///
    ///   rustgrid-agent api POST /tickets/ADD-1/comments --json '{"body":"Done."}'
    ///
    /// If the resource changed since it was read, RustGrid answers 412 and the
    /// command exits non-zero without retrying: re-read it and decide again.
    #[command(verbatim_doc_comment)]
    Api {
        /// HTTP method, such as GET, POST, PATCH or DELETE.
        method: String,
        /// Path on the RustGrid API, such as /tickets/ADD-1 (the /api/v1
        /// prefix is optional). Full URLs are refused.
        path: String,
        /// JSON request body file, or `-` to read it from stdin.
        #[arg(long, value_name = "PATH")]
        input: Option<PathBuf>,
        /// JSON request body given on the command line, such as
        /// --json '{"body":"Done."}'. Single-quote it so the shell passes it
        /// unchanged.
        #[arg(long, value_name = "JSON", conflicts_with = "input")]
        json: Option<String>,
        /// Idempotency key for a retried mutation; a fresh one by default.
        #[arg(long, value_name = "KEY")]
        idempotency_key: Option<String>,
        /// Send this If-Match value unchanged, such as an ETag printed by
        /// --show-etag.
        #[arg(long, value_name = "ETAG", conflicts_with = "if_match_from")]
        if_match: Option<String>,
        /// GET this path first and send its ETag as If-Match, such as
        /// /tickets/ADD-1 for POST /tickets/ADD-1/assign.
        #[arg(long, value_name = "PATH")]
        if_match_from: Option<String>,
        /// Print the response ETag on stderr.
        #[arg(long)]
        show_etag: bool,
    },
    /// Store or remove the RustGrid API key `rustgrid-agent api` uses.
    ApiKey {
        #[command(subcommand)]
        command: ApiKeyCommand,
    },
    /// Trace Claude Code sessions on this computer onto RustGrid tickets.
    Trace {
        #[command(subcommand)]
        command: TraceCommand,
    },
    /// Show local configuration, credentials, repository, and worker status.
    Status {
        /// Emit machine-readable JSON for health probes.
        #[arg(long)]
        json: bool,
    },
    /// Internal: one OpenAI Agents API turn with a self-hosted exec-server.
    /// The worker runs it in place of `codex exec`; it reads its settings
    /// from the environment the worker sets.
    #[command(name = "agents-api-session", hide = true)]
    AgentsApiSession,
}

#[derive(Debug, Subcommand)]
enum McpCommand {
    /// Serve read-only OAuth requests on loopback behind an HTTPS proxy.
    Http {
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Canonical HTTPS browser origin.
        #[arg(long)]
        origin: String,
    },
    /// Serve newline-delimited JSON-RPC on standard input and output.
    Serve {
        /// Consume a private one-use JSON file approving one exact mutation.
        #[arg(long)]
        approve_once: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum ApiKeyCommand {
    /// Store your key in the OS keychain; paste it at the prompt or pipe it
    /// on stdin. Run it in your own terminal, never in a Claude Code chat.
    Set,
    /// Show whether a key is stored, without printing it.
    Status,
    /// Remove the stored key from this computer.
    Remove,
}

#[derive(Debug, Subcommand)]
enum TraceCommand {
    /// Handle one Claude Code hook; reads the hook's JSON from stdin.
    Hook {
        /// The hook event, such as SessionStart, UserPromptSubmit or SessionEnd.
        event: String,
    },
    /// Report what is new in a session's transcript (started by hooks).
    Flush {
        #[arg(long)]
        session: String,
    },
    /// Download a linked ticket's attachments (started by /rustgrid-link).
    #[command(hide = true)]
    Attachments {
        #[arg(long)]
        dir: std::path::PathBuf,
    },
    /// Set up Claude Code on this computer so every session is traced.
    ///
    /// By default the hooks go into Claude Code's managed settings, which
    /// users cannot turn off (sudo asks for your password for that step).
    /// Also signs this computer in if needed and checks that tracing works.
    Install {
        /// Use your own Claude Code settings instead; you can remove them.
        #[arg(long)]
        user: bool,
        /// Do not sign in, for example when device management runs this.
        #[arg(long)]
        no_login: bool,
        /// Print the sign-in URL without launching a browser.
        #[arg(long)]
        no_browser: bool,
        /// RustGrid control-plane instance URL to sign in to.
        #[arg(long, value_name = "URL")]
        instance: Option<String>,
        /// Only write the managed hooks (run through sudo by `install`).
        #[arg(long, hide = true)]
        system_only: bool,
        /// The binary the hooks run (passed through sudo by `install`).
        #[arg(long, hide = true)]
        binary: Option<std::path::PathBuf>,
    },
    /// Show whether Claude Code sessions on this computer are traced.
    Status,
    /// Check the linked ticket for architect decisions, ticket changes and comments now.
    ///
    /// Runs the check every prompt runs: updates the ticket's
    /// `architecture.md` and `ticket.md` and prints what changed. Claude
    /// hears about it with the next prompt.
    Check {
        /// The Claude Code session to check; by default the one linked in
        /// this directory.
        #[arg(long)]
        session: Option<String>,
    },
    /// Stop tracing Claude Code sessions on this computer.
    Uninstall {
        /// Only remove the hooks from your own Claude Code settings.
        #[arg(long)]
        user: bool,
        /// Only remove the managed hooks (run through sudo by `uninstall`).
        #[arg(long, hide = true)]
        system_only: bool,
    },
}

/// Runs a Claude Code hook. Exit code 2 blocks the prompt and shows the
/// reason; tracing problems are logged and never block.
fn run_hook(config_path: &std::path::Path, event: &str) -> ExitCode {
    let mut stdin = String::new();
    if std::io::Read::read_to_string(&mut std::io::stdin(), &mut stdin).is_err() {
        return ExitCode::SUCCESS;
    }
    let Ok(input) = serde_json::from_str(&stdin) else {
        return ExitCode::SUCCESS;
    };
    match rustgrid_agent::trace::hook(config_path, event, input) {
        Ok(rustgrid_agent::trace::HookOutcome::Block(reason)) => {
            eprintln!("{reason}");
            ExitCode::from(2)
        }
        Ok(rustgrid_agent::trace::HookOutcome::Context(context)) => {
            println!("{context}");
            ExitCode::SUCCESS
        }
        Ok(rustgrid_agent::trace::HookOutcome::Continue) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("[rustgrid trace] {error:#}");
            ExitCode::SUCCESS
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    if !matches!(cli.command, Commands::Mcp { .. }) {
        rustgrid_agent::shutdown::install()?;
    }
    let config_path = match &cli.command {
        Commands::Setup { .. } => rustgrid_agent::setup::setup_config_path(cli.config.as_deref())?,
        _ => rustgrid_agent::config::resolve_config_path(cli.config.as_deref())?,
    };

    match cli.command {
        Commands::Mcp {
            command: McpCommand::Http { port, origin },
        } => rustgrid_agent::mcp::http(&config_path, port, origin),
        Commands::Mcp {
            command: McpCommand::Serve { approve_once },
        } => rustgrid_agent::mcp::serve(&config_path, approve_once.as_deref()),
        Commands::Setup {
            max_concurrency,
            claude,
            no_claude,
            claude_template,
            claude_version,
        } => rustgrid_agent::setup::run(
            &config_path,
            max_concurrency,
            rustgrid_agent::setup::ClaudeRequest {
                configure: (claude || no_claude).then_some(claude),
                template: claude_template,
                version: claude_version,
            },
        ),
        Commands::Login {
            no_browser,
            instance,
        } => {
            let mut context = AppContext::load_for_login(&config_path, instance.as_deref())?;
            rustgrid_agent::auth::login(&mut context, !no_browser)
        }
        Commands::Logout => {
            let mut context = AppContext::load(&config_path)?;
            rustgrid_agent::auth::logout(&mut context)
        }
        Commands::Register => {
            eprintln!("[warning] `register` is deprecated; use `rustgrid-agent login`");
            let context = AppContext::load(&config_path)?;
            Ok(runner::register(&context)?)
        }
        Commands::Run { ticket_id } => {
            let context = AppContext::load(&config_path)?;
            Ok(runner::run_ticket(&context, &ticket_id).map(|_| ())?)
        }
        Commands::Watch { interval, once } => {
            let context = AppContext::load(&config_path)?;
            Ok(runner::watch(
                &context,
                Duration::from_secs(interval),
                once,
            )?)
        }
        Commands::Serve {
            interval,
            exit_after_run,
        } => {
            let context = AppContext::load(&config_path)?;
            Ok(runner::serve(
                &context,
                Duration::from_secs(interval),
                exit_after_run,
            )?)
        }
        Commands::Verify {
            repository,
            sha,
            pull_request,
            postgres,
            remote,
            commands,
        } => {
            let context = AppContext::load(&config_path)?;
            let result = rustgrid_agent::verification::verify_locally(
                &context,
                rustgrid_agent::verification::LocalVerification {
                    repository,
                    head_sha: sha,
                    pull_request,
                    postgres,
                    remote,
                    commands,
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            if !result.passed {
                anyhow::bail!(
                    "verification did not pass: {}",
                    result
                        .error
                        .as_deref()
                        .unwrap_or("a verification command failed")
                );
            }
            Ok(())
        }
        Commands::Bootstrap {
            instance,
            token_file,
            run_as,
            workspace_root,
        } => rustgrid_agent::auth::bootstrap(
            &config_path,
            &instance,
            &token_file,
            &run_as,
            &workspace_root,
        ),
        Commands::Api {
            method,
            path,
            input,
            json,
            idempotency_key,
            if_match,
            if_match_from,
            show_etag,
        } => {
            if !config_path.exists() {
                anyhow::bail!("{}", rustgrid_agent::personal_api::NO_KEY_STORED);
            }
            let context = AppContext::load(&config_path)?;
            rustgrid_agent::personal_api::call(
                &context,
                rustgrid_agent::personal_api::ApiRequest {
                    method: &method,
                    path: &path,
                    input: input.as_deref(),
                    json: json.as_deref(),
                    idempotency_key: idempotency_key.as_deref(),
                    if_match: if_match.as_deref(),
                    if_match_from: if_match_from.as_deref(),
                    show_etag,
                },
            )
        }
        Commands::ApiKey { command } => {
            // Storing a key needs no worker sign-in, so a missing
            // configuration is created the way `login` creates it.
            let context = AppContext::load_for_login(&config_path, None)?;
            match command {
                ApiKeyCommand::Set => rustgrid_agent::personal_api::set_key(&context),
                ApiKeyCommand::Status => rustgrid_agent::personal_api::key_status(&context),
                ApiKeyCommand::Remove => rustgrid_agent::personal_api::remove_key(&context),
            }
        }
        Commands::Trace {
            command: TraceCommand::Flush { session },
        } => rustgrid_agent::trace::flush(&config_path, &session),
        Commands::Trace {
            command: TraceCommand::Attachments { dir },
        } => rustgrid_agent::trace::ticket::download(&config_path, &dir),
        Commands::Trace {
            command: TraceCommand::Hook { .. },
        } => unreachable!("hooks are handled before configuration loads"),
        Commands::Trace {
            command:
                TraceCommand::Install {
                    user,
                    no_login,
                    no_browser,
                    instance,
                    system_only,
                    binary,
                },
        } => {
            use rustgrid_agent::trace::install;
            if system_only {
                let binary = match binary {
                    Some(binary) => binary,
                    None => install::stable_binary_path(&std::env::current_exe()?),
                };
                return install::install_managed(&binary);
            }
            install::install(
                &config_path,
                install::InstallOptions {
                    scope: if user {
                        install::Scope::User
                    } else {
                        install::Scope::Managed
                    },
                    login: !no_login,
                    open_browser: !no_browser,
                    instance,
                },
            )
        }
        Commands::Trace {
            command: TraceCommand::Status,
        } => rustgrid_agent::trace::install::status(&config_path),
        Commands::Trace {
            command: TraceCommand::Check { session },
        } => rustgrid_agent::trace::updates::check_by_hand(&config_path, session.as_deref()),
        Commands::Trace {
            command: TraceCommand::Uninstall { user, system_only },
        } => {
            use rustgrid_agent::trace::install;
            if system_only {
                install::uninstall_system_only()
            } else {
                install::uninstall(user.then_some(install::Scope::User))
            }
        }
        Commands::Status { json } => {
            let context = AppContext::load(&config_path)?;
            runner::status(&context, json)
        }
        Commands::AgentsApiSession => unreachable!("handled before configuration loads"),
    }
}

fn main() -> ExitCode {
    // Hooks must answer Claude Code quickly and never fail a prompt over tracing.
    let cli = Cli::parse();
    if matches!(cli.command, Commands::AgentsApiSession) {
        // Runs as the sandbox user, with no worker configuration or
        // credentials: only what the worker put in its environment.
        let code = rustgrid_agent::agents_api::run_subcommand();
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if let Commands::Trace {
        command: TraceCommand::Hook { event },
    } = &cli.command
    {
        let Ok(config_path) = rustgrid_agent::config::resolve_config_path(cli.config.as_deref())
        else {
            return ExitCode::SUCCESS;
        };
        return run_hook(&config_path, event);
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if let Some(failure) = error
                .downcast_ref::<rustgrid_agent::error::ExecutionFailure>()
                .filter(|failure| failure.worker_credential_rejected())
            {
                eprintln!("\n[fatal] {failure}");
                return ExitCode::from(failure.exit_code());
            }
            eprintln!("\n[error] {error:#}");
            ExitCode::FAILURE
        }
    }
}
