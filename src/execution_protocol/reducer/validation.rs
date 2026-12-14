use super::*;

impl ExecutionState {
    pub(super) fn apply_validation_event(
        &mut self,
        event: &ValidationEvent,
    ) -> Result<(), ProtocolViolation> {
        self.validate_validation_event_authority(event)?;
        let policy = self
            .validation_policy
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_policy_missing",
            })?
            .clone();
        let validation = self
            .validation
            .as_mut()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_state_missing",
            })?;
        validation.apply(event, &policy)?;
        let reopened_validation_nodes = match event {
            ValidationEvent::PriorValidationInvalidated { invalidation } => invalidation
                .invalidated_evidence_ids
                .iter()
                .filter_map(|evidence_id| validation.evidence.get(evidence_id))
                .filter_map(|evidence| validation.gates.get(&evidence.gate_id))
                .map(|gate| gate.node_id.clone())
                .collect::<BTreeSet<_>>(),
            _ => BTreeSet::new(),
        };
        for node_id in reopened_validation_nodes {
            if let Some(node) = self.nodes.get_mut(&node_id)
                && matches!(node.state, NodeState::Succeeded { .. })
            {
                node.state = NodeState::Pending;
            }
        }
        self.refresh_validation_step();
        Ok(())
    }

    pub(super) fn validate_validation_event_authority(
        &self,
        event: &ValidationEvent,
    ) -> Result<(), ProtocolViolation> {
        let validation = self
            .validation
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_state_missing",
            })?;
        let policy =
            self.validation_policy
                .as_ref()
                .ok_or(ProtocolViolation::ValidationContract {
                    code: "validation_policy_missing",
                })?;
        let profile =
            self.repository_profile
                .as_ref()
                .ok_or(ProtocolViolation::ValidationContract {
                    code: "validation_repository_profile_missing",
                })?;
        let plan = self
            .planning
            .as_ref()
            .and_then(|planning| planning.accepted_plan.as_ref())
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_accepted_plan_missing",
            })?;
        policy.validate(profile)?;
        let verified_repair_handoff = matches!(event,
            ValidationEvent::PriorValidationInvalidated { invalidation }
                if validation.repository_revision == invalidation.repository_revision_before
                    && self.repository_revision == invalidation.repository_revision_after
        );
        if validation.repository_revision != self.repository_revision && !verified_repair_handoff {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_repository_revision_mismatch",
            });
        }
        match event {
            ValidationEvent::ValidationScheduled { request } => {
                if self.stage() != ProtocolStage::Validation {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_schedule_outside_validation",
                    });
                }
                let gate = validation
                    .next_gate()
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_schedule_without_next_gate",
                    })?;
                if validation.run_for_gate(&gate.gate_id).is_some() {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_schedule_has_current_run",
                    });
                }
                let node = self.require_active_validation_node(&gate.node_id)?;
                let run_attempt = validation
                    .runs
                    .values()
                    .filter(|run| run.request.schedule.gate_id == gate.gate_id)
                    .count()
                    .saturating_add(1) as u32;
                let kind =
                    validation
                        .pending_rerun
                        .as_ref()
                        .map_or(ValidationRunKind::Initial, |rerun| {
                            ValidationRunKind::ExactRepairRerun {
                                failure_revision_id: rerun.failure_revision_id.clone(),
                                repair_intent_id: rerun.repair_intent_id.clone(),
                                verified_repair_evidence_id: rerun
                                    .verified_repair_evidence_id
                                    .clone(),
                            }
                        });
                let expected_schedule = ValidationRunSchedule::new(
                    self.execution_id.clone(),
                    self.execution_attempt,
                    gate,
                    node.attempts_started,
                    self.repository_revision.clone(),
                    run_attempt,
                    kind,
                )?;
                let expected = ValidationProcessRequest::new(expected_schedule, gate, policy)?;
                if request != &expected {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_schedule_not_authoritative",
                    });
                }
            }
            ValidationEvent::ValidationProcessStarted { started } => {
                if self.stage() != ProtocolStage::Validation {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_process_start_outside_validation",
                    });
                }
                let run = validation.runs.get(&started.run_id).ok_or(
                    ProtocolViolation::ValidationContract {
                        code: "validation_process_start_without_schedule",
                    },
                )?;
                if validation
                    .current_run_by_gate
                    .get(&run.request.schedule.gate_id)
                    != Some(&started.run_id)
                {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_process_start_not_current",
                    });
                }
                self.require_active_validation_node(&run.request.schedule.node_id)?;
                started.validate_against(&run.request)?;
            }
            ValidationEvent::ValidationProcessCompleted { completed } => {
                if self.stage() != ProtocolStage::Validation {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_process_completion_outside_validation",
                    });
                }
                let run = validation.runs.get(&completed.run_id).ok_or(
                    ProtocolViolation::ValidationContract {
                        code: "validation_process_completion_without_schedule",
                    },
                )?;
                if validation
                    .current_run_by_gate
                    .get(&run.request.schedule.gate_id)
                    != Some(&completed.run_id)
                {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_process_completion_not_current",
                    });
                }
                self.require_active_validation_node(&run.request.schedule.node_id)?;
                completed.validate_against(&run.request, run.started.as_ref())?;
            }
            ValidationEvent::ValidationEvidenceRecorded { evidence } => {
                if self.stage() != ProtocolStage::Validation {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_evidence_outside_validation",
                    });
                }
                let run = validation.runs.get(&evidence.run_id).ok_or(
                    ProtocolViolation::ValidationContract {
                        code: "validation_evidence_without_run",
                    },
                )?;
                if validation
                    .current_run_by_gate
                    .get(&run.request.schedule.gate_id)
                    != Some(&evidence.run_id)
                {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_evidence_run_not_current",
                    });
                }
                self.require_active_validation_node(&run.request.schedule.node_id)?;
                let started =
                    run.started
                        .as_ref()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "validation_evidence_without_process_start",
                        })?;
                let completed =
                    run.completed
                        .as_ref()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "validation_evidence_before_completion",
                        })?;
                let expected = ValidationEvidenceV1::from_completed(
                    &run.request,
                    started,
                    completed,
                    evidence.parser_confidence,
                    evidence.semantics,
                    evidence.diagnostics.clone(),
                )?;
                if evidence != &expected {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_evidence_not_authoritative",
                    });
                }
            }
            ValidationEvent::ValidationFailureRevisionRecorded { failure } => {
                if self.stage() != ProtocolStage::Validation {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_failure_outside_validation",
                    });
                }
                let evidence = validation
                    .evidence
                    .get(&failure.validation_evidence_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_failure_evidence_missing",
                    })?;
                self.require_active_validation_node(&failure.node_id)?;
                if failure != &ValidationFailureRevisionV1::from_evidence(evidence)? {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_failure_not_authoritative",
                    });
                }
            }
            ValidationEvent::RepairCandidatesRanked { ranking } => {
                self.require_repair_stage_without_active_node()?;
                let failure =
                    validation
                        .current_failure()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "repair_ranking_without_failure",
                        })?;
                let evidence = validation
                    .evidence
                    .get(&failure.validation_evidence_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_ranking_evidence_missing",
                    })?;
                let relationships = self
                    .discovery
                    .as_ref()
                    .map(|discovery| &discovery.relationships)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_discovery_evidence_missing",
                    })?;
                if ranking != &rank_repair_candidates(failure, evidence, plan, relationships)? {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "repair_ranking_not_authoritative",
                    });
                }
            }
            ValidationEvent::RepairEligibilityEvaluated { evaluation } => {
                self.require_repair_stage_without_active_node()?;
                let failure =
                    validation
                        .current_failure()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "repair_eligibility_without_failure",
                        })?;
                let evidence = validation
                    .evidence
                    .get(&failure.validation_evidence_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_eligibility_evidence_missing",
                    })?;
                let ranking = validation
                    .rankings
                    .get(&failure.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_eligibility_without_ranking",
                    })?;
                let baselines = self.repair_mutation_baselines(failure);
                if evaluation
                    != &evaluate_repair_eligibility(
                        ranking, failure, evidence, plan, profile, policy, &baselines,
                    )?
                {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "repair_eligibility_not_authoritative",
                    });
                }
            }
            ValidationEvent::RepairTargetSelected { selection } => {
                self.require_repair_stage_without_active_node()?;
                let failure =
                    validation
                        .current_failure()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "repair_selection_without_failure",
                        })?;
                let ranking = validation
                    .rankings
                    .get(&failure.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_selection_without_ranking",
                    })?;
                let evaluation = validation
                    .eligibility
                    .get(&failure.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_selection_without_eligibility",
                    })?;
                let gate = validation.gates.get(&failure.gate_id).ok_or(
                    ProtocolViolation::ValidationContract {
                        code: "repair_originating_gate_missing",
                    },
                )?;
                let baselines = self.repair_mutation_baselines(failure);
                if Some(selection)
                    != select_repair_target(
                        ranking, evaluation, failure, gate, plan, policy, &baselines,
                    )?
                    .as_ref()
                {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "repair_selection_not_authoritative",
                    });
                }
            }
            ValidationEvent::RepairTargetContextPrepared { prepared } => {
                if self.stage() != ProtocolStage::Repair {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "repair_target_context_outside_repair",
                    });
                }
                let failure =
                    validation
                        .current_failure()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "repair_target_context_without_failure",
                        })?;
                let selection = validation
                    .selections
                    .get(&failure.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_target_context_without_selection",
                    })?;
                let node = self.nodes.get(&selection.repair_node.id).ok_or_else(|| {
                    ProtocolViolation::UnknownNode {
                        node_id: selection.repair_node.id.clone(),
                    }
                })?;
                let NodeState::Active { attempt } = node.state else {
                    return Err(ProtocolViolation::InvalidNodeState {
                        node_id: node.id.clone(),
                        code: "repair_target_context_owner_not_active",
                    });
                };
                if prepared.node_id != node.id || prepared.node_attempt != attempt {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "repair_target_context_node_attempt_mismatch",
                    });
                }
                let baselines = self.repair_mutation_baselines(failure);
                let baseline = baselines.get(&selection.intent.target_id).ok_or(
                    ProtocolViolation::ValidationContract {
                        code: "repair_target_context_baseline_missing",
                    },
                )?;
                if prepared.manifest.repository_fingerprint
                    != baseline.evidence().repository_fingerprint_after
                {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "repair_target_context_repository_fingerprint_mismatch",
                    });
                }
                let discovery =
                    self.discovery
                        .as_ref()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "repair_target_context_discovery_missing",
                        })?;
                let expected = build_validation_repair_target_context_load_request(
                    &self.execution_id,
                    self.execution_attempt,
                    &self.repository_revision,
                    node,
                    selection,
                    failure,
                    baseline,
                    plan,
                    discovery,
                )?;
                prepared.validate_against_request(&expected)?;
            }
            ValidationEvent::PriorValidationInvalidated { invalidation } => {
                if self.stage() != ProtocolStage::Repair
                    || invalidation.repository_revision_after != self.repository_revision
                {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_invalidation_outside_verified_repair",
                    });
                }
                let selection = validation
                    .selections
                    .get(&invalidation.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_invalidation_without_selection",
                    })?;
                let failure = validation
                    .failures
                    .get(&invalidation.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_invalidation_failure_missing",
                    })?;
                if invalidation != &self.authoritative_repair_invalidation(failure, selection)? {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_invalidation_not_authoritative",
                    });
                }
            }
            ValidationEvent::ValidationRerunScheduled { rerun } => {
                if self.stage() != ProtocolStage::Repair {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_rerun_outside_repair",
                    });
                }
                let invalidation = validation
                    .invalidations
                    .get(&rerun.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_rerun_without_invalidation",
                    })?;
                let selection = validation
                    .selections
                    .get(&rerun.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_rerun_without_selection",
                    })?;
                let gate = validation.gates.get(&rerun.originating_gate_id).ok_or(
                    ProtocolViolation::ValidationContract {
                        code: "validation_rerun_gate_missing",
                    },
                )?;
                if rerun != &ValidationRerunSchedule::new(invalidation, selection, gate)? {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_rerun_not_authoritative",
                    });
                }
            }
            ValidationEvent::ConvergenceEvaluated { convergence } => {
                let expected = self.authoritative_validation_convergence(validation, policy)?;
                if convergence != &expected {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_convergence_not_authoritative",
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn require_active_validation_node(
        &self,
        expected_node_id: &NodeId,
    ) -> Result<&ExecutionNode, ProtocolViolation> {
        if self.stage() != ProtocolStage::Validation {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_owner_outside_validation",
            });
        }
        let node = self
            .active_node()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_active_owner_missing",
            })?;
        if node.kind != NodeKind::Validation || &node.id != expected_node_id {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_active_owner_mismatch",
            });
        }
        let transition_kind = self
            .latest_transition_proof
            .as_ref()
            .and_then(|proof_id| self.proof_kind(proof_id));
        if !matches!(
            transition_kind,
            Some(ProofKind::ImplementationBarrier | ProofKind::ValidationRerunScheduled)
        ) {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_barrier_authority_missing",
            });
        }
        Ok(node)
    }

    pub(super) fn authoritative_validation_convergence(
        &self,
        validation: &ValidationState,
        policy: &ValidationPolicyV1,
    ) -> Result<ValidationConvergence, ProtocolViolation> {
        match self.stage() {
            ProtocolStage::Validation => {
                let gate = validation
                    .next_gate()
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_convergence_without_gate",
                    })?;
                self.require_active_validation_node(&gate.node_id)?;
                if let Some(run) = validation.run_for_gate(&gate.gate_id)
                    && let Some(completed) = &run.completed
                    && let ValidationProcessResult::InfrastructureFailure { kind, .. } =
                        completed.result
                {
                    let failure_revision_id = FailureRevisionId::new(format!(
                        "epv1:{}",
                        stable_sha256(&[
                            "execution-protocol-v1:validation-infrastructure-failure",
                            run.request.schedule.run_id.as_str(),
                            &completed.completion_hash,
                        ])
                    ));
                    return Ok(ValidationConvergence::new(
                        failure_revision_id,
                        self.repository_revision.clone(),
                        ValidationConvergenceReason::InfrastructureFailure {
                            kind,
                            run_id: run.request.schedule.run_id.clone(),
                        },
                    )?);
                }
                if validation.run_for_gate(&gate.gate_id).is_some() {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_convergence_with_current_gate_run",
                    });
                }
                let runs = validation
                    .runs
                    .values()
                    .filter(|run| run.request.schedule.gate_id == gate.gate_id)
                    .count() as u32;
                if runs.saturating_add(1) <= gate.max_runs {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_convergence_before_gate_budget_exhaustion",
                    });
                }
                let failure_revision_id = FailureRevisionId::new(format!(
                    "epv1:{}",
                    stable_sha256(&[
                        "execution-protocol-v1:validation-run-budget-exhausted",
                        gate.gate_id.as_str(),
                        self.repository_revision.as_str(),
                        &gate.max_runs.to_string(),
                    ])
                ));
                Ok(ValidationConvergence::new(
                    failure_revision_id,
                    self.repository_revision.clone(),
                    ValidationConvergenceReason::GateRunBudgetExhausted {
                        gate_id: gate.gate_id.clone(),
                    },
                )?)
            }
            ProtocolStage::Repair => {
                self.require_repair_stage_without_active_node()?;
                let failure =
                    validation
                        .current_failure()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "validation_convergence_without_failure",
                        })?;
                let gate = validation.gates.get(&failure.gate_id).ok_or(
                    ProtocolViolation::ValidationContract {
                        code: "validation_convergence_gate_missing",
                    },
                )?;
                if let Some(exhausted_gate) =
                    validation_repair_rerun_budget_exhausted_gate(validation)
                {
                    return validation_gate_run_budget_convergence(
                        exhausted_gate,
                        &self.repository_revision,
                    );
                }
                let ranking = validation
                    .rankings
                    .get(&failure.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_convergence_without_ranking",
                    })?;
                let evaluation = validation
                    .eligibility
                    .get(&failure.failure_revision_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_convergence_without_eligibility",
                    })?;
                let plan = self
                    .planning
                    .as_ref()
                    .and_then(|planning| planning.accepted_plan.as_ref())
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_convergence_plan_missing",
                    })?;
                let baselines = self.repair_mutation_baselines(failure);
                if select_repair_target(
                    ranking, evaluation, failure, gate, plan, policy, &baselines,
                )?
                .is_some()
                {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "validation_convergence_with_eligible_repair",
                    });
                }
                Ok(ValidationConvergence::new(
                    failure.failure_revision_id.clone(),
                    self.repository_revision.clone(),
                    ValidationConvergenceReason::NoValidRepair,
                )?)
            }
            _ => Err(ProtocolViolation::ValidationContract {
                code: "validation_convergence_outside_validation_or_repair",
            }),
        }
    }

    pub(super) fn authoritative_repair_invalidation(
        &self,
        failure: &ValidationFailureRevisionV1,
        selection: &RepairTargetSelection,
    ) -> Result<ValidationInvalidation, ProtocolViolation> {
        let validation = self
            .validation
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_state_missing",
            })?;
        if validation.current_failure() != Some(failure)
            || selection.intent.failure_revision_id != failure.failure_revision_id
            || selection.intent.repository_revision != validation.repository_revision
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_invalidation_failure_binding_mismatch",
            });
        }
        let repair_node = self.nodes.get(&selection.repair_node.id).ok_or_else(|| {
            ProtocolViolation::UnknownNode {
                node_id: selection.repair_node.id.clone(),
            }
        })?;
        let NodeState::Succeeded { proof_id } = &repair_node.state else {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_invalidation_without_verified_repair",
            });
        };
        let proof = self
            .proofs
            .get(proof_id)
            .ok_or_else(|| ProtocolViolation::UnknownProof {
                proof_id: proof_id.clone(),
            })?;
        let evidence = self
            .mutation
            .current_target(&repair_node.id)
            .and_then(|target| target.verified.as_ref())
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_invalidation_repair_evidence_missing",
            })?;
        if proof.kind != ProofKind::RepairVerified
            || proof.node_ids != vec![repair_node.id.clone()]
            || proof.related_evidence_ids != vec![evidence.evidence_id.clone()]
            || evidence.node_id != repair_node.id
            || evidence.target_id != selection.intent.target_id
            || evidence.repository_revision_before != validation.repository_revision
            || evidence.repository_revision_after != self.repository_revision
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_invalidation_repair_binding_mismatch",
            });
        }
        let invalidated_evidence_ids = validation
            .evidence
            .values()
            .filter(|evidence| evidence.repository_revision == validation.repository_revision)
            .map(|evidence| evidence.evidence_id.clone())
            .collect::<BTreeSet<_>>();
        if invalidated_evidence_ids.is_empty() {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_invalidation_evidence_empty",
            });
        }
        Ok(ValidationInvalidation {
            failure_revision_id: failure.failure_revision_id.clone(),
            repair_intent_id: selection.intent.repair_intent_id.clone(),
            repository_revision_before: validation.repository_revision.clone(),
            repository_revision_after: self.repository_revision.clone(),
            invalidated_evidence_ids,
            verified_repair_evidence_id: evidence.evidence_id.clone(),
        })
    }

    pub(super) fn validation_pass_proof(
        &self,
        node_id: &NodeId,
    ) -> Result<ProofRecord, ProtocolViolation> {
        let validation = self
            .validation
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_state_missing",
            })?;
        let gate_ids =
            validation
                .node_gates
                .get(node_id)
                .ok_or(ProtocolViolation::ValidationContract {
                    code: "validation_node_has_no_gate",
                })?;
        let mut evidence_ids = Vec::with_capacity(gate_ids.len());
        for gate_id in gate_ids {
            let evidence = validation
                .current_evidence_by_gate
                .get(gate_id)
                .and_then(|evidence_id| validation.evidence.get(evidence_id))
                .filter(|evidence| {
                    evidence.repository_revision == self.repository_revision
                        && matches!(evidence.outcome, ValidationEvidenceOutcome::Passed)
                })
                .ok_or(ProtocolViolation::ValidationContract {
                    code: "validation_node_gate_not_passed",
                })?;
            evidence_ids.push(EvidenceId::new(evidence.evidence_id.as_str()));
        }
        evidence_ids.sort();
        let canonical =
            serde_json::to_string(&(node_id, &self.repository_revision, gate_ids, &evidence_ids))
                .map_err(|error| ProtocolViolation::EventSerialization {
                detail: error.to_string(),
            })?;
        let detail_hash =
            stable_sha256(&["execution-protocol-v1:validation-passed-proof", &canonical]);
        Ok(ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:validation-passed-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    node_id.as_str(),
                    &detail_hash,
                ])
            )),
            kind: ProofKind::ValidationPassed,
            repository_revision: self.repository_revision.clone(),
            node_ids: vec![node_id.clone()],
            related_proof_ids: self.latest_transition_proof.clone().into_iter().collect(),
            related_evidence_ids: evidence_ids,
            detail_hash,
        })
    }

    pub(super) fn validation_failure_proof(
        &self,
        failure: &ValidationFailureRevisionV1,
    ) -> Result<ProofRecord, ProtocolViolation> {
        let validation = self
            .validation
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_state_missing",
            })?;
        if validation.current_failure() != Some(failure) {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_failure_not_current",
            });
        }
        let evidence = validation
            .evidence
            .get(&failure.validation_evidence_id)
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_failure_evidence_missing",
            })?;
        let mut related_evidence_ids = evidence
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.diagnostic_id.clone())
            .collect::<Vec<_>>();
        related_evidence_ids.push(EvidenceId::new(evidence.evidence_id.as_str()));
        related_evidence_ids.sort();
        let canonical =
            serde_json::to_string(&(failure, &related_evidence_ids)).map_err(|error| {
                ProtocolViolation::EventSerialization {
                    detail: error.to_string(),
                }
            })?;
        let detail_hash =
            stable_sha256(&["execution-protocol-v1:validation-failure-proof", &canonical]);
        Ok(ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:validation-failure-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    failure.failure_revision_id.as_str(),
                    &detail_hash,
                ])
            )),
            kind: ProofKind::ValidationFailure,
            repository_revision: self.repository_revision.clone(),
            node_ids: vec![failure.node_id.clone()],
            related_proof_ids: self.latest_transition_proof.clone().into_iter().collect(),
            related_evidence_ids,
            detail_hash,
        })
    }

    pub(super) fn required_validation_proof(&self) -> Result<ProofRecord, ProtocolViolation> {
        let validation = self
            .validation
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_state_missing",
            })?;
        if validation.next_gate_id().is_some()
            || validation.active_failure.is_some()
            || validation.pending_rerun.is_some()
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "required_validation_not_complete",
            });
        }
        let node_ids = self
            .required_nodes(NodeKind::Validation)
            .into_iter()
            .map(|node| node.id.clone())
            .collect::<Vec<_>>();
        let related_proof_ids = node_ids
            .iter()
            .map(|node_id| {
                let node = self.nodes.get(node_id).expect("required node exists");
                let NodeState::Succeeded { proof_id } = &node.state else {
                    return Err(ProtocolViolation::ValidationContract {
                        code: "required_validation_node_not_succeeded",
                    });
                };
                Ok(proof_id.clone())
            })
            .collect::<Result<Vec<_>, ProtocolViolation>>()?;
        let related_evidence_ids = validation
            .current_evidence_by_gate
            .values()
            .map(|evidence_id| EvidenceId::new(evidence_id.as_str()))
            .collect::<Vec<_>>();
        let canonical = serde_json::to_string(&(
            &self.repository_revision,
            &node_ids,
            &related_proof_ids,
            &related_evidence_ids,
        ))
        .map_err(|error| ProtocolViolation::EventSerialization {
            detail: error.to_string(),
        })?;
        let detail_hash = stable_sha256(&[
            "execution-protocol-v1:required-validation-proof",
            &canonical,
        ]);
        Ok(ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:required-validation-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    &detail_hash,
                ])
            )),
            kind: ProofKind::RequiredValidationPassed,
            repository_revision: self.repository_revision.clone(),
            node_ids,
            related_proof_ids,
            related_evidence_ids,
            detail_hash,
        })
    }

    pub(super) fn validation_rerun_proof(
        &self,
        rerun: &ValidationRerunSchedule,
    ) -> Result<ProofRecord, ProtocolViolation> {
        let validation = self
            .validation
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_state_missing",
            })?;
        if validation.pending_rerun.as_ref() != Some(rerun)
            || rerun.repository_revision != self.repository_revision
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_rerun_not_current",
            });
        }
        let selection = validation
            .selections
            .get(&rerun.failure_revision_id)
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_rerun_selection_missing",
            })?;
        let gate = validation.gates.get(&rerun.originating_gate_id).ok_or(
            ProtocolViolation::ValidationContract {
                code: "validation_rerun_gate_missing",
            },
        )?;
        let repair_node = self.nodes.get(&selection.repair_node.id).ok_or_else(|| {
            ProtocolViolation::UnknownNode {
                node_id: selection.repair_node.id.clone(),
            }
        })?;
        let NodeState::Succeeded {
            proof_id: repair_proof_id,
        } = &repair_node.state
        else {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_rerun_repair_not_succeeded",
            });
        };
        let repair_proof =
            self.proofs
                .get(repair_proof_id)
                .ok_or_else(|| ProtocolViolation::UnknownProof {
                    proof_id: repair_proof_id.clone(),
                })?;
        if repair_proof.kind != ProofKind::RepairVerified
            || !repair_proof.node_ids.contains(&selection.repair_node.id)
            || !repair_proof
                .related_evidence_ids
                .contains(&rerun.verified_repair_evidence_id)
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_rerun_without_verified_repair",
            });
        }
        let mut related_evidence_ids = rerun
            .invalidated_evidence_ids
            .iter()
            .map(|evidence_id| EvidenceId::new(evidence_id.as_str()))
            .collect::<Vec<_>>();
        related_evidence_ids.push(rerun.rerun_id.clone());
        related_evidence_ids.push(rerun.verified_repair_evidence_id.clone());
        related_evidence_ids.sort();
        related_evidence_ids.dedup();
        let detail_hash = stable_sha256(&[
            "execution-protocol-v1:validation-rerun-proof",
            &serde_json::to_string(&(rerun, repair_proof_id, &related_evidence_ids)).map_err(
                |error| ProtocolViolation::EventSerialization {
                    detail: error.to_string(),
                },
            )?,
        ]);
        Ok(ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:validation-rerun-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    rerun.rerun_id.as_str(),
                    &detail_hash,
                ])
            )),
            kind: ProofKind::ValidationRerunScheduled,
            repository_revision: self.repository_revision.clone(),
            node_ids: vec![gate.node_id.clone()],
            related_proof_ids: vec![repair_proof_id.clone()],
            related_evidence_ids,
            detail_hash,
        })
    }

    pub(super) fn authoritative_validation_step(&self) -> ValidationStep {
        let Some(validation) = &self.validation else {
            return ValidationStep::ScheduleGate;
        };
        if validation.convergence.is_some() {
            return ValidationStep::Completed;
        }
        if validation.current_failure().is_some() {
            return ValidationStep::DiagnoseFailure;
        }
        let Some(node) = self.active_node() else {
            return if validation.next_gate().is_some() {
                ValidationStep::ScheduleGate
            } else {
                ValidationStep::AllRequiredPassed
            };
        };
        if node.kind != NodeKind::Validation {
            return ValidationStep::ScheduleGate;
        }
        let Some(gate) = validation.next_gate() else {
            return ValidationStep::Completed;
        };
        if gate.node_id != node.id {
            return ValidationStep::Completed;
        }
        let Some(run) = validation.run_for_gate(&gate.gate_id) else {
            return ValidationStep::ScheduleGate;
        };
        if run.evidence.as_ref().is_some_and(|evidence| {
            matches!(
                evidence.outcome,
                ValidationEvidenceOutcome::DomainFailed { .. }
            )
        }) {
            ValidationStep::DiagnoseFailure
        } else if run.completed.is_some() {
            ValidationStep::Completed
        } else {
            ValidationStep::Running
        }
    }

    pub(super) fn refresh_validation_step(&mut self) {
        self.position = match self.stage() {
            ProtocolStage::Validation => {
                ProtocolPosition::Validation(self.authoritative_validation_step())
            }
            ProtocolStage::Repair => ProtocolPosition::Repair(self.authoritative_repair_step()),
            _ => return,
        };
    }

    pub(super) fn require_failed_validation_proof(
        &self,
        proof: &ProofRecord,
    ) -> Result<(), ProtocolViolation> {
        self.require_stage_for_proof(proof, ProtocolStage::Validation)?;
        let [node_id] = proof.node_ids.as_slice() else {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "exactly_one_validation_node_required",
            });
        };
        let node = self
            .nodes
            .get(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        if node.kind != NodeKind::Validation
            || !matches!(node.state, NodeState::FailedRecoverable { .. })
        {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "validation_node_is_not_recoverably_failed",
            });
        }
        Ok(())
    }

    pub(super) fn validate_required_validation_proof(
        &self,
        proof: &ProofRecord,
    ) -> Result<(), ProtocolViolation> {
        self.require_stage_for_proof(proof, ProtocolStage::Validation)?;
        let required = self
            .required_nodes(NodeKind::Validation)
            .into_iter()
            .map(|node| node.id.clone())
            .collect::<BTreeSet<_>>();
        let supplied = proof.node_ids.iter().cloned().collect::<BTreeSet<_>>();
        if required.is_empty() || supplied != required {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "required_validation_node_set_mismatch",
            });
        }
        for node_id in required {
            let node = self.nodes.get(&node_id).expect("required node exists");
            let Some(ProofKind::ValidationPassed) = self.succeeded_proof_kind(node) else {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof.id.clone(),
                    code: "required_validation_not_passed",
                });
            };
            let NodeState::Succeeded { proof_id } = &node.state else {
                unreachable!("proof kind came from a succeeded node")
            };
            if self
                .proofs
                .get(proof_id)
                .is_none_or(|validation| validation.repository_revision != self.repository_revision)
            {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof.id.clone(),
                    code: "required_validation_is_stale",
                });
            }
        }
        Ok(())
    }

    pub(super) fn validate_validation_rerun_proof(
        &self,
        proof: &ProofRecord,
    ) -> Result<(), ProtocolViolation> {
        self.require_stage_for_proof(proof, ProtocolStage::Repair)?;
        let Some(current_failure_id) = self.latest_transition_proof.as_ref() else {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "current_validation_failure_proof_missing",
            });
        };
        let Some(current_failure) = self.proofs.get(current_failure_id) else {
            return Err(ProtocolViolation::UnknownProof {
                proof_id: current_failure_id.clone(),
            });
        };
        if current_failure.kind != ProofKind::ValidationFailure {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "current_validation_failure_proof_missing",
            });
        }
        let [originating_validation_id] = current_failure.node_ids.as_slice() else {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "originating_validation_gate_missing",
            });
        };
        let Some(originating_validation) = self.nodes.get(originating_validation_id) else {
            return Err(ProtocolViolation::UnknownNode {
                node_id: originating_validation_id.clone(),
            });
        };
        let [scheduled_validation_id] = proof.node_ids.as_slice() else {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "originating_validation_gate_mismatch",
            });
        };
        if originating_validation.kind != NodeKind::Validation
            || !matches!(
                originating_validation.state,
                NodeState::FailedRecoverable { .. }
            )
            || scheduled_validation_id != originating_validation_id
        {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "originating_validation_gate_mismatch",
            });
        }

        let repair_nodes = self
            .event_log
            .iter()
            .filter_map(|stored| match &stored.envelope.payload {
                DomainEvent::Graph(GraphEvent::ValidationRepairNodeAdded {
                    eligibility_proof_id,
                    node,
                }) if self
                    .proofs
                    .get(eligibility_proof_id)
                    .is_some_and(|eligibility| {
                        eligibility.kind == ProofKind::RepairEligibility
                            && eligibility.related_proof_ids.contains(current_failure_id)
                    }) =>
                {
                    Some(node.id.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let [repair_node_id] = repair_nodes.as_slice() else {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "selected_repair_node_missing",
            });
        };
        let repair_node =
            self.nodes
                .get(repair_node_id)
                .ok_or_else(|| ProtocolViolation::UnknownNode {
                    node_id: repair_node_id.clone(),
                })?;
        let NodeState::Succeeded {
            proof_id: repair_proof_id,
        } = &repair_node.state
        else {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "selected_repair_node_not_verified",
            });
        };
        let repair_proof =
            self.proofs
                .get(repair_proof_id)
                .ok_or_else(|| ProtocolViolation::UnknownProof {
                    proof_id: repair_proof_id.clone(),
                })?;
        let [scheduled_repair_proof_id] = proof.related_proof_ids.as_slice() else {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "verified_repair_proof_mismatch",
            });
        };
        if !repair_node.required
            || repair_node.kind != NodeKind::ValidationRepair
            || repair_proof.kind != ProofKind::RepairVerified
            || !repair_proof.node_ids.contains(repair_node_id)
            || scheduled_repair_proof_id != repair_proof_id
        {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "verified_repair_proof_mismatch",
            });
        }
        Ok(())
    }

    pub(super) fn add_validation_repair_node(
        &mut self,
        eligibility_proof_id: &ProofId,
        node: &NodeSpec,
    ) -> Result<(), ProtocolViolation> {
        if self.stage() != ProtocolStage::Repair {
            return Err(ProtocolViolation::WrongPosition {
                node_id: node.id.clone(),
                position: self.stage(),
            });
        }
        if self.proof_kind(eligibility_proof_id) != Some(ProofKind::RepairEligibility) {
            return Err(ProtocolViolation::MissingTransitionProof {
                required: ProofKind::RepairEligibility,
            });
        }
        if let Some(validation) = &self.validation {
            let failure_id = validation.active_failure.as_ref().ok_or(
                ProtocolViolation::ValidationContract {
                    code: "repair_node_without_active_failure",
                },
            )?;
            let selection = validation.selections.get(failure_id).ok_or(
                ProtocolViolation::ValidationContract {
                    code: "repair_node_without_authoritative_selection",
                },
            )?;
            let expected_proof = self.repair_eligibility_proof(selection)?;
            if node != &selection.repair_node
                || eligibility_proof_id != &expected_proof.id
                || self.proofs.get(eligibility_proof_id) != Some(&expected_proof)
            {
                return Err(ProtocolViolation::ValidationContract {
                    code: "repair_node_not_authoritative_selection",
                });
            }
        }
        let Some(current_failure_id) = self.latest_transition_proof.as_ref() else {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: eligibility_proof_id.clone(),
                code: "current_validation_failure_proof_missing",
            });
        };
        if self
            .proofs
            .get(eligibility_proof_id)
            .is_none_or(|eligibility| !eligibility.related_proof_ids.contains(current_failure_id))
        {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: eligibility_proof_id.clone(),
                code: "repair_eligibility_not_bound_to_current_failure",
            });
        }
        if node.kind != NodeKind::ValidationRepair {
            return Err(ProtocolViolation::InvalidGraph {
                code: "repair_node_kind_mismatch",
                node_id: Some(node.id.clone()),
            });
        }
        if !node.required || !node.dependencies.is_empty() {
            return Err(ProtocolViolation::InvalidGraph {
                code: "repair_node_must_be_required_and_independent",
                node_id: Some(node.id.clone()),
            });
        }
        if self.event_log.iter().any(|stored| {
            matches!(
                &stored.envelope.payload,
                DomainEvent::Graph(GraphEvent::ValidationRepairNodeAdded {
                    eligibility_proof_id: recorded_eligibility,
                    ..
                }) if self.proofs.get(recorded_eligibility).is_some_and(|eligibility| {
                    eligibility.related_proof_ids.contains(current_failure_id)
                })
            )
        }) {
            return Err(ProtocolViolation::InvalidGraph {
                code: "repair_node_already_selected_for_failure",
                node_id: Some(node.id.clone()),
            });
        }
        if self.nodes.contains_key(&node.id) {
            return Err(ProtocolViolation::DuplicateNode {
                node_id: node.id.clone(),
            });
        }
        self.validate_node_budget(node)?;
        for dependency in &node.dependencies {
            if !self.nodes.contains_key(dependency) {
                return Err(ProtocolViolation::InvalidGraph {
                    code: "unknown_dependency",
                    node_id: Some(node.id.clone()),
                });
            }
        }
        self.node_order.push(node.id.clone());
        self.nodes
            .insert(node.id.clone(), ExecutionNode::from(node.clone()));
        self.refresh_ready_nodes();
        Ok(())
    }

    pub(super) fn authoritative_validation_terminal_result(
        &self,
    ) -> Result<CanonicalResult, ProtocolViolation> {
        let validation = self
            .validation
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_state_missing",
            })?;
        let convergence =
            validation
                .convergence
                .as_ref()
                .ok_or(ProtocolViolation::ValidationContract {
                    code: "validation_terminal_without_convergence",
                })?;
        convergence.validate()?;
        if convergence.repository_revision != self.repository_revision {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_terminal_revision_mismatch",
            });
        }
        let (mission, process_health, reason_code) =
            match &convergence.reason {
                ValidationConvergenceReason::NoValidRepair => {
                    let failure = validation
                        .failures
                        .get(&convergence.failure_revision_id)
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "validation_terminal_failure_missing",
                        })?;
                    let code = "validation_no_valid_repair";
                    (
                        MissionResult::NoValidRepair {
                            failure: FirstFatalBlocker {
                                category: "validation".into(),
                                code: code.into(),
                                node_id: Some(failure.node_id.clone()),
                            },
                        },
                        ProcessHealth::Healthy,
                        code,
                    )
                }
                ValidationConvergenceReason::GateRunBudgetExhausted { gate_id } => {
                    let gate = validation.gates.get(gate_id).ok_or(
                        ProtocolViolation::ValidationContract {
                            code: "validation_terminal_gate_missing",
                        },
                    )?;
                    let code = "validation_gate_run_budget_exhausted";
                    (
                        MissionResult::BudgetBlocked {
                            node_id: gate.node_id.clone(),
                            failure: FirstFatalBlocker {
                                category: "budget".into(),
                                code: code.into(),
                                node_id: Some(gate.node_id.clone()),
                            },
                        },
                        ProcessHealth::Healthy,
                        code,
                    )
                }
                ValidationConvergenceReason::InfrastructureFailure {
                    kind: ValidationInfrastructureFailureKind::Canceled,
                    run_id,
                } => {
                    let _run = validation.runs.get(run_id).ok_or(
                        ProtocolViolation::ValidationContract {
                            code: "validation_terminal_run_missing",
                        },
                    )?;
                    let code = "validation_process_canceled";
                    (
                        MissionResult::Canceled {
                            cancellation_reason_code: code.into(),
                        },
                        ProcessHealth::Healthy,
                        code,
                    )
                }
                ValidationConvergenceReason::InfrastructureFailure { kind, run_id } => {
                    let run = validation.runs.get(run_id).ok_or(
                        ProtocolViolation::ValidationContract {
                            code: "validation_terminal_run_missing",
                        },
                    )?;
                    let code = match kind {
                        ValidationInfrastructureFailureKind::Spawn => {
                            "validation_process_spawn_failed"
                        }
                        ValidationInfrastructureFailureKind::Timeout => {
                            "validation_process_timeout"
                        }
                        ValidationInfrastructureFailureKind::Journal => {
                            "validation_process_journal_failed"
                        }
                        ValidationInfrastructureFailureKind::Transport => {
                            "validation_process_transport_failed"
                        }
                        ValidationInfrastructureFailureKind::Canceled => unreachable!(
                            "validation cancellation is handled as a canonical canceled mission"
                        ),
                        ValidationInfrastructureFailureKind::LeaseLost => {
                            "validation_process_lease_lost"
                        }
                    };
                    (
                        MissionResult::InfrastructureFailed {
                            failure: FirstFatalBlocker {
                                category: "infrastructure".into(),
                                code: code.into(),
                                node_id: Some(run.request.schedule.node_id.clone()),
                            },
                        },
                        ProcessHealth::Failed { code: code.into() },
                        code,
                    )
                }
            };
        Ok(CanonicalResult {
            mission,
            process_health,
            reason_code: reason_code.into(),
            repository_revision: self.repository_revision.clone(),
            remaining_work: self.unresolved_required_nodes().into_iter().collect(),
        })
    }
}
