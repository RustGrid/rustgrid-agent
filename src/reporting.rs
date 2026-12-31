use std::{
    cell::{Cell, RefCell},
    io::IsTerminal,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
};

use anyhow::{Context, Result};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    agent::{AgentProvider, claude_vendor_and_model},
    api::{RustGridClient, http_status, is_lease_lost},
    error::{ExecutionFailure, FailureKind},
    journal::{RecoveryPlan, RunJournal},
    lifecycle::{AgentRunStatus, LifecycleEvent, RunPhase, StepStatus, TicketStatus},
    mission::MissionClass,
    run_budget::RunBudget,
    run_error::RunFailure,
    telemetry::{
        AgentInvocation, AgentTelemetrySession, TelemetryEmitter, codex_provider_and_model,
    },
    time_budget::{BudgetDecision, RunPhase as BudgetPhase},
    token_consumption::TokenConsumption,
};

pub(crate) fn console_event(label: &str, message: &str, color: &str) {
    if std::env::var("RUSTGRID_AGENT_LOG").as_deref() == Ok("json") {
        let timestamp_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        println!(
            "{}",
            json!({
                "timestamp_unix_ms": timestamp_unix_ms,
                "component": "rustgrid-agent",
                "event": label.trim(),
                "message": message
            })
        );
        return;
    }
    if std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        println!("\x1b[1;{color}m[{label:>9}]\x1b[0m {message}");
    } else {
        println!("[{label:>9}] {message}");
    }
}

fn feedback_idempotency_key(run_id: &str, message: &str) -> String {
    let digest = hex::encode(Sha256::digest(message.as_bytes()));
    format!("agent-comment-{run_id}-{}", &digest[..16])
}

pub(crate) struct Reporter<'a> {
    api: &'a RustGridClient,
    run_id: &'a str,
    row_version: Arc<AtomicI64>,
    ticket_id: &'a str,
    ticket_row_version: Cell<i64>,
    preserve_ticket_status: Cell<bool>,
    phase: Cell<RunPhase>,
    sequence: Cell<u64>,
    journal: Rc<RefCell<RunJournal>>,
    progress_sequence: Cell<u64>,
    run_started: std::time::Instant,
    phase_started: RefCell<std::time::Instant>,
    token_consumption: Cell<TokenConsumption>,
    agents_api_accounting: Cell<bool>,
    agents_api_legacy_available: Cell<bool>,
    telemetry: Option<TelemetryEmitter>,
    agent_provider: AgentProvider,
    /// The ticket's status when the run started, restored when an unsuccessful run
    /// would otherwise leave the ticket in a stage status.
    initial_ticket_status: Option<String>,
    conflict_resolution_attempts: Cell<u32>,
    repository_gate_skips: RefCell<Vec<String>>,
    /// A recovered attempt may already have gate reports; do not infer that
    /// a later early stop means none ran. Fresh attempts mark when reporting
    /// or execution begins.
    approved_gate_evidence_started: Cell<bool>,
    /// The run's elastic time budget, fed the run's phase and token use.
    time_budget: Option<Arc<RunBudget>>,
    /// The run proved that it verifiably left an existing result standing,
    /// so it may end succeeded from verifying.
    ends_unchanged: Cell<bool>,
    /// A validated Standard receipt with no freshly reviewable preview
    /// settles the already accepted work without publishing again.
    ends_historical_receipt: Cell<bool>,
}

impl<'a> Reporter<'a> {
    pub(crate) fn new(
        api: &'a RustGridClient,
        run_id: &'a str,
        row_version: Arc<AtomicI64>,
        ticket_id: &'a str,
        ticket_row_version: i64,
        journal: RunJournal,
        workspace_root: &Path,
    ) -> Self {
        let progress_sequence = journal.progress_sequence;
        let sequence = journal.last_sequence;
        let phase = journal.phase;
        let agents_api_accounting = journal.agents_api_usage.is_some();
        let recovered_usage = journal
            .agents_api_usage
            .as_ref()
            .and_then(|state| state.legacy_snapshot());
        let token_consumption = recovered_usage.unwrap_or(journal.token_consumption);
        let telemetry = TelemetryEmitter::start(
            api.clone(),
            workspace_root.join(".telemetry-outbox"),
        )
        .map_err(|error| {
            eprintln!(
                "[warning] could not start detailed telemetry delivery; the legacy token aggregate remains available: {error:#}"
            );
            error
        })
        .ok();
        Self {
            api,
            run_id,
            row_version,
            ticket_id,
            ticket_row_version: Cell::new(ticket_row_version),
            preserve_ticket_status: Cell::new(false),
            phase: Cell::new(phase),
            ends_unchanged: Cell::new(false),
            ends_historical_receipt: Cell::new(false),
            sequence: Cell::new(sequence),
            journal: Rc::new(RefCell::new(journal)),
            progress_sequence: Cell::new(progress_sequence),
            run_started: std::time::Instant::now(),
            phase_started: RefCell::new(std::time::Instant::now()),
            token_consumption: Cell::new(token_consumption),
            agents_api_accounting: Cell::new(agents_api_accounting),
            agents_api_legacy_available: Cell::new(recovered_usage.is_some()),
            telemetry,
            agent_provider: AgentProvider::default(),
            initial_ticket_status: None,
            conflict_resolution_attempts: Cell::new(0),
            repository_gate_skips: RefCell::new(Vec::new()),
            approved_gate_evidence_started: Cell::new(sequence != 0),
            time_budget: None,
        }
    }

    pub(crate) fn mark_approved_gate_evidence_started(&self) {
        self.approved_gate_evidence_started.set(true);
    }

    pub(crate) fn approved_gate_evidence_started(&self) -> bool {
        self.approved_gate_evidence_started.get()
    }

    /// Feeds the run's phase and token use to its elastic time budget, and
    /// publishes the budget's decisions as worker events.
    pub(crate) fn with_time_budget(mut self, budget: Arc<RunBudget>) -> Self {
        self.time_budget = Some(budget);
        self
    }

    pub(crate) fn time_budget(&self) -> Option<&RunBudget> {
        self.time_budget.as_deref()
    }

    /// How long the run may take at most: its budget's ceiling, or `timeout`
    /// without a budget. The supervisor stops it at the budget's moving
    /// deadline before that.
    pub(crate) fn run_limit(&self, timeout: std::time::Duration) -> std::time::Duration {
        self.time_budget
            .as_ref()
            .map_or(timeout, |budget| budget.budget().ceiling)
    }

    /// Publishes every extend or wind-down decision of the time budget not
    /// yet published, with the inputs it was based on, as a worker event and
    /// a step in the run's activity.
    /// Reporting errors are logged: the budget's bookkeeping never fails a
    /// run.
    pub(crate) fn publish_time_budget_decisions(&self) {
        let Some(budget) = &self.time_budget else {
            return;
        };
        for record in budget.take_decisions() {
            let (status, message) = match &record.decision {
                BudgetDecision::Continue => continue,
                BudgetDecision::Extend { reason, .. } => (
                    StepStatus::Completed,
                    format!(
                        "Time budget {reason}; the run's deadline is now {} min (ceiling {} min)",
                        record.deadline.as_secs() / 60,
                        record.ceiling.as_secs() / 60
                    ),
                ),
                BudgetDecision::WindDown { reason } => (
                    StepStatus::Running,
                    format!(
                        "Time budget is winding the run down ({}); checkpointing the work in progress",
                        reason.as_str()
                    ),
                ),
            };
            if let Err(error) = self.record_step(
                "time_budget",
                status,
                &message,
                serde_json::to_value(&record).ok(),
            ) {
                eprintln!("[warning] could not report a time budget decision: {error:#}");
            }
        }
    }

    /// Replaces the message of this run after it ended, keeping its status.
    pub(crate) fn amend_error_message(&self, message: &str) -> Result<()> {
        let run = self.api.amend_run_error_message(
            self.run_id,
            self.row_version.load(Ordering::SeqCst),
            message,
        )?;
        self.row_version.store(run.row_version, Ordering::SeqCst);
        Ok(())
    }

    /// Records the ticket's status at the start of the run.
    pub(crate) fn with_initial_ticket_status(mut self, status: Option<String>) -> Self {
        self.initial_ticket_status = status.filter(|status| !status.trim().is_empty());
        self
    }

    /// When the run started, from which its deadline is measured.
    pub(crate) fn run_started(&self) -> std::time::Instant {
        self.run_started
    }

    /// Attributes reported token consumption to the run's coding agent.
    pub(crate) fn with_agent_provider(mut self, provider: AgentProvider) -> Self {
        self.agent_provider = provider;
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_agent_telemetry(
        &self,
        provider: AgentProvider,
        args: &[String],
        prompt: &str,
        mission_class: MissionClass,
        budget: crate::mission::MissionBudget,
        phase_name: &str,
        attempt_number: u32,
        retry_of_call_id: Option<uuid::Uuid>,
        agents_api_model: Option<&str>,
    ) -> AgentTelemetrySession {
        let (vendor, model) = telemetry_model_identity(provider, args, agents_api_model);
        let context_estimates = serde_json::Map::from_iter([
            (
                "ctx_known_est_tokens".into(),
                json!(prompt.len().div_ceil(4)),
            ),
            (
                "ctx_tool_policy_est_tokens".into(),
                json!(serde_json::to_vec(args).map_or(0, |bytes| bytes.len().div_ceil(4))),
            ),
            (
                "ctx_initial_prompt_budget_tokens".into(),
                json!(budget.max_initial_prompt_tokens),
            ),
            ("agent_sessions".into(), json!(1)),
            (
                "model_inference_turn_semantics".into(),
                json!("provider_turn"),
            ),
            ("mission_class".into(), json!(mission_class.as_str())),
            ("ctx_ambient_config_loaded".into(), json!(false)),
        ]);
        if agents_api_model.is_some() {
            self.agents_api_accounting.set(true);
        }
        let invocation = AgentInvocation {
            run_id: self.run_id.to_owned(),
            agent_name: provider.display_name().to_owned(),
            execution_sequence: self.sequence.get(),
            phase_name: phase_name.to_owned(),
            provider: vendor,
            model,
            attempt_number,
            retry_of_call_id,
            context_estimates,
            agents_api: agents_api_model.is_some(),
        };
        if invocation.agents_api {
            AgentTelemetrySession::start_with_agents_api_journal(
                invocation,
                self.telemetry.clone(),
                Some(Rc::clone(&self.journal)),
            )
        } else {
            AgentTelemetrySession::start(invocation, self.telemetry.clone())
        }
    }

    /// The one root's known cumulative value replaces any earlier attempt's
    /// value. Unknown/missing splits must never be reported as a zero receipt.
    pub(crate) fn record_agents_api_token_consumption(&self, snapshot: Option<TokenConsumption>) {
        self.agents_api_accounting.set(true);
        let Some(counts) = snapshot else {
            self.agents_api_legacy_available.set(false);
            return;
        };
        if let Err(error) = self.journal.borrow_mut().record_token_consumption(counts) {
            eprintln!("[warning] could not persist Agents API cumulative accounting: {error:#}");
            self.agents_api_legacy_available.set(false);
            return;
        }
        self.token_consumption.set(counts);
        self.agents_api_legacy_available.set(true);
        if let Some(budget) = &self.time_budget {
            budget.record_total_tokens(counts.total_tokens().unwrap_or(u64::MAX));
        }
    }

    pub(crate) fn record_token_consumption_delta(&self, delta: TokenConsumption) -> Result<()> {
        let mut consumption = self.token_consumption.get();
        consumption.add_counts(
            delta.input_tokens,
            delta.cached_input_tokens,
            delta.output_tokens,
        )?;
        self.token_consumption.set(consumption);
        if let Some(budget) = &self.time_budget {
            budget.record_total_tokens(consumption.total_tokens().unwrap_or(u64::MAX));
        }
        Ok(self
            .journal
            .borrow_mut()
            .record_token_consumption(consumption)?)
    }

    /// Agent sessions this run has spent resolving conflicts with its base branch.
    pub(crate) fn conflict_resolution_attempts(&self) -> u32 {
        self.conflict_resolution_attempts.get()
    }

    /// Counts one more conflict resolution session and returns the run's total.
    pub(crate) fn record_conflict_resolution_attempt(&self) -> u32 {
        let attempts = self.conflict_resolution_attempts.get() + 1;
        self.conflict_resolution_attempts.set(attempts);
        attempts
    }

    /// Parts the repository gate's latest run skipped for lack of a service.
    pub(crate) fn repository_gate_skips(&self) -> Vec<String> {
        self.repository_gate_skips.borrow().clone()
    }

    pub(crate) fn set_repository_gate_skips(&self, skips: Vec<String>) {
        self.repository_gate_skips.replace(skips);
    }

    pub(crate) fn dependency_state(&self) -> Option<crate::optimization::DependencyState> {
        self.journal.borrow().dependency_state.clone()
    }

    pub(crate) fn record_dependency_state(
        &self,
        state: crate::optimization::DependencyState,
    ) -> Result<()> {
        Ok(self.journal.borrow_mut().record_dependency_state(state)?)
    }

    pub(crate) fn flush_telemetry(&self) {
        if let Some(telemetry) = &self.telemetry {
            telemetry.flush_best_effort(std::time::Duration::from_secs(2));
        }
    }

    fn enrich_event(&self, event: &mut LifecycleEvent) {
        if let Some(data) = event.data.as_object_mut() {
            data.insert(
                "run_elapsed_ms".into(),
                json!(self.run_started.elapsed().as_millis()),
            );
            data.insert(
                "phase_elapsed_ms".into(),
                json!(self.phase_started.borrow().elapsed().as_millis()),
            );
        }
    }

    fn publish_event(&self, event_kind: &str, event: &LifecycleEvent) -> Result<()> {
        let published_sequence = match self.api.publish_run_event(self.run_id, event_kind, event) {
            Ok(published) => published.sequence,
            Err(first_error) => {
                if is_lease_lost(&first_error) {
                    return Err(first_error);
                }
                if let Some(accepted_sequence) = self.api.find_event_by_client_sequence(
                    self.run_id,
                    self.progress_sequence.get(),
                    event.sequence,
                )? {
                    accepted_sequence
                } else {
                    eprintln!(
                        "[warning] event publish outcome was ambiguous; retrying once: {first_error:#}"
                    );
                    self.api
                        .publish_run_event(self.run_id, event_kind, event)?
                        .sequence
                }
            }
        };
        self.progress_sequence.set(published_sequence);
        Ok(self
            .journal
            .borrow_mut()
            .record_progress_sequence(published_sequence)?)
    }

    pub(crate) fn step(
        &self,
        name: &str,
        status: StepStatus,
        message: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<()> {
        self.publish_time_budget_decisions();
        self.record_step(name, status, message, metadata)
    }

    fn record_step(
        &self,
        name: &str,
        status: StepStatus,
        message: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<()> {
        let status_value = status.as_str();
        console_event(status_value, message, status.console_color());
        let sequence = self.sequence.get() + 1;
        self.sequence.set(sequence);
        let mut event = LifecycleEvent::new(
            sequence,
            self.phase.get(),
            format!("step.{name}.{status_value}"),
            status.severity(),
            message,
            metadata,
        );
        self.enrich_event(&mut event);
        if let Err(error) = self
            .journal
            .borrow_mut()
            .checkpoint(self.phase.get(), sequence)
        {
            eprintln!("[warning] could not persist run checkpoint: {error:#}");
        }
        self.publish_event("progress", &event)?;
        self.api
            .append_step(
                self.run_id,
                sequence,
                name,
                status,
                message,
                Some(step_api_metadata(&event)),
            )
            .with_context(|| format!("could not report step {name} to RustGrid"))
    }

    /// Lets this run end succeeded from verifying, with nothing published
    /// and nothing awaiting review. Only a Standard run whose session
    /// verifiably left an existing site unchanged has the proof. A prior
    /// accepted receipt has a different proof and settlement below.
    pub(crate) fn end_unchanged(&self, _proof: &crate::standard::LeftUnchanged) {
        self.ends_unchanged.set(true);
    }

    /// A readback of already accepted source with no current preview
    /// completes from preparing. It does not claim that a session ran
    /// or that a new publication/review occurred.
    pub(crate) fn end_historical_receipt(
        &self,
        _proof: &crate::standard::HistoricalAcceptedSubmission,
    ) {
        self.ends_historical_receipt.set(true);
    }

    pub(crate) fn set_phase(&self, phase: RunPhase) {
        let ends_historical = phase == RunPhase::Succeeded
            && self.ends_historical_receipt.get()
            && self.phase.get() == RunPhase::Preparing;
        let ends_unchanged = phase == RunPhase::Succeeded
            && self.ends_unchanged.get()
            && self.phase.get().can_end_unchanged();
        if !ends_unchanged && !ends_historical && !self.phase.get().can_transition_to(phase) {
            eprintln!(
                "[warning] ignored invalid run phase transition from {} to {}",
                self.phase.get().as_str(),
                phase.as_str()
            );
            return;
        }
        self.phase.set(phase);
        self.phase_started.replace(std::time::Instant::now());
        if let Some(budget) = &self.time_budget {
            match phase {
                RunPhase::Preparing => budget.set_phase(BudgetPhase::Planning),
                RunPhase::Executing => budget.set_phase(BudgetPhase::Implementing),
                RunPhase::Verifying => budget.set_phase(BudgetPhase::Gate),
                RunPhase::Publishing => budget.set_phase(BudgetPhase::Publishing),
                _ => {}
            }
        }
        console_event("phase", phase.as_str(), "35");
        if let Err(error) = self
            .journal
            .borrow_mut()
            .checkpoint(phase, self.sequence.get())
        {
            eprintln!("[warning] could not persist run phase: {error:#}");
        }
    }

    pub(crate) fn phase(&self) -> RunPhase {
        self.phase.get()
    }

    pub(crate) fn recovery_plan(&self) -> Result<RecoveryPlan> {
        Ok(self.journal.borrow().recovery_plan()?)
    }

    pub(crate) fn record_error(&self, message: &str) -> Result<()> {
        Ok(self.journal.borrow_mut().record_error(message)?)
    }

    pub(crate) fn report_token_consumption(&self) -> Result<()> {
        if self.agents_api_accounting.get() && !self.agents_api_legacy_available.get() {
            // The detailed row carries the explicit unknown/partial result.
            // Legacy totals cannot distinguish that from an actual zero.
            return Ok(());
        }
        let result = self
            .api
            .report_token_consumption(
                self.run_id,
                self.agent_provider.as_str(),
                self.token_consumption.get(),
            )
            .context("could not report final token consumption to RustGrid");
        if self.agents_api_accounting.get()
            && let Err(error) = &result
        {
            eprintln!("[warning] Agents API final legacy accounting unavailable: {error:#}");
            return Ok(());
        }
        result
    }

    pub(crate) fn record_executor(&self, kind: &str, id: &str, state: &str) -> Result<()> {
        Ok(self.journal.borrow_mut().record_executor(kind, id, state)?)
    }

    pub(crate) fn recorded_branch(&self) -> Option<String> {
        self.journal.borrow().branch.clone()
    }

    pub(crate) fn record_branch(&self, branch: &str) -> Result<()> {
        Ok(self.journal.borrow_mut().record_branch(branch)?)
    }

    pub(crate) fn record_commit(&self, commit: &str) -> Result<()> {
        Ok(self.journal.borrow_mut().record_commit(commit)?)
    }

    pub(crate) fn record_pull_request(&self, url: &str, number: u64) -> Result<()> {
        Ok(self.journal.borrow_mut().record_pull_request(url, number)?)
    }

    pub(crate) fn update_run(&self, status: AgentRunStatus, message: Option<&str>) -> Result<()> {
        self.update_run_with_metadata(status, message, None)
    }

    fn update_run_with_metadata(
        &self,
        status: AgentRunStatus,
        message: Option<&str>,
        metadata: Option<serde_json::Value>,
    ) -> Result<()> {
        let run = self.api.update_run(
            self.run_id,
            self.row_version.load(Ordering::SeqCst),
            status,
            message,
            metadata,
        )?;
        self.row_version.store(run.row_version, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) fn set_ticket_status(&self, status: TicketStatus) -> Result<()> {
        // Failure cleanup must not reclaim a ticket after a lost conditional
        // write, but a conflict that a retry resolved lost nothing: only an
        // update that ends in an error after a 412 preserves the status.
        let mut lost_write = false;
        let result = self.update_ticket_status_reconciled(status, &mut lost_write);
        if result.is_err() && lost_write {
            self.preserve_ticket_status.set(true);
        }
        result
    }

    fn update_ticket_status_reconciled(
        &self,
        status: TicketStatus,
        lost_write: &mut bool,
    ) -> Result<()> {
        // A PR webhook can advance the ticket while we report completion.
        // Fetch only status + ETag, not comments and every quality gate.
        let review = status == TicketStatus::AwaitingReview;
        let mut last_conflict: Option<(i64, anyhow::Error)> = None;
        let mut conflicts = 0;
        let mut conflict_versions = Vec::new();
        // The status read before the first write. After a conflict a non-review
        // update retries only while the status is unchanged, so a concurrent
        // status change (operator, webhook or terminal) is never overwritten.
        let mut initial_status = None;
        loop {
            let (current, row_version) = self
                .api
                .fetch_ticket_status(self.ticket_id)
                .context("could not refresh ticket ETag before status update")?;
            self.ticket_row_version.set(row_version);
            if current.as_deref() == Some(status.as_str())
                || (review && matches!(current.as_deref(), Some("ready_for_review" | "done")))
            {
                return Ok(());
            }
            if review
                && !matches!(
                    current.as_deref(),
                    Some("in_progress" | "pr_opened" | "quality_gate_running")
                )
            {
                self.preserve_ticket_status.set(true);
                anyhow::bail!(
                    "ticket moved outside the active run before review; leaving its status unchanged"
                );
            }
            if !review {
                let initial = initial_status.get_or_insert_with(|| current.clone());
                if *initial != current {
                    self.preserve_ticket_status.set(true);
                    anyhow::bail!(
                        "ticket status changed concurrently while moving it to {}; leaving its status unchanged",
                        status.as_str()
                    );
                }
            }
            // After a second conflict only confirm convergence. Never resend
            // an unchanged conditional request or retry indefinitely.
            if let Some((previous_version, error)) = last_conflict.take()
                && (previous_version == row_version || conflicts >= 2)
            {
                // The versions each conditional write was sent with, then the
                // version of the final read.
                conflict_versions.push(row_version);
                return Err(error.context(crate::error::TicketVersionConflict {
                    run_id: self.run_id.to_owned(),
                    ticket_id: self.ticket_id.to_owned(),
                    operation: "update_ticket_status",
                    target_status: status.as_str().to_owned(),
                    attempts: conflicts,
                    row_versions: conflict_versions,
                }));
            }
            let key = format!(
                "ticket-status-{}-{}-{row_version}",
                self.run_id,
                status.as_str()
            );
            match self
                .api
                .update_ticket_status(self.ticket_id, row_version, status, &key)
            {
                Ok(version) => {
                    self.ticket_row_version.set(version);
                    console_event(
                        "status",
                        &format!("Ticket is now {}", status.as_str()),
                        "34",
                    );
                    return Ok(());
                }
                Err(error) if http_status(&error) == Some(412) => {
                    *lost_write = true;
                    conflicts += 1;
                    conflict_versions.push(row_version);
                    last_conflict = Some((row_version, error));
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// The terminal ticket update of a run that did not succeed. A ticket left in a
    /// stage status such as `quality_gate_running` goes back to the status it had
    /// when the run started, or `in_progress`; any other ticket moves to `otherwise`.
    pub(crate) fn settle_unsuccessful_ticket(&self, otherwise: TicketStatus) -> Result<()> {
        if self.preserve_ticket_status.get() {
            return Ok(());
        }
        let (current, row_version) = self
            .api
            .fetch_ticket_status(self.ticket_id)
            .context("could not refresh ticket ETag before status update")?;
        self.ticket_row_version.set(row_version);
        let target = unsuccessful_ticket_status(
            current.as_deref(),
            self.initial_ticket_status.as_deref(),
            otherwise,
        );
        if current.as_deref() == Some(target.as_str()) {
            return Ok(());
        }
        let version = self.api.mutate_ticket_status(
            self.ticket_id,
            row_version,
            &target,
            &format!("ticket-status-{}-{target}-{row_version}", self.run_id),
        )?;
        self.ticket_row_version.set(version);
        console_event("status", &format!("Ticket is now {target}"), "34");
        Ok(())
    }

    pub(crate) fn feedback(&self, message: &str) -> Result<()> {
        console_event("feedback", message, "36");
        let sequence = self.sequence.get() + 1;
        self.sequence.set(sequence);
        let mut event = LifecycleEvent::new(
            sequence,
            self.phase.get(),
            "agent.message",
            "info",
            message,
            None,
        );
        self.enrich_event(&mut event);
        self.journal
            .borrow_mut()
            .checkpoint(self.phase.get(), sequence)?;
        self.publish_event("message", &event)?;
        self.append_update_comment(message);
        Ok(())
    }

    /// Mirrors an agent update onto the ticket as a comment. The update is
    /// already recorded as a run event, so the comment is a courtesy for people
    /// reading the ticket: when RustGrid refuses it (a busy idempotency key that
    /// outlasts the retries, a rate limit, an outage) the run carries on.
    fn append_update_comment(&self, message: &str) {
        if let Err(error) = self.api.create_comment(
            self.ticket_id,
            &format!("🤖 **RustGrid Agent update**\n\n{message}"),
            &feedback_idempotency_key(self.run_id, message),
        ) {
            eprintln!("[warning] could not append agent update comment: {error:#}");
        }
    }

    pub(crate) fn log(&self, message: &str) -> Result<()> {
        if message.trim().is_empty() {
            return Ok(());
        }
        let sequence = self.sequence.get() + 1;
        self.sequence.set(sequence);
        let bounded = truncate(message, 16_000);
        let mut event = LifecycleEvent::new(
            sequence,
            self.phase.get(),
            "quality_gate.output",
            "info",
            "Quality gate produced output",
            Some(json!({"output": bounded})),
        );
        self.enrich_event(&mut event);
        self.journal
            .borrow_mut()
            .checkpoint(self.phase.get(), sequence)?;
        self.publish_event("log", &event)
    }

    pub(crate) fn fail(&self, error: &anyhow::Error) -> Result<()> {
        let message = failure_message(error);
        if let Err(journal_error) = self.record_error(&message) {
            eprintln!("[warning] could not retain failure diagnostic: {journal_error:#}");
        }
        if self.phase() != RunPhase::TimedOut {
            self.set_phase(RunPhase::Blocked);
        }
        let details = error
            .downcast_ref::<crate::error::ExecutionFailure>()
            .and_then(crate::error::ExecutionFailure::diagnostic_details);
        let step_result = self.step("run_failed", StepStatus::Failed, &message, details);
        // The pull request is open and only CI needs a look: the ticket waits for
        // review rather than claiming the work is blocked.
        let ci_needs_attention = needs_ci_attention(error);
        let comment_result = if ci_needs_attention {
            self.api.create_comment(
                self.ticket_id,
                &format!(
                    "⚠️ **RustGrid Agent needs attention**\n\n{message}\n\nThe pull request is open for review; only its required CI needs a person's attention."
                ),
                &format!("agent-comment-{}-needs-attention", self.run_id),
            )
        } else {
            self.api.create_comment(
                self.ticket_id,
                &format!(
                    "⛔ **RustGrid Agent blocked**\n\n{message}\n\nHuman intervention is required before the agent can continue."
                ),
                &format!("agent-comment-{}-blocked", self.run_id),
            )
        };
        let ticket_result = self.settle_unsuccessful_ticket(if ci_needs_attention {
            TicketStatus::AwaitingReview
        } else {
            TicketStatus::Blocked
        });
        let update_result = self.update_run_with_metadata(
            AgentRunStatus::Failed,
            Some(&message),
            Some(failure_metadata(error)),
        );
        for (context, result) in [
            ("report failed step", step_result),
            ("mark RustGrid run failed", update_result),
            ("append blocked ticket comment", comment_result),
            ("settle ticket status", ticket_result),
        ] {
            if let Err(error) = result {
                eprintln!("[warning] could not {context}: {error:#}");
            }
        }
        Ok(())
    }

    pub(crate) fn fail_retryable(&self, error: &anyhow::Error) -> Result<()> {
        let message = failure_message(error);
        if let Err(journal_error) = self.record_error(&message) {
            eprintln!("[warning] could not retain failure diagnostic: {journal_error:#}");
        }
        self.set_phase(RunPhase::Failed);
        let details = error
            .downcast_ref::<crate::error::ExecutionFailure>()
            .and_then(crate::error::ExecutionFailure::diagnostic_details);
        let step_result = self.step("run_failed", StepStatus::Failed, &message, details);
        let comment_result = self.api.create_comment(
            self.ticket_id,
            &format!(
                "⚠️ **RustGrid Agent run failed**\n\n{message}\n\nThis was classified as a temporary or internal failure. The ticket has been returned to todo and can be retried."
            ),
            &format!("agent-comment-{}-failed", self.run_id),
        );
        let ticket_result = self.settle_unsuccessful_ticket(TicketStatus::Todo);
        let update_result = self.update_run_with_metadata(
            AgentRunStatus::Failed,
            Some(&message),
            Some(failure_metadata(error)),
        );
        for (context, result) in [
            ("report failed step", step_result),
            ("mark RustGrid run failed", update_result),
            ("append retryable failure comment", comment_result),
            ("return ticket to todo", ticket_result),
        ] {
            if let Err(error) = result {
                eprintln!("[warning] could not {context}: {error:#}");
            }
        }
        Ok(())
    }

    pub(crate) fn cancel(&self) -> Result<()> {
        self.record_error("cancelled by operator")?;
        self.set_phase(RunPhase::Cancelled);
        self.step(
            "run_cancelled",
            StepStatus::Failed,
            "Agent run cancelled by operator",
            None,
        )?;
        self.api.create_comment(
            self.ticket_id,
            "🛑 **RustGrid Agent stopped**\n\nThe run was cancelled by the worker operator and can be retried.",
            &format!("agent-comment-{}-cancelled", self.run_id),
        )?;
        self.settle_unsuccessful_ticket(TicketStatus::Todo)?;
        self.update_run(AgentRunStatus::Cancelled, Some("cancelled by operator"))
    }
}

/// Ticket statuses RustGrid shows while a run works through a stage. A run that
/// ends unsuccessfully must not leave its ticket in one.
const STAGE_TICKET_STATUSES: [&str; 2] = ["quality_gate_running", "pr_opened"];

fn is_stage_status(status: &str) -> bool {
    STAGE_TICKET_STATUSES.contains(&status)
}

fn unsuccessful_ticket_status(
    current: Option<&str>,
    initial: Option<&str>,
    otherwise: TicketStatus,
) -> String {
    // A ticket whose pull request is open belongs in review, whatever stage it shows.
    if otherwise == TicketStatus::AwaitingReview || !current.is_some_and(is_stage_status) {
        return otherwise.as_str().to_owned();
    }
    initial
        .filter(|status| !is_stage_status(status))
        .unwrap_or(TicketStatus::InProgress.as_str())
        .to_owned()
}

/// Whether the run stopped only because a required check on its open pull
/// request needs a person, not because the work itself is blocked.
fn needs_ci_attention(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<ExecutionFailure>()
            .is_some_and(|failure| failure.failure_kind() == FailureKind::CiNeedsAttention)
            || matches!(
                cause.downcast_ref::<RunFailure>(),
                Some(RunFailure::RequiredCheckNeedsAttention { .. })
            )
    })
}

/// `metadata.failure_kind` (and `external_service` or `conflicted_files`) for a failed
/// run's terminal update.
fn failure_metadata(error: &anyhow::Error) -> serde_json::Value {
    if let Some(failure) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ExecutionFailure>())
    {
        return failure.metadata();
    }
    let mut metadata = match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<RunFailure>())
    {
        Some(RunFailure::MergeConflict {
            conflicted_files, ..
        }) => {
            let mut metadata = FailureKind::MergeConflict.metadata();
            metadata["conflicted_files"] = json!(conflicted_files);
            metadata
        }
        _ => FailureKind::Other.metadata(),
    };
    // Setup can fail before the runner builds an ExecutionFailure. The
    // typed HTTP-boundary observation still belongs on the terminal update.
    if let Some(observation) = error.downcast_ref::<crate::error::RecoveryFailureObservation>() {
        metadata["recovery_failure"] = observation.metadata();
    }
    metadata
}

/// The run's failure message. A merge conflict is reported only by its short, human
/// message; git's output stays in the diagnostic steps.
fn failure_message(error: &anyhow::Error) -> String {
    error
        .chain()
        .find_map(|cause| match cause.downcast_ref::<RunFailure>() {
            Some(conflict @ RunFailure::MergeConflict { .. }) => Some(conflict.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| format!("{error:#}"))
}

fn truncate(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_owned();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

fn step_api_metadata(event: &LifecycleEvent) -> serde_json::Value {
    event.data.clone()
}

/// The hidden session subcommand has no CLI model flag; the run-scoped
/// gateway token holds the server-approved identity for Agents API.
fn telemetry_model_identity(
    provider: AgentProvider,
    args: &[String],
    agents_api_model: Option<&str>,
) -> (String, String) {
    match (provider, agents_api_model) {
        (AgentProvider::Codex, Some(model)) => ("openai".to_owned(), model.to_owned()),
        (AgentProvider::Codex, None) => codex_provider_and_model(args),
        (AgentProvider::Claude, _) => claude_vendor_and_model(args),
        (AgentProvider::Gemini, _) => crate::agent::gemini_vendor_and_model(args),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        sync::mpsc,
    };

    use super::*;
    use crate::error::ExecutionFailure;

    #[test]
    fn manifest_recovery_metadata_uses_typed_answers_and_never_copies_payloads() {
        use crate::api::test_support::run_server;
        use crate::run_error::{RunErrorKind, classify};

        let cases = [
            (
                "404 Not Found",
                "not_found",
                "not_found_or_inaccessible",
                RunErrorKind::ExternalPermanent,
            ),
            (
                "401 Unauthorized",
                "expired_token",
                "authentication_rejected",
                RunErrorKind::Authentication,
            ),
            (
                "403 Forbidden",
                "forbidden",
                "authorization_rejected",
                RunErrorKind::Authentication,
            ),
            (
                "503 Service Unavailable",
                "overloaded",
                "temporarily_unavailable",
                RunErrorKind::Transient,
            ),
            (
                "409 Conflict",
                "starting_point_unavailable",
                "starting_point_unavailable",
                RunErrorKind::ExternalPermanent,
            ),
            (
                "409 Conflict",
                "unrecognised_code",
                "unknown",
                RunErrorKind::ExternalPermanent,
            ),
            (
                "409 Conflict",
                "run_lease_lost",
                "unknown",
                RunErrorKind::LeaseLost,
            ),
        ];
        for (status, code, reason, classification) in cases {
            let (api, requests) = run_server(vec![(
                status,
                json!({"code": code, "message": "opaque upstream marker: missing branch",
                       "secret": "secret-fixture-marker"})
                .to_string(),
            )]);
            let error = api
                .with_single_attempts()
                .execution_manifest("run-1")
                .unwrap_err()
                .context("manifest preparation failed");
            assert_eq!(classify(&error), classification);
            assert_eq!(requests.try_iter().count(), 1);
            let expected = json!({
                "failure_kind": "other",
                "recovery_failure": {"operation": "fetch_execution_manifest", "reason": reason}
            });
            assert_eq!(failure_metadata(&error), expected);
            let diagnostic = failure_message(&error);
            assert!(
                !diagnostic.contains("opaque upstream marker"),
                "{diagnostic}"
            );
            assert!(
                !diagnostic.contains("secret-fixture-marker"),
                "{diagnostic}"
            );
            let typed = ExecutionFailure::from_anyhow(error);
            assert_eq!(typed.metadata(), expected);
        }
    }

    #[test]
    fn terminal_manifest_report_carries_only_the_stable_observation() {
        use crate::api::test_support::run_server;

        let (api, requests) = run_server(vec![
            (
                "404 Not Found",
                r#"{"code":"not_found","message":"opaque upstream marker"}"#.into(),
            ),
            ("201 Created", r#"{"sequence":1,"data":{}}"#.into()),
            ("201 Created", "{}".into()),
            ("201 Created", "{}".into()),
            (
                "200 OK",
                r#"{"id":"run-1","ticket_id":"t-1","row_version":2}"#.into(),
            ),
        ]);
        let error = api.execution_manifest("run-1").unwrap_err();
        let directory = tempfile::tempdir().unwrap();
        let journal =
            RunJournal::create(&directory.path().join("journal.json"), "run-1", "t-1").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            directory.path(),
        );
        // This fixture leaves ticket status unchanged: failure reporting must
        // still update the existing run, not claim or create another.
        reporter.preserve_ticket_status.set(true);
        reporter.fail(&error).unwrap();

        let sent: Vec<_> = requests.try_iter().collect();
        assert_eq!(sent.len(), 5);
        assert!(sent[4].starts_with("PATCH /agent-runs/run-1 "));
        assert!(
            sent.iter()
                .all(|request| !request.contains("opaque upstream marker"))
        );
        let body: serde_json::Value =
            serde_json::from_str(sent[4].lines().last().unwrap()).unwrap();
        assert_eq!(body["status"], "failed");
        assert_eq!(
            body["metadata"],
            json!({
                "failure_kind": "other",
                "recovery_failure": {
                    "operation": "fetch_execution_manifest",
                    "reason": "not_found_or_inaccessible",
                }
            })
        );
    }

    #[test]
    fn a_stale_direct_ticket_update_is_reported_without_retrying() {
        use crate::api::test_support::run_server;
        use crate::run_error::{RunErrorKind, classify};

        let (api, requests) = run_server(vec![(
            "412 Precondition Failed",
            json!({"code":"precondition_failed", "message":"opaque upstream marker"}).to_string(),
        )]);
        let error = api
            .mutate_ticket_status("t-1", 4, "in_progress", "direct-operation-run-1")
            .unwrap_err();
        assert_eq!(http_status(&error), Some(412));
        assert_eq!(classify(&error), RunErrorKind::ExternalPermanent);
        let sent: Vec<_> = requests.try_iter().collect();
        assert_eq!(
            sent.len(),
            1,
            "do not re-read or resend a stale direct operation"
        );
        assert!(sent[0].starts_with("PATCH /tickets/t-1 "));
        assert!(sent[0].contains("if-match: \"tickets:t-1:4\""));
        let metadata = json!({
            "failure_kind": "other",
            "recovery_failure": {"operation": "update_ticket_status", "reason": "stale_ticket_version"}
        });
        assert_eq!(failure_metadata(&error), metadata);
        assert!(!failure_message(&error).contains("opaque upstream marker"));
        let typed = ExecutionFailure::from_anyhow(error);
        assert!(!typed.retryable());
        assert_eq!(typed.metadata(), metadata);
    }

    #[test]
    fn an_unrelated_run_update_412_is_not_a_stale_ticket_failure() {
        use crate::api::test_support::run_server;

        let (api, _) = run_server(vec![(
            "412 Precondition Failed",
            json!({"code":"precondition_failed"}).to_string(),
        )]);
        let error = api
            .update_run("run-1", 4, AgentRunStatus::Failed, None, None)
            .unwrap_err();
        assert_eq!(http_status(&error), Some(412));
        assert_eq!(failure_metadata(&error), json!({"failure_kind": "other"}));
    }

    #[test]
    fn an_unsuccessful_run_never_leaves_the_ticket_in_a_stage_status() {
        for current in ["quality_gate_running", "pr_opened"] {
            assert_eq!(
                unsuccessful_ticket_status(Some(current), Some("todo"), TicketStatus::Blocked),
                "todo"
            );
            assert_eq!(
                unsuccessful_ticket_status(Some(current), None, TicketStatus::Blocked),
                "in_progress"
            );
            assert_eq!(
                unsuccessful_ticket_status(
                    Some(current),
                    Some("quality_gate_running"),
                    TicketStatus::Todo
                ),
                "in_progress"
            );
        }
        assert_eq!(
            unsuccessful_ticket_status(Some("in_progress"), Some("todo"), TicketStatus::Blocked),
            "blocked"
        );
        assert_eq!(
            unsuccessful_ticket_status(None, Some("todo"), TicketStatus::Todo),
            "todo"
        );
        assert_eq!(
            unsuccessful_ticket_status(
                Some("pr_opened"),
                Some("todo"),
                TicketStatus::AwaitingReview
            ),
            "awaiting_review"
        );
    }

    #[test]
    fn only_ci_infrastructure_failures_keep_the_ticket_in_review() {
        let attention = || {
            anyhow::Error::new(RunFailure::RequiredCheckNeedsAttention {
                check: "CI".into(),
                detail:
                    "It still concluded as cancelled after the worker reran its failed jobs once."
                        .into(),
            })
        };
        assert!(needs_ci_attention(&attention()));
        assert!(needs_ci_attention(&anyhow::Error::new(
            ExecutionFailure::from_anyhow(attention())
        )));
        // A code failure the agent declined to change is blocked, not in review.
        assert!(!needs_ci_attention(&anyhow::Error::new(
            RunFailure::CiRepairDeclinedCodeFailure {
                check: "CI".into(),
                commit: "0123456789ab".into(),
                summary: "nothing to fix".into(),
            }
        )));
        assert!(!needs_ci_attention(&anyhow::Error::new(
            RunFailure::HumanIntervention {
                action: "approve access".into()
            }
        )));
    }

    #[test]
    fn a_step_completes_once_429s_on_its_event_and_report_clear() {
        use crate::api::test_support::{retrying_server, too_many_requests};
        let accepted = |body: &str| ("201 Created", body.to_owned());
        let streak = 8;
        let mut responses = vec![too_many_requests(); streak];
        responses.push(accepted(r#"{"sequence":1,"data":{}}"#));
        responses.extend(std::iter::repeat_n(too_many_requests(), streak));
        responses.push(accepted("{}"));
        let (api, requests) = retrying_server(responses, 0);
        let api = api.with_rate_limit_budget(crate::api::RateLimitBudget::new(
            crate::api::RUN_RATE_LIMIT_BUDGET,
        ));
        let directory = tempfile::tempdir().unwrap();
        let journal =
            RunJournal::create(&directory.path().join("journal.json"), "run-1", "t-1").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            directory.path(),
        );

        reporter
            .step(
                "workspace_prepare",
                StepStatus::Running,
                "Preparing the isolated checkout",
                None,
            )
            .expect("the step completes once the rate limit lifts");

        let requests: Vec<_> = requests.try_iter().collect();
        assert_eq!(requests.len(), 2 * streak + 2);
        let (events, steps) = requests.split_at(streak + 1);
        assert!(
            events
                .iter()
                .all(|r| r.starts_with("POST /agent-runs/run-1/events ")),
            "{events:?}"
        );
        assert!(
            steps
                .iter()
                .all(|r| r.starts_with("POST /agent-runs/run-1/steps ")),
            "{steps:?}"
        );
    }

    /// The journal's phase as a later worker process would read it.
    fn journal_phase(directory: &std::path::Path) -> String {
        let journal: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.join("journal.json")).unwrap())
                .unwrap();
        journal["phase"].as_str().unwrap().to_owned()
    }

    #[test]
    fn an_ordinary_run_cannot_end_succeeded_from_verifying() {
        let (api, requests) = crate::api::test_support::run_server(Vec::new());
        let directory = tempfile::tempdir().unwrap();
        let journal =
            RunJournal::create(&directory.path().join("journal.json"), "run-1", "t-1").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            directory.path(),
        );
        reporter.set_phase(RunPhase::Preparing);
        // No validated historical receipt: preparing cannot end succeeded.
        reporter.set_phase(RunPhase::Succeeded);
        assert_eq!(reporter.phase(), RunPhase::Preparing);
        assert_eq!(journal_phase(directory.path()), "preparing");
        for phase in [RunPhase::Executing, RunPhase::Verifying] {
            reporter.set_phase(phase);
        }
        // A repository run has no proof to show: success is refused, in
        // memory and in the journal, until it published and was reviewed.
        reporter.set_phase(RunPhase::Succeeded);
        assert_eq!(reporter.phase(), RunPhase::Verifying);
        assert_eq!(journal_phase(directory.path()), "verifying");
        reporter.set_phase(RunPhase::Publishing);
        reporter.set_phase(RunPhase::AwaitingReview);
        reporter.set_phase(RunPhase::Succeeded);
        assert_eq!(journal_phase(directory.path()), "succeeded");
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn a_failed_run_restores_a_ticket_left_in_gates_running() {
        let (api, requests) = ticket_server("quality_gate_running");
        let directory = tempfile::tempdir().unwrap();
        let journal =
            RunJournal::create(&directory.path().join("journal.json"), "run-1", "t-1").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            directory.path(),
        )
        .with_initial_ticket_status(Some("todo".into()));

        reporter
            .settle_unsuccessful_ticket(TicketStatus::Blocked)
            .unwrap();

        let read = requests.recv().unwrap();
        assert!(read.starts_with("GET /tickets/t-1 "), "{read}");
        let update = requests.recv().unwrap();
        assert!(update.starts_with("PATCH /tickets/t-1 "), "{update}");
        assert!(
            update.contains("if-match: \"tickets:t-1:4\""),
            "the update must use the fresh ETag: {update}"
        );
        assert!(update.ends_with(r#"{"status":"todo"}"#), "{update}");
    }

    #[test]
    fn merge_conflicts_report_their_files_and_a_short_message() {
        let failure = || {
            anyhow::Error::new(RunFailure::MergeConflict {
                base_branch: "main".into(),
                conflicted_files: vec![
                    "docs/api_changelog.md".into(),
                    "migrations/checksums.sha256".into(),
                ],
            })
        };
        let expected_message = "This change conflicts with newer changes on main in docs/api_changelog.md and migrations/checksums.sha256. Run the ticket again to retry, or resolve the conflict on the branch.";
        let expected_metadata = json!({
            "failure_kind": "merge_conflict",
            "conflicted_files": ["docs/api_changelog.md", "migrations/checksums.sha256"],
        });

        let raw = failure().context("hint: Resolve all conflicts manually");
        assert_eq!(failure_message(&raw), expected_message);
        assert_eq!(failure_metadata(&raw), expected_metadata);

        // The terminal path reports the run's ExecutionFailure.
        let terminal = anyhow::Error::new(ExecutionFailure::from_anyhow(failure()));
        assert_eq!(failure_message(&terminal), expected_message);
        assert!(!failure_message(&terminal).contains("hint:"));
        assert_eq!(failure_metadata(&terminal), expected_metadata);
    }

    /// Serves the ticket in `status` with ETag version 4, accepts one update, and
    /// sends each request's line, headers and body.
    fn ticket_server(status: &str) -> (RustGridClient, mpsc::Receiver<String>) {
        ticket_responses(&[(200, 4, status), (200, 5, status)])
    }

    fn ticket_responses(
        responses: &[(u16, i64, &str)],
    ) -> (RustGridClient, mpsc::Receiver<String>) {
        let responses: Vec<_> = responses
            .iter()
            .map(|(code, version, status)| (*code, *version, status.to_string()))
            .collect();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for (code, version, status) in responses {
                let ticket = json!({"id": "t-1", "title": "Ticket", "status": status}).to_string();
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    let lower = header.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    request.push_str(&lower);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                request.push_str(&String::from_utf8(body).unwrap());
                let _ = sender.send(request);
                let response = format!(
                    "HTTP/1.1 {code} Test\r\nContent-Type: application/json\r\nETag: \"tickets:t-1:{version}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ticket}",
                    ticket.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (RustGridClient::for_tests(&url), receiver)
    }

    fn review_transition(responses: &[(u16, i64, &str)]) -> (Result<()>, Vec<String>) {
        status_transition(TicketStatus::AwaitingReview, responses)
    }

    fn status_transition(
        status: TicketStatus,
        responses: &[(u16, i64, &str)],
    ) -> (Result<()>, Vec<String>) {
        let (api, requests) = ticket_responses(responses);
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::create(&dir.path().join("journal.json"), "run-1", "t-1").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            dir.path(),
        );
        let result = reporter.set_ticket_status(status);
        if let Err(error) = &result
            && http_status(error) != Some(403)
        {
            reporter
                .settle_unsuccessful_ticket(TicketStatus::Blocked)
                .unwrap();
        }
        (result, requests.try_iter().collect())
    }

    #[test]
    fn webhook_reached_review_before_worker_retry() {
        for status in ["awaiting_review", "ready_for_review", "done"] {
            let (result, requests) =
                review_transition(&[(200, 4, "in_progress"), (412, 5, status), (200, 5, status)]);
            result.unwrap();
            assert_eq!(requests.len(), 3);
            assert!(requests[2].starts_with("GET /tickets/t-1 "));
        }
    }

    #[test]
    fn final_read_accepts_review_after_two_races() {
        let (result, requests) = review_transition(&[
            (200, 4, "pr_opened"),
            (412, 5, ""),
            (200, 5, "in_progress"),
            (412, 6, ""),
            (200, 6, "awaiting_review"),
        ]);
        result.unwrap();
        assert_eq!(requests.len(), 5);
        let (result, requests) = review_transition(&[(200, 7, "awaiting_review")]);
        result.unwrap();
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn review_retries_once_with_new_etag_and_key() {
        let (result, requests) = review_transition(&[
            (200, 4, "pr_opened"),
            (412, 5, ""),
            (200, 5, "quality_gate_running"),
            (200, 6, "awaiting_review"),
        ]);
        result.unwrap();
        for (request, version) in [(&requests[1], 4), (&requests[3], 5)] {
            assert!(request.contains(&format!("if-match: \"tickets:t-1:{version}\"")));
            assert!(request.contains(&format!("ticket-status-run-1-awaiting_review-{version}")));
        }
    }

    #[test]
    fn review_preserves_operator_changes_and_bounds_conflict_retries() {
        for status in ["cancelled", "blocked", "todo", "needs_refinement"] {
            let (result, requests) =
                review_transition(&[(200, 4, "in_progress"), (412, 5, ""), (200, 5, status)]);
            assert!(result.is_err());
            assert_eq!(requests.len(), 3);
        }
        let (result, requests) = review_transition(&[
            (200, 4, "in_progress"),
            (412, 5, ""),
            (200, 5, "in_progress"),
            (412, 6, ""),
            (200, 6, "in_progress"),
        ]);
        assert_eq!(http_status(&result.unwrap_err()), Some(412));
        assert_eq!(requests.len(), 5);
        let (result, requests) = review_transition(&[(200, 4, "in_progress"), (403, 4, "")]);
        assert_eq!(http_status(&result.unwrap_err()), Some(403));
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn non_review_update_retries_a_conflict_with_the_new_etag() {
        let (result, requests) = status_transition(
            TicketStatus::InProgress,
            &[
                (200, 4, "todo"),
                (412, 5, ""),
                (200, 5, "todo"),
                (200, 6, "in_progress"),
            ],
        );
        result.unwrap();
        assert_eq!(requests.len(), 4);
        for (request, version) in [(&requests[1], 4), (&requests[3], 5)] {
            assert!(request.starts_with("PATCH /tickets/t-1 "), "{request}");
            assert!(request.contains(&format!("if-match: \"tickets:t-1:{version}\"")));
            assert!(request.contains(&format!("ticket-status-run-1-in_progress-{version}")));
        }
    }

    #[test]
    fn non_review_update_keeps_a_concurrent_status_change() {
        for status in ["cancelled", "done", "blocked", "awaiting_review"] {
            let (result, requests) = status_transition(
                TicketStatus::InProgress,
                // A fourth response is there for a write that must not happen.
                &[
                    (200, 4, "todo"),
                    (412, 5, ""),
                    (200, 5, status),
                    (200, 6, "in_progress"),
                ],
            );
            let error = result.unwrap_err();
            assert!(
                error
                    .downcast_ref::<crate::error::TicketVersionConflict>()
                    .is_none()
            );
            assert!(
                error.to_string().contains("changed concurrently"),
                "{error:#}"
            );
            // No further write, and failure cleanup leaves the ticket alone.
            assert_eq!(requests.len(), 3);
        }
    }

    #[test]
    fn a_conflict_a_retry_resolved_leaves_failure_cleanup_on() {
        let (api, requests) = ticket_responses(&[
            (200, 4, "todo"),
            (412, 5, ""),
            (200, 5, "todo"),
            (200, 6, "in_progress"),
            // The run fails later: cleanup reads the ticket and returns it.
            (200, 6, "in_progress"),
            (200, 7, "todo"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let journal = RunJournal::create(&dir.path().join("journal.json"), "run-1", "t-1").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            dir.path(),
        );
        reporter
            .set_ticket_status(TicketStatus::InProgress)
            .unwrap();
        reporter
            .settle_unsuccessful_ticket(TicketStatus::Todo)
            .unwrap();
        // Claim: read, 412, read, write. Cleanup: read, write.
        assert_eq!(requests.try_iter().count(), 6);
    }

    #[test]
    fn persistent_conflicts_are_a_recoverable_ticket_version_conflict() {
        let (result, requests) = status_transition(
            TicketStatus::InProgress,
            &[
                (200, 4, "todo"),
                (412, 5, ""),
                (200, 5, "todo"),
                (412, 6, ""),
                (200, 6, "todo"),
            ],
        );
        // Bounded: two conditional writes, then a final read and no cleanup write.
        assert_eq!(requests.len(), 5);
        let error = result.unwrap_err();
        assert_eq!(http_status(&error), Some(412));
        let conflict = error
            .downcast_ref::<crate::error::TicketVersionConflict>()
            .unwrap();
        assert_eq!(conflict.run_id, "run-1");
        assert_eq!(conflict.ticket_id, "t-1");
        assert_eq!(conflict.operation, "update_ticket_status");
        assert_eq!(conflict.target_status, "in_progress");
        assert_eq!(conflict.attempts, 2);
        assert_eq!(conflict.row_versions, vec![4, 5, 6]);
        assert_eq!(
            crate::run_error::classify(&error),
            crate::run_error::RunErrorKind::Transient
        );
        let failure = ExecutionFailure::from_anyhow(error);
        assert!(failure.retryable());
        let metadata = failure.metadata();
        assert_eq!(metadata["failure_kind"], "ticket_version_conflict");
        assert_eq!(
            metadata["recovery_failure"],
            json!({"operation": "update_ticket_status", "reason": "stale_ticket_version"})
        );
        assert_eq!(
            metadata["ticket_version_conflict"],
            json!({
                "run_id": "run-1",
                "ticket_id": "t-1",
                "operation": "update_ticket_status",
                "target_status": "in_progress",
                "attempts": 2,
                "row_versions": [4, 5, 6],
            })
        );
        let message = failure.to_string();
        assert!(message.contains("ticket version conflict"), "{message}");
        assert!(
            !message.contains("control-plane request failed"),
            "{message}"
        );
        assert!(!message.contains("Ticket"), "{message}");

        // The review path reports its persistent conflicts the same way.
        let (result, _) = review_transition(&[
            (200, 4, "in_progress"),
            (412, 5, ""),
            (200, 5, "in_progress"),
            (412, 6, ""),
            (200, 6, "in_progress"),
        ]);
        let conflict = result.unwrap_err();
        let conflict = conflict
            .downcast_ref::<crate::error::TicketVersionConflict>()
            .unwrap();
        assert_eq!(conflict.target_status, "awaiting_review");
        assert_eq!(conflict.row_versions, vec![4, 5, 6]);
    }

    #[test]
    fn a_refused_update_comment_does_not_fail_the_run() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let _ = sender.send(request);
            // A conflict the client does not retry, so the test stays fast.
            let refusal = r#"{"code":"conflict","error":"comment refused"}"#;
            let response = format!(
                "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{refusal}",
                refusal.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        let api = RustGridClient::for_tests(&url);
        let directory = tempfile::tempdir().unwrap();
        let journal =
            RunJournal::create(&directory.path().join("journal.json"), "run-1", "t-1").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "t-1",
            1,
            journal,
            directory.path(),
        );

        // Returns normally: the refusal is logged, not raised.
        reporter.append_update_comment("Now the ports and the adapter.");

        let request = receiver.recv().unwrap();
        assert!(
            request.starts_with("POST /tickets/t-1/comments "),
            "{request}"
        );
    }

    #[test]
    fn feedback_keys_are_stable_and_message_specific() {
        assert_eq!(
            feedback_idempotency_key("run-1", "blocked"),
            feedback_idempotency_key("run-1", "blocked")
        );
        assert_ne!(
            feedback_idempotency_key("run-1", "blocked"),
            feedback_idempotency_key("run-1", "running")
        );
    }

    #[test]
    fn step_api_metadata_is_the_flat_lifecycle_payload() {
        let mut event = LifecycleEvent::new(
            1,
            RunPhase::Executing,
            "step.context-composed-completed",
            "info",
            "context composed",
            Some(json!({"ticket_context_tokens": 42})),
        );
        event.data["phase_elapsed_ms"] = json!(7);

        let metadata = step_api_metadata(&event);
        assert_eq!(metadata["ticket_context_tokens"], 42);
        assert_eq!(metadata["phase_elapsed_ms"], 7);
        assert!(metadata.get("data").is_none());
        assert!(metadata.get("event_type").is_none());
    }
    #[test]
    fn agents_api_model_is_the_gateway_token_not_the_hidden_command() {
        let hidden = vec!["rustgrid-agent".into(), "agents-api-session".into()];
        assert_eq!(
            telemetry_model_identity(AgentProvider::Codex, &hidden, Some("gpt-6.3-astra")),
            ("openai".into(), "gpt-6.3-astra".into())
        );
        assert_eq!(
            telemetry_model_identity(AgentProvider::Codex, &hidden, None),
            ("openai".into(), "unknown".into())
        );
    }
    #[test]
    fn agents_api_legacy_final_replaces_a_replayed_root_and_skips_unknown() {
        use crate::api::test_support::run_server;
        let (api, requests) = run_server(vec![("204 No Content", String::new())]);
        let directory = tempfile::tempdir().unwrap();
        let journal =
            RunJournal::create(&directory.path().join("journal.json"), "run-1", "ticket").unwrap();
        let reporter = Reporter::new(
            &api,
            "run-1",
            Arc::new(AtomicI64::new(1)),
            "ticket",
            1,
            journal,
            directory.path(),
        );
        reporter.record_agents_api_token_consumption(Some(TokenConsumption {
            input_tokens: 40,
            cached_input_tokens: 10,
            output_tokens: 20,
        }));
        reporter.record_agents_api_token_consumption(Some(TokenConsumption {
            input_tokens: 70,
            cached_input_tokens: 15,
            output_tokens: 30,
        }));
        assert_eq!(reporter.token_consumption.get().input_tokens, 70);
        assert_eq!(
            reporter.journal.borrow().token_consumption.output_tokens,
            30
        );
        reporter.record_agents_api_token_consumption(None);
        reporter.report_token_consumption().unwrap();
        assert_eq!(
            requests.try_iter().count(),
            0,
            "missing usage never claims zero or a final partial total"
        );
        reporter.record_agents_api_token_consumption(Some(TokenConsumption::default()));
        reporter.report_token_consumption().unwrap();
        let request = requests.recv().unwrap();
        let body: serde_json::Value =
            serde_json::from_str(request.rsplit_once("\r\n").unwrap().1).unwrap();
        assert_eq!(body["total_tokens"], 0);
    }
}
