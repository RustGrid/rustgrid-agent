use super::*;

impl ExecutionState {
    pub(super) fn require_active_planning_node(&self) -> Result<(), ProtocolViolation> {
        if self.stage() != ProtocolStage::Planning {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_event_outside_planning",
            });
        }
        let planning = self
            .planning
            .as_ref()
            .ok_or(ProtocolViolation::PlanningContract {
                code: "planning_state_missing",
            })?;
        let Some(node) = self.active_node() else {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_event_without_active_node",
            });
        };
        if node.kind != NodeKind::Planning || node.id != planning.node_id {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_event_owner_mismatch",
            });
        }
        Ok(())
    }

    pub(super) fn require_current_planning_action(
        &self,
        action_id: &ActionId,
    ) -> Result<PreparedPlanningAction, ProtocolViolation> {
        self.require_active_planning_node()?;
        let prepared =
            self.current_planning_action
                .as_ref()
                .ok_or(ProtocolViolation::PlanningContract {
                    code: "planning_action_missing",
                })?;
        if &prepared.envelope.action_id != action_id {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_action_identity_mismatch",
            });
        }
        Ok(prepared.clone())
    }

    pub(super) fn require_consumed_planning_action(
        &self,
        action_id: &ActionId,
        call_id: Option<&ModelCallId>,
    ) -> Result<PreparedPlanningAction, ProtocolViolation> {
        let prepared = self.require_current_planning_action(action_id)?;
        if call_id.is_some_and(|call_id| call_id != &prepared.admission.call_id) {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_action_call_identity_mismatch",
            });
        }
        let record = self
            .budgets
            .model_calls
            .get(&prepared.admission.call_id)
            .ok_or_else(|| ProtocolViolation::ModelCallLifecycle {
                call_id: prepared.admission.call_id.clone(),
                code: "planning_observation_without_call",
            })?;
        if !matches!(record.state, ModelCallState::ReconciledConsumed { .. }) {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: prepared.admission.call_id.clone(),
                code: "planning_observation_before_consumed_reconciliation",
            });
        }
        Ok(prepared)
    }

    pub(super) fn planning_budget_remaining(
        &self,
        node_id: &NodeId,
    ) -> Result<PlanningBudgetRemaining, ProtocolViolation> {
        let node = self
            .nodes
            .get(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        Ok(PlanningBudgetRemaining {
            model_calls: node
                .budget
                .max_model_calls
                .saturating_sub(
                    node.usage
                        .model_calls_consumed
                        .saturating_add(node.usage.model_calls_reserved),
                )
                .min(
                    self.mission_budget.max_model_calls.saturating_sub(
                        self.budgets
                            .mission_usage
                            .model_calls_consumed
                            .saturating_add(self.budgets.mission_usage.model_calls_reserved),
                    ),
                ),
            cost_micros: node
                .budget
                .max_cost_micros
                .saturating_sub(
                    node.usage
                        .cost_micros_consumed
                        .saturating_add(node.usage.cost_micros_reserved),
                )
                .min(
                    self.mission_budget.max_cost_micros.saturating_sub(
                        self.budgets
                            .mission_usage
                            .cost_micros_consumed
                            .saturating_add(self.budgets.mission_usage.cost_micros_reserved),
                    ),
                ),
            duration_ms: node
                .budget
                .max_duration_ms
                .saturating_sub(
                    node.usage
                        .duration_ms_consumed
                        .saturating_add(node.usage.duration_ms_reserved),
                )
                .min(
                    self.mission_budget.max_duration_ms.saturating_sub(
                        self.budgets
                            .mission_usage
                            .duration_ms_consumed
                            .saturating_add(self.budgets.mission_usage.duration_ms_reserved),
                    ),
                ),
        })
    }

    pub(super) fn authoritative_planning_convergence(
        &self,
        planning: &PlanningState,
    ) -> Result<PlanningConvergence, ProtocolViolation> {
        if !self
            .planning_budget_remaining(&planning.node_id)?
            .is_exhausted()
        {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_convergence_before_budget_exhaustion",
            });
        }
        let violations = planning.latest_violations();
        if violations
            .iter()
            .any(|violation| matches!(violation, PlanViolation::EvidenceGapReported { .. }))
        {
            Ok(PlanningConvergence::InsufficientEvidence { violations })
        } else {
            Ok(PlanningConvergence::BudgetBlocked { violations })
        }
    }

    pub(super) fn materialized_planning_nodes(
        &self,
        plan: &AcceptedPlan,
    ) -> Result<Vec<NodeSpec>, ProtocolViolation> {
        Ok(materialize_accepted_plan(plan, &self.plan_graph_budget)?.nodes)
    }

    pub(super) fn planning_acceptance_proof(&self, plan: &AcceptedPlan) -> ProofRecord {
        let planning = self.planning.as_ref().expect("typed planning exists");
        let related_evidence_ids = std::iter::once(planning.discovery_impact_map_id.clone())
            .chain(
                plan.targets
                    .iter()
                    .flat_map(|target| target.required_evidence.iter().cloned()),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let source_proof_id =
            self.event_log
                .iter()
                .find_map(|stored| match &stored.envelope.payload {
                    DomainEvent::Lifecycle(LifecycleEvent::PositionAdvanced {
                        from: ProtocolStage::Discovery,
                        to: ProtocolStage::Planning,
                        proof_id,
                    }) => Some(proof_id.clone()),
                    _ => None,
                });
        ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:plan-accepted-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    plan.plan_revision_id.as_str(),
                ])
            )),
            kind: ProofKind::PlanAccepted,
            repository_revision: self.repository_revision.clone(),
            node_ids: vec![planning.node_id.clone()],
            related_proof_ids: source_proof_id.into_iter().collect(),
            related_evidence_ids,
            detail_hash: plan_accepted_proof_hash(plan),
        }
    }

    pub(super) fn planning_no_op_proof(&self, no_op: &AcceptedNoOp) -> ProofRecord {
        let planning = self.planning.as_ref().expect("typed planning exists");
        let related_evidence_ids = std::iter::once(planning.discovery_impact_map_id.clone())
            .chain(
                no_op
                    .criterion_satisfaction
                    .iter()
                    .flat_map(|observation| observation.supporting_evidence_ids.iter().cloned()),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let source_proof_id =
            self.event_log
                .iter()
                .find_map(|stored| match &stored.envelope.payload {
                    DomainEvent::Lifecycle(LifecycleEvent::PositionAdvanced {
                        from: ProtocolStage::Discovery,
                        to: ProtocolStage::Planning,
                        proof_id,
                    }) => Some(proof_id.clone()),
                    _ => None,
                });
        let related_proof_ids = source_proof_id
            .into_iter()
            .chain(
                no_op
                    .criterion_satisfaction
                    .iter()
                    .map(|observation| observation.authority.proof_id().clone()),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:no-op-satisfied-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    no_op.plan_revision_id.as_str(),
                ])
            )),
            kind: ProofKind::NoOpSatisfied,
            repository_revision: self.repository_revision.clone(),
            node_ids: vec![planning.node_id.clone()],
            related_proof_ids,
            related_evidence_ids,
            detail_hash: no_op_satisfied_proof_hash(no_op),
        }
    }

    pub(super) fn apply_planning_event(
        &mut self,
        event: &PlanningEvent,
    ) -> Result<(), ProtocolViolation> {
        match event {
            PlanningEvent::ActionPrepared { prepared } => {
                self.prepare_planning_action((**prepared).clone())?
            }
            PlanningEvent::ActionReleased { action_id } => {
                self.release_planning_action(action_id)?
            }
            PlanningEvent::ActionRejected { action_id, reason } => {
                self.reject_planning_action(action_id, *reason)?
            }
            PlanningEvent::CandidateRecorded {
                action_id,
                call_id,
                candidate,
            } => self.record_plan_candidate(action_id, call_id, candidate.clone())?,
            PlanningEvent::ConvergenceEvaluated { convergence } => {
                self.record_planning_convergence(convergence.clone())?
            }
        }
        self.refresh_planning_position();
        Ok(())
    }

    pub(super) fn prepare_planning_action(
        &mut self,
        prepared: PreparedPlanningAction,
    ) -> Result<(), ProtocolViolation> {
        self.require_active_planning_node()?;
        if self.current_planning_action.is_some() {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_action_already_active",
            });
        }
        prepared
            .envelope
            .validate_against_context(&prepared.context)?;
        let planning = self
            .planning
            .as_ref()
            .ok_or(ProtocolViolation::PlanningContract {
                code: "planning_state_missing",
            })?;
        if planning.accepted_plan.is_some()
            || planning.accepted_no_op.is_some()
            || planning.convergence.is_some()
            || prepared.envelope.node_id != planning.node_id
            || prepared.envelope.repository_revision != self.repository_revision
            || prepared.envelope.budget_owner_node_id != planning.node_id
            || prepared.admission.node_id != planning.node_id
            || prepared.admission.action_id != prepared.envelope.action_id
            || prepared.admission.call_id.as_str() != prepared.envelope.reservation_id.as_str()
            || prepared.admission.payload_hash != prepared.envelope.payload_identity
            || prepared.admission.input_tokens != prepared.context.estimated_input_tokens
            || prepared.admission.output_tokens != prepared.envelope.output_token_allowance
        {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_action_admission_binding_mismatch",
            });
        }
        let expected = authoritative_prepared_planning_action(self)?;
        if prepared != expected {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_action_not_authoritative",
            });
        }
        self.current_planning_action = Some(prepared);
        Ok(())
    }

    pub(super) fn release_planning_action(
        &mut self,
        action_id: &ActionId,
    ) -> Result<(), ProtocolViolation> {
        let prepared = self.require_current_planning_action(action_id)?;
        let record = self
            .budgets
            .model_calls
            .get(&prepared.admission.call_id)
            .ok_or_else(|| ProtocolViolation::ModelCallLifecycle {
                call_id: prepared.admission.call_id.clone(),
                code: "planning_action_release_without_call",
            })?;
        if record.state != ModelCallState::ReconciledReleased {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: prepared.admission.call_id.clone(),
                code: "planning_action_release_before_reconciliation",
            });
        }
        self.current_planning_action = None;
        Ok(())
    }

    pub(super) fn reject_planning_action(
        &mut self,
        action_id: &ActionId,
        _reason: PlanningActionRejectionReason,
    ) -> Result<(), ProtocolViolation> {
        self.require_consumed_planning_action(action_id, None)?;
        self.current_planning_action = None;
        Ok(())
    }

    pub(super) fn record_planning_convergence(
        &mut self,
        convergence: PlanningConvergence,
    ) -> Result<(), ProtocolViolation> {
        self.require_active_planning_node()?;
        if self.current_planning_action.is_some() {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_convergence_with_active_action",
            });
        }
        let planning = self
            .planning
            .as_ref()
            .ok_or(ProtocolViolation::PlanningContract {
                code: "planning_state_missing",
            })?;
        if planning.accepted_plan.is_some()
            || planning.accepted_no_op.is_some()
            || planning.convergence.is_some()
            || convergence != self.authoritative_planning_convergence(planning)?
        {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_convergence_not_authoritative",
            });
        }
        self.planning
            .as_mut()
            .expect("typed planning was checked")
            .convergence = Some(convergence);
        Ok(())
    }

    pub(super) fn refresh_planning_position(&mut self) {
        if self.stage() != ProtocolStage::Planning {
            return;
        }
        let Some(planning) = &self.planning else {
            return;
        };
        self.position = if self.current_planning_action.is_some() {
            ProtocolPosition::Planning(PlanningStep::AwaitingPlan)
        } else if planning.candidate_records.last().is_some_and(|record| {
            matches!(record.validation, PlanValidationResult::Rejected { .. })
        }) {
            ProtocolPosition::Planning(PlanningStep::EvidenceGap)
        } else {
            ProtocolPosition::Planning(PlanningStep::ReadyToSynthesize)
        };
    }
}
