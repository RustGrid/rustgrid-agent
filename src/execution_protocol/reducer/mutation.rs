use super::*;

impl ExecutionState {
    pub(super) fn mutation_verification_proof(
        &self,
        evidence: &MutationVerificationEvidence,
    ) -> Result<ProofRecord, ProtocolViolation> {
        self.validate_mutation_verification_chain(evidence)?;
        if evidence.repository_revision_after != self.repository_revision {
            return Err(ProtocolViolation::MutationContract {
                code: "mutation_proof_repository_revision_mismatch",
            });
        }
        let related_proof_ids = if self
            .nodes
            .get(&evidence.node_id)
            .is_some_and(|node| node.kind == NodeKind::ValidationRepair)
        {
            let validation =
                self.validation
                    .as_ref()
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_mutation_proof_validation_state_missing",
                    })?;
            let failure =
                validation
                    .current_failure()
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_mutation_proof_failure_missing",
                    })?;
            let selection = validation
                .selections
                .get(&failure.failure_revision_id)
                .filter(|selection| selection.repair_node.id == evidence.node_id)
                .ok_or(ProtocolViolation::ValidationContract {
                    code: "repair_mutation_proof_selection_missing",
                })?;
            let eligibility = self.repair_eligibility_proof(selection)?;
            if self.proofs.get(&eligibility.id) != Some(&eligibility) {
                return Err(ProtocolViolation::ValidationContract {
                    code: "repair_mutation_proof_eligibility_missing",
                });
            }
            vec![eligibility.id]
        } else {
            self.latest_transition_proof
                .as_ref()
                .filter(|proof_id| self.proof_kind(proof_id) == Some(ProofKind::PlanAccepted))
                .cloned()
                .into_iter()
                .collect::<Vec<_>>()
        };
        let detail_hash = stable_sha256(&[
            "execution-protocol-v1:mutation-verification-proof",
            evidence.evidence_id.as_str(),
            &evidence.detail_hash,
            evidence.repository_revision_before.as_str(),
            evidence.repository_revision_after.as_str(),
        ]);
        Ok(ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:mutation-verification-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    evidence.node_id.as_str(),
                    evidence.evidence_id.as_str(),
                    &detail_hash,
                ])
            )),
            kind: ProofKind::MutationVerified,
            repository_revision: evidence.repository_revision_after.clone(),
            node_ids: vec![evidence.node_id.clone()],
            related_proof_ids,
            related_evidence_ids: vec![evidence.evidence_id.clone()],
            detail_hash,
        })
    }

    pub(super) fn validate_mutation_verification_chain(
        &self,
        evidence: &MutationVerificationEvidence,
    ) -> Result<(), ProtocolViolation> {
        evidence.validate()?;
        let (node, target, context) =
            self.mutation_binding(&evidence.node_id, &evidence.context_manifest_id)?;
        let feasibility = self
            .event_log
            .iter()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::FeasibilityEvaluated { feasibility })
                    if feasibility.node_id == node.id
                        && feasibility.context_manifest_id == context.context_manifest_id =>
                {
                    Some(feasibility)
                }
                _ => None,
            })
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_verification_feasibility_missing",
            })?;
        let candidate = self
            .mutation_candidate(&evidence.candidate_id)
            .map_err(|_| ProtocolViolation::MutationContract {
                code: "mutation_verification_candidate_missing",
            })?;
        let prepared = self.mutation_action(&candidate.action_id).map_err(|_| {
            ProtocolViolation::MutationContract {
                code: "mutation_verification_action_missing",
            }
        })?;
        if prepared.policy.attempt_id != evidence.attempt_id {
            return Err(ProtocolViolation::MutationContract {
                code: "mutation_verification_action_attempt_mismatch",
            });
        }
        prepared.validate_against(node, &target, context, feasibility)?;
        candidate.validate_against(prepared, &target)?;
        let (apply, application) = self
            .event_log
            .iter()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::ApplicationObserved {
                    request,
                    observation,
                }) if request.application_id == evidence.application_id => {
                    Some((request, observation))
                }
                _ => None,
            })
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_verification_application_missing",
            })?;
        let expected_apply = MutationApplyRequest::new(prepared, candidate, &target, context)?;
        if apply != &expected_apply {
            return Err(ProtocolViolation::MutationContract {
                code: "mutation_verification_apply_chain_mismatch",
            });
        }
        application.validate_against(apply)?;
        let verify = MutationVerifyRequest::new(apply, application)?;
        if evidence.verification_request_id != verify.request_id
            || evidence.application_id != verify.application_id
            || evidence.node_id != verify.node_id
            || evidence.target_id != verify.target_id
            || evidence.context_manifest_id != verify.context_manifest_id
            || evidence.candidate_id != verify.candidate_id
            || evidence.repository_revision_before != verify.repository_revision
            || evidence.repository_fingerprint_before != verify.repository_fingerprint
            || evidence.changed_paths != verify.owned_paths
            || evidence
                .path_transitions
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>()
                != verify.owned_paths
            || !operation_transition_is_verified(&candidate.operation, &evidence.path_transitions)
        {
            return Err(ProtocolViolation::MutationContract {
                code: "mutation_verification_chain_mismatch",
            });
        }
        Ok(())
    }

    pub(super) fn apply_mutation_event(
        &mut self,
        event: &MutationEvent,
    ) -> Result<(), ProtocolViolation> {
        if !matches!(
            self.stage(),
            ProtocolStage::Implementation | ProtocolStage::Repair
        ) {
            return Err(ProtocolViolation::MutationContract {
                code: "mutation_event_outside_target_execution",
            });
        }
        self.validate_mutation_event_authority(event)?;
        let next_repository_revision = match event {
            MutationEvent::MutationVerified { evidence } => {
                self.validate_mutation_verification_chain(evidence)?;
                if evidence.repository_revision_before != self.repository_revision {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_verification_revision_mismatch",
                    });
                }
                Some(evidence.repository_revision_after.clone())
            }
            MutationEvent::ConvergenceEvaluated { convergence }
                if convergence.repository_revision_after != self.repository_revision =>
            {
                Some(convergence.repository_revision_after.clone())
            }
            _ => None,
        };
        self.mutation.apply(event)?;
        if let Some(repository_revision) = next_repository_revision {
            self.repository_revision = repository_revision;
        }
        self.refresh_implementation_step();
        self.refresh_validation_step();
        Ok(())
    }

    pub(super) fn validate_mutation_event_authority(
        &self,
        event: &MutationEvent,
    ) -> Result<(), ProtocolViolation> {
        match event {
            MutationEvent::FeasibilityEvaluated { feasibility } => {
                let (node, target, context) =
                    self.mutation_binding(&feasibility.node_id, &feasibility.context_manifest_id)?;
                if feasibility.repository_revision != self.repository_revision
                    || feasibility != &evaluate_mutation_feasibility(node, &target, context)?
                {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_feasibility_not_authoritative",
                    });
                }
            }
            MutationEvent::AttemptPolicySelected { policy } => {
                let (node, target, context) =
                    self.mutation_binding(&policy.node_id, &policy.context_manifest_id)?;
                let feasibility =
                    self.mutation_feasibility(&policy.node_id, &policy.context_manifest_id)?;
                policy.validate_against(node, &target, context, feasibility)?;
                let previous =
                    self.event_log
                        .iter()
                        .rev()
                        .find_map(|stored| match &stored.envelope.payload {
                            DomainEvent::Mutation(MutationEvent::AttemptPolicySelected {
                                policy,
                            }) if policy.node_id == node.id => Some(policy),
                            _ => None,
                        });
                let expected = if let Some(previous) = previous {
                    let failure = self.mutation_failure(&previous.attempt_id)?;
                    if previous.context_manifest_id != context.context_manifest_id {
                        if failure.repository_drift.as_ref().is_none_or(|drift| {
                            drift.observed_revision != context.repository_revision
                        }) {
                            return Err(ProtocolViolation::MutationContract {
                                code: "mutation_rebuilt_context_not_authoritative",
                            });
                        }
                        let previous_context = self
                            .prepared_mutation_context(&previous.context_manifest_id)
                            .ok_or(ProtocolViolation::MutationContract {
                                code: "mutation_rebuilt_previous_context_missing",
                            })?;
                        select_rebuilt_mutation_policy(
                            &self.execution_id,
                            self.execution_attempt,
                            node,
                            &target,
                            context,
                            feasibility,
                            &previous_context.manifest,
                            previous,
                            failure,
                        )?
                    } else {
                        match select_mutation_recovery(
                            node,
                            &target,
                            context,
                            feasibility,
                            previous,
                            failure,
                        )? {
                            MutationRecoveryDecision::ModelRetry { policy }
                            | MutationRecoveryDecision::SelectFallback { policy } => policy,
                            _ => {
                                return Err(ProtocolViolation::MutationContract {
                                    code: "mutation_fallback_policy_not_authoritative",
                                });
                            }
                        }
                    }
                } else {
                    select_initial_mutation_policy(
                        &self.execution_id,
                        self.execution_attempt,
                        node,
                        &target,
                        context,
                        feasibility,
                    )?
                };
                if policy != &expected {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_policy_not_authoritative",
                    });
                }
            }
            MutationEvent::ActionPrepared { prepared } => {
                let (node, target, context) = self.mutation_binding(
                    &prepared.policy.node_id,
                    &prepared.policy.context_manifest_id,
                )?;
                let feasibility = self.mutation_feasibility(
                    &prepared.policy.node_id,
                    &prepared.policy.context_manifest_id,
                )?;
                let policy = self.mutation_policy(&prepared.policy.attempt_id)?;
                if policy != &prepared.policy {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_action_policy_mismatch",
                    });
                }
                let attempt = self.mutation.attempt(&policy.attempt_id).ok_or(
                    ProtocolViolation::MutationContract {
                        code: "mutation_action_attempt_missing",
                    },
                )?;
                let (action_index, prior_released_action_id) = attempt
                    .next_action_binding()?
                    .ok_or(ProtocolViolation::MutationContract {
                        code: "mutation_action_not_authorized",
                    })?;
                let remaining = self.planning_budget_remaining(&node.id)?;
                if MutationAdmissionBudgetRemaining::new(
                    remaining.model_calls,
                    remaining.cost_micros,
                    remaining.duration_ms,
                )
                .is_exhausted()
                {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_action_after_admission_budget_exhaustion",
                    });
                }
                let expected = build_prepared_mutation_action_retry(
                    node,
                    &target,
                    context,
                    feasibility,
                    policy.clone(),
                    action_index,
                    prior_released_action_id,
                    remaining.cost_micros,
                    remaining.duration_ms,
                )?;
                if **prepared != expected {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_action_not_authoritative",
                    });
                }
            }
            MutationEvent::ActionReleased { action_id } => {
                let prepared = self.mutation_action(action_id)?;
                let record = self
                    .budgets
                    .model_calls
                    .get(&prepared.admission.call_id)
                    .ok_or_else(|| ProtocolViolation::ModelCallLifecycle {
                        call_id: prepared.admission.call_id.clone(),
                        code: "mutation_action_release_without_call",
                    })?;
                if record.state != ModelCallState::ReconciledReleased {
                    return Err(ProtocolViolation::ModelCallLifecycle {
                        call_id: prepared.admission.call_id.clone(),
                        code: "mutation_action_release_before_reconciliation",
                    });
                }
            }
            MutationEvent::ActionRejected { failure } => {
                if self.mutation_failure(&failure.attempt_id).is_ok() {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_attempt_failure_already_recorded",
                    });
                }
                if failure.candidate_id.is_some()
                    || self.event_log.iter().any(|stored| {
                        matches!(
                            &stored.envelope.payload,
                            DomainEvent::Mutation(MutationEvent::CandidateRecorded { candidate })
                                if candidate.attempt_id == failure.attempt_id
                        )
                    })
                {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_action_rejection_after_candidate",
                    });
                }
                let policy = self.mutation_policy(&failure.attempt_id)?;
                let (_, _, context) =
                    self.mutation_binding(&failure.node_id, &failure.context_manifest_id)?;
                failure.validate_against(policy, context)?;
                let prepared = self.mutation_action_for_attempt(&failure.attempt_id)?;
                let record = self
                    .budgets
                    .model_calls
                    .get(&prepared.admission.call_id)
                    .ok_or_else(|| ProtocolViolation::ModelCallLifecycle {
                        call_id: prepared.admission.call_id.clone(),
                        code: "mutation_rejection_without_call",
                    })?;
                if !matches!(record.state, ModelCallState::ReconciledConsumed { .. }) {
                    return Err(ProtocolViolation::ModelCallLifecycle {
                        call_id: prepared.admission.call_id.clone(),
                        code: "mutation_rejection_before_consumed_reconciliation",
                    });
                }
            }
            MutationEvent::CandidateRecorded { candidate } => {
                if self.mutation_failure(&candidate.attempt_id).is_ok() {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_candidate_after_attempt_failure",
                    });
                }
                let prepared = self.mutation_action(&candidate.action_id)?;
                if prepared.policy.attempt_id != candidate.attempt_id {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_candidate_action_attempt_mismatch",
                    });
                }
                let (_, target, _) =
                    self.mutation_binding(&candidate.node_id, &candidate.context_manifest_id)?;
                candidate.validate_against(prepared, &target)?;
                let record = self
                    .budgets
                    .model_calls
                    .get(&prepared.admission.call_id)
                    .ok_or_else(|| ProtocolViolation::ModelCallLifecycle {
                        call_id: prepared.admission.call_id.clone(),
                        code: "mutation_candidate_without_call",
                    })?;
                if !matches!(record.state, ModelCallState::ReconciledConsumed { .. }) {
                    return Err(ProtocolViolation::ModelCallLifecycle {
                        call_id: prepared.admission.call_id.clone(),
                        code: "mutation_candidate_before_consumed_reconciliation",
                    });
                }
            }
            MutationEvent::AttemptFailed { failure } => {
                if self.mutation_failure(&failure.attempt_id).is_ok() {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_attempt_failure_already_recorded",
                    });
                }
                let policy = self.mutation_policy(&failure.attempt_id)?;
                let (_, _, context) =
                    self.mutation_binding(&failure.node_id, &failure.context_manifest_id)?;
                failure.validate_against(policy, context)?;
                let candidate_id =
                    failure
                        .candidate_id
                        .as_ref()
                        .ok_or(ProtocolViolation::MutationContract {
                            code: "mutation_attempt_failure_without_candidate",
                        })?;
                let candidate = self.mutation_candidate(candidate_id).map_err(|_| {
                    ProtocolViolation::MutationContract {
                        code: "mutation_failure_candidate_missing",
                    }
                })?;
                if candidate.attempt_id != policy.attempt_id
                    || candidate.node_id != failure.node_id
                    || candidate.target_id != failure.target_id
                    || candidate.context_manifest_id != failure.context_manifest_id
                    || failure.strategy != Some(candidate.strategy)
                {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_failure_candidate_binding_mismatch",
                    });
                }
                let application =
                    self.event_log
                        .iter()
                        .rev()
                        .find_map(|stored| match &stored.envelope.payload {
                            DomainEvent::Mutation(MutationEvent::ApplicationObserved {
                                request,
                                observation,
                            }) if request.candidate_id == candidate.candidate_id => {
                                Some(observation)
                            }
                            _ => None,
                        });
                if !mutation_failure_matches_stage(failure, Some(candidate), application) {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_attempt_failure_stage_mismatch",
                    });
                }
            }
            MutationEvent::ApplicationObserved {
                request,
                observation,
            } => {
                if self.mutation_failure(&request.attempt_id).is_ok() {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_application_after_attempt_failure",
                    });
                }
                let candidate = self.mutation_candidate(&request.candidate_id)?;
                let prepared = self.mutation_action(&candidate.action_id)?;
                if prepared.policy.attempt_id != request.attempt_id {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_apply_action_attempt_mismatch",
                    });
                }
                let (_, target, context) =
                    self.mutation_binding(&request.node_id, &request.context_manifest_id)?;
                let expected = MutationApplyRequest::new(prepared, candidate, &target, context)?;
                if request != &expected {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_apply_request_not_authoritative",
                    });
                }
                observation.validate_against(request)?;
            }
            MutationEvent::MutationVerified { evidence } => {
                if self.mutation_failure(&evidence.attempt_id).is_ok() {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_verification_after_attempt_failure",
                    });
                }
                self.validate_mutation_verification_chain(evidence)?;
            }
            MutationEvent::ConvergenceEvaluated { convergence } => {
                let policy = self.mutation_policy(&convergence.final_attempt_id)?;
                let failure = self.mutation_failure(&convergence.final_attempt_id)?;
                let node = self.nodes.get(&policy.node_id).ok_or_else(|| {
                    ProtocolViolation::UnknownNode {
                        node_id: policy.node_id.clone(),
                    }
                })?;
                let (_, target, context) =
                    self.mutation_binding(&policy.node_id, &policy.context_manifest_id)?;
                let feasibility =
                    self.mutation_feasibility(&policy.node_id, &policy.context_manifest_id)?;
                let (failure_revision_id, reason) = match select_mutation_recovery(
                    node,
                    &target,
                    context,
                    feasibility,
                    policy,
                    failure,
                )? {
                    MutationRecoveryDecision::NoSafeFallback {
                        failure_revision_id,
                        reason,
                    } => (failure_revision_id, reason),
                    MutationRecoveryDecision::RebuildContext { .. }
                        if node.kind == NodeKind::ValidationRepair =>
                    {
                        (
                            failure.failure_revision_id.clone(),
                            MutationConvergenceReason::ContextRebuildUnavailable,
                        )
                    }
                    _ => {
                        return Err(ProtocolViolation::MutationContract {
                            code: "mutation_convergence_not_authoritative",
                        });
                    }
                };
                if failure_revision_id != failure.failure_revision_id
                    || convergence != &MutationConvergence::new(policy, failure, reason)?
                {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_convergence_not_authoritative",
                    });
                }
            }
            MutationEvent::ReadinessConvergenceEvaluated { convergence } => {
                let (node, _, _) =
                    self.mutation_binding(&convergence.node_id, &convergence.context_manifest_id)?;
                let feasibility = self
                    .mutation_feasibility(&convergence.node_id, &convergence.context_manifest_id)?;
                if convergence.execution_id != self.execution_id
                    || convergence.execution_attempt != self.execution_attempt
                    || convergence.repository_revision != self.repository_revision
                    || convergence.feasibility_hash != feasibility.feasibility_hash
                {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_readiness_convergence_not_authoritative",
                    });
                }
                let expected = match &convergence.reason {
                    MutationReadinessConvergenceReason::NoFeasibleStrategy => {
                        MutationReadinessConvergence::no_feasible_strategy(
                            &self.execution_id,
                            self.execution_attempt,
                            feasibility,
                        )?
                    }
                    MutationReadinessConvergenceReason::AdmissionBudgetExhausted { .. } => {
                        let attempt_id = convergence.attempt_id.as_ref().ok_or(
                            ProtocolViolation::MutationContract {
                                code: "mutation_readiness_policy_missing",
                            },
                        )?;
                        let policy = self.mutation_policy(attempt_id)?;
                        let remaining = self.planning_budget_remaining(&node.id)?;
                        MutationReadinessConvergence::admission_budget_exhausted(
                            policy,
                            feasibility,
                            MutationAdmissionBudgetRemaining::new(
                                remaining.model_calls,
                                remaining.cost_micros,
                                remaining.duration_ms,
                            ),
                        )?
                    }
                    MutationReadinessConvergenceReason::UncontactedActionRetryExhausted {
                        ..
                    } => {
                        let attempt_id = convergence.attempt_id.as_ref().ok_or(
                            ProtocolViolation::MutationContract {
                                code: "mutation_readiness_policy_missing",
                            },
                        )?;
                        let policy = self.mutation_policy(attempt_id)?;
                        let attempt = self.mutation.attempt(attempt_id).ok_or(
                            ProtocolViolation::MutationContract {
                                code: "mutation_readiness_attempt_missing",
                            },
                        )?;
                        MutationReadinessConvergence::uncontacted_action_retry_exhausted(
                            policy,
                            feasibility,
                            attempt.released_action_count(),
                            attempt
                                .last_released_action_id()
                                .ok_or(ProtocolViolation::MutationContract {
                                    code: "mutation_last_released_action_missing",
                                })?
                                .clone(),
                        )?
                    }
                };
                if convergence != &expected {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_readiness_convergence_not_authoritative",
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn mutation_binding(
        &self,
        node_id: &NodeId,
        context_manifest_id: &ContextManifestId,
    ) -> Result<(&ExecutionNode, PlannedTargetV1, &TargetContextManifest), ProtocolViolation> {
        let node = self
            .nodes
            .get(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        if !matches!(node.state, NodeState::Active { .. }) {
            return Err(ProtocolViolation::MutationContract {
                code: "mutation_owner_not_active",
            });
        }
        let plan = self
            .planning
            .as_ref()
            .and_then(|planning| planning.accepted_plan.as_ref())
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_plan_target_missing",
            })?;
        let (target, context) = match node.kind {
            NodeKind::Implementation => {
                let implementation = self.implementation.as_ref().ok_or(
                    ProtocolViolation::ImplementationContract {
                        code: "implementation_state_missing",
                    },
                )?;
                let context = implementation.context_for_node(node_id).ok_or(
                    ProtocolViolation::MutationContract {
                        code: "mutation_current_context_missing",
                    },
                )?;
                let target_id = implementation.node_targets.get(node_id).ok_or(
                    ProtocolViolation::MutationContract {
                        code: "mutation_target_mapping_missing",
                    },
                )?;
                let target = plan
                    .targets
                    .iter()
                    .find(|target| &target.target_id == target_id)
                    .cloned()
                    .ok_or(ProtocolViolation::MutationContract {
                        code: "mutation_plan_target_missing",
                    })?;
                (target, context)
            }
            NodeKind::ValidationRepair => {
                if self.stage() != ProtocolStage::Repair {
                    return Err(ProtocolViolation::MutationContract {
                        code: "repair_mutation_owner_outside_repair",
                    });
                }
                let validation =
                    self.validation
                        .as_ref()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "validation_state_missing",
                        })?;
                let failure =
                    validation
                        .current_failure()
                        .ok_or(ProtocolViolation::ValidationContract {
                            code: "repair_mutation_without_failure",
                        })?;
                let selection = validation
                    .selections
                    .get(&failure.failure_revision_id)
                    .filter(|selection| selection.repair_node.id == *node_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_mutation_selection_missing",
                    })?;
                let context = validation.repair_contexts.context_for_node(node_id).ok_or(
                    ProtocolViolation::MutationContract {
                        code: "repair_mutation_current_context_missing",
                    },
                )?;
                let baseline = self
                    .repair_mutation_baselines(failure)
                    .remove(&selection.intent.target_id)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_mutation_baseline_missing",
                    })?;
                if context.repository_fingerprint
                    != baseline.evidence().repository_fingerprint_after
                {
                    return Err(ProtocolViolation::MutationContract {
                        code: "repair_mutation_repository_fingerprint_mismatch",
                    });
                }
                let target = repair_target_for_selection(selection, failure, plan, &baseline)?;
                (target, context)
            }
            _ => {
                return Err(ProtocolViolation::MutationContract {
                    code: "mutation_owner_kind_invalid",
                });
            }
        };
        let current_after_verified_mutation = self.event_log.iter().any(|stored| {
            matches!(
                &stored.envelope.payload,
                DomainEvent::Mutation(MutationEvent::MutationVerified { evidence })
                    if evidence.node_id == *node_id
                        && evidence.context_manifest_id == *context_manifest_id
                        && evidence.repository_revision_before == context.repository_revision
                        && evidence.repository_revision_after == self.repository_revision
            )
        });
        if &context.context_manifest_id != context_manifest_id
            || (context.repository_revision != self.repository_revision
                && !current_after_verified_mutation)
        {
            return Err(ProtocolViolation::MutationContract {
                code: "mutation_current_context_binding_mismatch",
            });
        }
        Ok((node, target, context))
    }

    pub(super) fn prepared_mutation_context(
        &self,
        context_manifest_id: &ContextManifestId,
    ) -> Option<&PreparedTargetContext> {
        self.implementation
            .as_ref()
            .and_then(|implementation| implementation.prepared_context(context_manifest_id))
            .or_else(|| {
                self.validation.as_ref().and_then(|validation| {
                    validation
                        .repair_contexts
                        .prepared_context(context_manifest_id)
                })
            })
    }

    pub(super) fn mutation_feasibility(
        &self,
        node_id: &NodeId,
        context_manifest_id: &ContextManifestId,
    ) -> Result<&MutationFeasibilitySet, ProtocolViolation> {
        self.event_log
            .iter()
            .rev()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::FeasibilityEvaluated { feasibility })
                    if &feasibility.node_id == node_id
                        && &feasibility.context_manifest_id == context_manifest_id =>
                {
                    Some(feasibility)
                }
                _ => None,
            })
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_feasibility_missing",
            })
    }

    pub(super) fn mutation_policy(
        &self,
        attempt_id: &MutationAttemptId,
    ) -> Result<&MutationAttemptPolicy, ProtocolViolation> {
        self.event_log
            .iter()
            .rev()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::AttemptPolicySelected { policy })
                    if &policy.attempt_id == attempt_id =>
                {
                    Some(policy)
                }
                _ => None,
            })
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_policy_missing",
            })
    }

    pub(super) fn mutation_failure(
        &self,
        attempt_id: &MutationAttemptId,
    ) -> Result<&MutationFailure, ProtocolViolation> {
        self.event_log
            .iter()
            .rev()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(
                    MutationEvent::ActionRejected { failure }
                    | MutationEvent::AttemptFailed { failure },
                ) if &failure.attempt_id == attempt_id => Some(failure),
                _ => None,
            })
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_failure_missing",
            })
    }

    pub(super) fn mutation_action(
        &self,
        action_id: &ActionId,
    ) -> Result<&PreparedMutationAction, ProtocolViolation> {
        self.event_log
            .iter()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::ActionPrepared { prepared })
                    if &prepared.provider_request.action_id == action_id =>
                {
                    Some(&**prepared)
                }
                _ => None,
            })
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_action_missing",
            })
    }

    pub(super) fn mutation_action_for_attempt(
        &self,
        attempt_id: &MutationAttemptId,
    ) -> Result<&PreparedMutationAction, ProtocolViolation> {
        self.event_log
            .iter()
            .rev()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::ActionPrepared { prepared })
                    if &prepared.policy.attempt_id == attempt_id =>
                {
                    Some(&**prepared)
                }
                _ => None,
            })
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_action_missing",
            })
    }

    pub(super) fn mutation_candidate(
        &self,
        candidate_id: &MutationCandidateId,
    ) -> Result<&MutationCandidateRecord, ProtocolViolation> {
        self.event_log
            .iter()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::CandidateRecorded { candidate })
                    if &candidate.candidate_id == candidate_id =>
                {
                    Some(candidate)
                }
                _ => None,
            })
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_candidate_missing",
            })
    }

    pub(super) fn mutation_terminal_failure_revision(
        &self,
        node_id: &NodeId,
    ) -> Result<&FailureRevisionId, ProtocolViolation> {
        let target =
            self.mutation
                .current_target(node_id)
                .ok_or(ProtocolViolation::MutationContract {
                    code: "implementation_failure_without_mutation_convergence",
                })?;
        match (&target.readiness_convergence, &target.convergence) {
            (Some(readiness), None) => Ok(&readiness.failure_revision_id),
            (None, Some(convergence)) => Ok(&convergence.last_failure_revision_id),
            _ => Err(ProtocolViolation::MutationContract {
                code: "implementation_failure_without_exact_mutation_convergence",
            }),
        }
    }

    pub(super) fn mutation_terminal_classification(
        &self,
        target: &TargetMutationState,
    ) -> Result<(MutationTerminalDisposition, &'static str), ProtocolViolation> {
        if let Some(readiness) = &target.readiness_convergence {
            return Ok(match &readiness.reason {
                MutationReadinessConvergenceReason::NoFeasibleStrategy => (
                    MutationTerminalDisposition::BlockedNoDiff,
                    "mutation_no_feasible_strategy",
                ),
                MutationReadinessConvergenceReason::AdmissionBudgetExhausted { .. } => (
                    MutationTerminalDisposition::BudgetBlocked,
                    "mutation_admission_budget_exhausted",
                ),
                MutationReadinessConvergenceReason::UncontactedActionRetryExhausted { .. } => (
                    MutationTerminalDisposition::InfrastructureFailed,
                    "mutation_uncontacted_action_retry_exhausted",
                ),
            });
        }
        let convergence =
            target
                .convergence
                .as_ref()
                .ok_or(ProtocolViolation::MutationContract {
                    code: "mutation_failure_without_mutation_convergence",
                })?;
        Ok(match convergence.reason {
            MutationConvergenceReason::MutationAttemptBudgetExhausted => (
                MutationTerminalDisposition::BudgetBlocked,
                "mutation_attempt_budget_exhausted",
            ),
            MutationConvergenceReason::ContextRebuildBudgetExhausted => (
                MutationTerminalDisposition::BudgetBlocked,
                "mutation_context_rebuild_budget_exhausted",
            ),
            MutationConvergenceReason::ContextRebuildUnavailable => (
                MutationTerminalDisposition::BlockedNoDiff,
                "mutation_context_rebuild_unavailable",
            ),
            MutationConvergenceReason::NoSafeFallback => {
                let failure = self.mutation_failure(&convergence.final_attempt_id)?;
                if failure.failure_revision_id != convergence.last_failure_revision_id {
                    return Err(ProtocolViolation::MutationContract {
                        code: "mutation_terminal_failure_binding_mismatch",
                    });
                }
                if failure.class == MutationFailureClass::ProviderProtocol {
                    (
                        MutationTerminalDisposition::InfrastructureFailed,
                        "mutation_provider_protocol_failure",
                    )
                } else if failure.detail_code == MutationFailureDetailCode::ArtifactNotDurable {
                    (
                        MutationTerminalDisposition::InfrastructureFailed,
                        "mutation_artifact_not_durable",
                    )
                } else {
                    (
                        MutationTerminalDisposition::BlockedNoDiff,
                        "mutation_no_safe_fallback",
                    )
                }
            }
        })
    }

    pub(super) fn authoritative_mutation_terminal_result(
        &self,
    ) -> Result<Option<CanonicalResult>, ProtocolViolation> {
        let mut failed = self.nodes.values().filter(|node| {
            node.kind == NodeKind::Implementation
                && matches!(node.state, NodeState::FailedTerminal { .. })
        });
        let Some(node) = failed.next() else {
            return Ok(None);
        };
        if failed.next().is_some() {
            return Err(ProtocolViolation::MutationContract {
                code: "multiple_terminal_implementation_failures",
            });
        }
        let NodeState::FailedTerminal {
            failure_revision_id,
        } = &node.state
        else {
            unreachable!("failed implementation node was selected")
        };
        if self.mutation_terminal_failure_revision(&node.id)? != failure_revision_id {
            return Err(ProtocolViolation::MutationContract {
                code: "implementation_failure_revision_not_authoritative",
            });
        }
        let target = self
            .mutation
            .current_target(&node.id)
            .expect("terminal mutation target was checked");
        let (disposition, code) = self.mutation_terminal_classification(target)?;
        let blocker = FirstFatalBlocker {
            category: match disposition {
                MutationTerminalDisposition::BlockedNoDiff => "mutation",
                MutationTerminalDisposition::BudgetBlocked => "budget",
                MutationTerminalDisposition::InfrastructureFailed => "infrastructure",
            }
            .into(),
            code: code.into(),
            node_id: Some(node.id.clone()),
        };
        let mission = match disposition {
            MutationTerminalDisposition::BlockedNoDiff => {
                MissionResult::BlockedNoDiff { failure: blocker }
            }
            MutationTerminalDisposition::BudgetBlocked => MissionResult::BudgetBlocked {
                node_id: node.id.clone(),
                failure: blocker,
            },
            MutationTerminalDisposition::InfrastructureFailed => {
                MissionResult::InfrastructureFailed { failure: blocker }
            }
        };
        let process_health = match disposition {
            MutationTerminalDisposition::InfrastructureFailed => {
                ProcessHealth::Failed { code: code.into() }
            }
            MutationTerminalDisposition::BlockedNoDiff
            | MutationTerminalDisposition::BudgetBlocked => ProcessHealth::Healthy,
        };
        Ok(Some(CanonicalResult {
            mission,
            process_health,
            reason_code: code.into(),
            repository_revision: self.repository_revision.clone(),
            remaining_work: self.unresolved_required_nodes().into_iter().collect(),
        }))
    }
}
