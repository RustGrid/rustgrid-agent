use super::*;

impl ExecutionState {
    pub(super) fn require_repair_stage_without_active_node(&self) -> Result<(), ProtocolViolation> {
        if self.stage() != ProtocolStage::Repair || self.active_node().is_some() {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_decision_has_active_or_wrong_owner",
            });
        }
        if self
            .latest_transition_proof
            .as_ref()
            .and_then(|proof_id| self.proof_kind(proof_id))
            != Some(ProofKind::ValidationFailure)
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_validation_failure_authority_missing",
            });
        }
        Ok(())
    }

    pub(super) fn repair_mutation_baselines(
        &self,
        failure: &ValidationFailureRevisionV1,
    ) -> RepairMutationBaselines {
        let Some(implementation) = &self.implementation else {
            return RepairMutationBaselines::new();
        };
        let Some(plan) = self
            .planning
            .as_ref()
            .and_then(|planning| planning.accepted_plan.as_ref())
        else {
            return RepairMutationBaselines::new();
        };
        let mut baselines_by_evidence = BTreeMap::<EvidenceId, RepairMutationBaseline>::new();
        for (node_id, target_id) in &implementation.node_targets {
            let Some(node) = self.nodes.get(node_id) else {
                continue;
            };
            let NodeState::Succeeded { proof_id } = &node.state else {
                continue;
            };
            let Some(proof) = self.proofs.get(proof_id) else {
                continue;
            };
            let Some(evidence) = self
                .mutation
                .current_target(node_id)
                .and_then(|target| target.verified.as_ref())
            else {
                continue;
            };
            if proof.kind != ProofKind::MutationVerified
                || proof.node_ids != vec![node_id.clone()]
                || proof.related_evidence_ids != vec![evidence.evidence_id.clone()]
                || &evidence.node_id != node_id
                || &evidence.target_id != target_id
                || evidence.validate().is_err()
                || !self.event_log.iter().any(|stored| {
                    matches!(
                        &stored.envelope.payload,
                        DomainEvent::Mutation(MutationEvent::MutationVerified {
                            evidence: recorded
                        }) if recorded == evidence
                    )
                })
            {
                continue;
            }
            let Some(target) = plan
                .targets
                .iter()
                .find(|target| &target.target_id == target_id)
            else {
                continue;
            };
            let Ok(baseline) =
                RepairMutationBaseline::from_implementation(plan, target, evidence.clone())
            else {
                continue;
            };
            baselines_by_evidence.insert(evidence.evidence_id.clone(), baseline);
        }

        if let Some(validation) = &self.validation {
            let mut unresolved = validation
                .selections
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>();
            for _ in 0..validation.selections.len() {
                let mut resolved_any = false;
                for failure_id in unresolved.clone() {
                    let Some(selection) = validation.selections.get(&failure_id) else {
                        continue;
                    };
                    let Some(prior_failure) = validation.failures.get(&failure_id) else {
                        continue;
                    };
                    let Some(prior_baseline) =
                        baselines_by_evidence.get(&selection.intent.baseline_mutation_evidence_id)
                    else {
                        continue;
                    };
                    let Some(node) = self.nodes.get(&selection.repair_node.id) else {
                        continue;
                    };
                    let NodeState::Succeeded { proof_id } = &node.state else {
                        continue;
                    };
                    let Some(proof) = self.proofs.get(proof_id) else {
                        continue;
                    };
                    let Some(evidence) = self
                        .mutation
                        .current_target(&node.id)
                        .and_then(|target| target.verified.as_ref())
                    else {
                        continue;
                    };
                    let mutation_parents = proof
                        .related_proof_ids
                        .iter()
                        .filter_map(|proof_id| self.proofs.get(proof_id))
                        .filter(|parent| parent.kind == ProofKind::MutationVerified)
                        .collect::<Vec<_>>();
                    let eligibility_parents = proof
                        .related_proof_ids
                        .iter()
                        .filter_map(|proof_id| self.proofs.get(proof_id))
                        .filter(|parent| parent.kind == ProofKind::RepairEligibility)
                        .collect::<Vec<_>>();
                    if proof.kind != ProofKind::RepairVerified
                        || proof.repository_revision != evidence.repository_revision_after
                        || proof.node_ids != vec![node.id.clone()]
                        || proof.related_proof_ids.len() != 2
                        || proof.related_evidence_ids != vec![evidence.evidence_id.clone()]
                        || mutation_parents.len() != 1
                        || eligibility_parents.len() != 1
                        || !self
                            .canonical_repair_verification_proof(
                                selection,
                                evidence,
                                eligibility_parents[0],
                                mutation_parents[0],
                            )
                            .is_ok_and(|canonical| &canonical == proof)
                        || !self.event_log.iter().any(|stored| {
                            matches!(
                                &stored.envelope.payload,
                                DomainEvent::Mutation(MutationEvent::MutationVerified {
                                    evidence: recorded
                                }) if recorded == evidence
                            )
                        })
                    {
                        continue;
                    }
                    let Ok(baseline) = RepairMutationBaseline::from_verified_repair(
                        plan,
                        prior_failure,
                        selection,
                        prior_baseline,
                        evidence.clone(),
                    ) else {
                        continue;
                    };
                    baselines_by_evidence.insert(evidence.evidence_id.clone(), baseline);
                    unresolved.remove(&failure_id);
                    resolved_any = true;
                }
                if !resolved_any {
                    break;
                }
            }
        }

        let mut baselines = RepairMutationBaselines::new();
        let mut ambiguous_targets = BTreeSet::new();
        for baseline in baselines_by_evidence.into_values().filter(|baseline| {
            baseline.evidence().repository_revision_after == failure.repository_revision
        }) {
            let target_id = baseline.evidence().target_id.clone();
            if ambiguous_targets.contains(&target_id) {
                continue;
            }
            match baselines.entry(target_id.clone()) {
                Entry::Occupied(entry) => {
                    entry.remove();
                    ambiguous_targets.insert(target_id);
                }
                Entry::Vacant(entry) => {
                    entry.insert(baseline);
                }
            }
        }
        baselines
    }

    pub(super) fn pending_verified_repair_handoff(
        &self,
    ) -> Result<Option<&MutationVerificationEvidence>, ProtocolViolation> {
        let Some(validation) = &self.validation else {
            return Ok(None);
        };
        if validation.repository_revision == self.repository_revision {
            return Ok(None);
        }
        if self.stage() != ProtocolStage::Repair {
            return Ok(None);
        }
        let failure =
            validation
                .current_failure()
                .ok_or(ProtocolViolation::ValidationContract {
                    code: "verified_repair_handoff_failure_missing",
                })?;
        if validation
            .invalidations
            .contains_key(&failure.failure_revision_id)
        {
            return Ok(None);
        }
        let selection = validation
            .selections
            .get(&failure.failure_revision_id)
            .ok_or(ProtocolViolation::ValidationContract {
                code: "verified_repair_handoff_selection_missing",
            })?;
        let node = self.nodes.get(&selection.repair_node.id).ok_or_else(|| {
            ProtocolViolation::UnknownNode {
                node_id: selection.repair_node.id.clone(),
            }
        })?;
        if !matches!(
            node.state,
            NodeState::Active { .. } | NodeState::Succeeded { .. }
        ) {
            return Ok(None);
        }
        let context = validation
            .repair_contexts
            .context_for_node(&node.id)
            .ok_or(ProtocolViolation::ValidationContract {
                code: "verified_repair_handoff_context_missing",
            })?;
        let Some(evidence) = self
            .mutation
            .current_target(&node.id)
            .and_then(|target| target.verified.as_ref())
        else {
            return Ok(None);
        };
        if evidence.node_id != node.id
            || evidence.target_id != selection.intent.target_id
            || evidence.context_manifest_id != context.context_manifest_id
            || evidence.repository_revision_before != validation.repository_revision
            || evidence.repository_revision_before != selection.intent.repository_revision
            || evidence.repository_revision_after != self.repository_revision
            || evidence.validate().is_err()
            || !self.event_log.iter().any(|stored| {
                matches!(
                    &stored.envelope.payload,
                    DomainEvent::Mutation(MutationEvent::MutationVerified { evidence: recorded })
                        if recorded == evidence
                )
            })
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "verified_repair_handoff_binding_invalid",
            });
        }
        Ok(Some(evidence))
    }

    pub(super) fn pending_repair_convergence_revision_adoption(
        &self,
    ) -> Result<bool, ProtocolViolation> {
        let Some(validation) = &self.validation else {
            return Ok(false);
        };
        if validation.repository_revision == self.repository_revision
            || !matches!(
                self.stage(),
                ProtocolStage::Repair | ProtocolStage::Terminal
            )
        {
            return Ok(false);
        }
        let Some(failure) = validation.current_failure() else {
            return Ok(false);
        };
        let Some(selection) = validation.selections.get(&failure.failure_revision_id) else {
            return Ok(false);
        };
        let Some(node) = self.nodes.get(&selection.repair_node.id) else {
            return Ok(false);
        };
        if !matches!(
            node.state,
            NodeState::Active { .. } | NodeState::FailedTerminal { .. }
        ) {
            return Ok(false);
        }
        let Some(convergence) = self
            .mutation
            .current_target(&node.id)
            .and_then(|target| target.convergence.as_ref())
        else {
            return Ok(false);
        };
        let valid = convergence.node_id == node.id
            && convergence.target_id == selection.intent.target_id
            && convergence.repository_revision == validation.repository_revision
            && convergence.repository_revision_after == self.repository_revision
            && convergence.repository_drift.is_some()
            && matches!(
                convergence.reason,
                MutationConvergenceReason::ContextRebuildUnavailable
                    | MutationConvergenceReason::MutationAttemptBudgetExhausted
                    | MutationConvergenceReason::ContextRebuildBudgetExhausted
            )
            && self.event_log.iter().any(|stored| {
                matches!(
                    &stored.envelope.payload,
                    DomainEvent::Mutation(MutationEvent::ConvergenceEvaluated {
                        convergence: recorded
                    }) if recorded == convergence
                )
            });
        if !valid {
            return Ok(false);
        }
        if self.stage() == ProtocolStage::Terminal {
            let Some(terminal) = self.terminal.as_ref() else {
                return Ok(false);
            };
            return Ok(self
                .authoritative_repair_mutation_terminal_result()?
                .as_ref()
                == Some(terminal));
        }
        Ok(true)
    }

    pub(super) fn validate_pending_repair_handoff_event(
        &self,
        payload: &DomainEvent,
    ) -> Result<(), ProtocolViolation> {
        let Some(evidence) = self.pending_verified_repair_handoff()? else {
            return Ok(());
        };
        let validation = self
            .validation
            .as_ref()
            .expect("repair handoff has validation");
        let failure = validation
            .current_failure()
            .expect("repair handoff has a failure");
        let selection = validation
            .selections
            .get(&failure.failure_revision_id)
            .expect("repair handoff has a selection");
        let node = self
            .nodes
            .get(&selection.repair_node.id)
            .expect("repair handoff has a node");
        let allowed = match &node.state {
            NodeState::Active { .. } => {
                let mutation_proof = self.mutation_verification_proof(evidence)?;
                if self.proofs.get(&mutation_proof.id) != Some(&mutation_proof) {
                    matches!(
                        payload,
                        DomainEvent::Evidence(EvidenceEvent::ProofRecorded { proof })
                            if proof == &mutation_proof
                    )
                } else {
                    let repair_proof = self.repair_verification_proof(evidence)?;
                    if self.proofs.get(&repair_proof.id) != Some(&repair_proof) {
                        matches!(
                            payload,
                            DomainEvent::Evidence(EvidenceEvent::ProofRecorded { proof })
                                if proof == &repair_proof
                        )
                    } else {
                        matches!(
                            payload,
                            DomainEvent::Graph(GraphEvent::NodeSucceeded { node_id, proof_id })
                                if node_id == &node.id && proof_id == &repair_proof.id
                        )
                    }
                }
            }
            NodeState::Succeeded { .. } => {
                let invalidation = self.authoritative_repair_invalidation(failure, selection)?;
                matches!(
                    payload,
                    DomainEvent::Validation(
                        ValidationEvent::PriorValidationInvalidated { invalidation: actual }
                    ) if actual == &invalidation
                )
            }
            _ => false,
        };
        if !allowed {
            return Err(ProtocolViolation::ValidationContract {
                code: "verified_repair_handoff_progress_frozen",
            });
        }
        Ok(())
    }

    pub(super) fn repair_verification_proof(
        &self,
        evidence: &MutationVerificationEvidence,
    ) -> Result<ProofRecord, ProtocolViolation> {
        self.validate_mutation_verification_chain(evidence)?;
        if evidence.repository_revision_after != self.repository_revision {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_verification_repository_revision_mismatch",
            });
        }
        let validation = self
            .validation
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "repair_verification_validation_state_missing",
            })?;
        let failure =
            validation
                .current_failure()
                .ok_or(ProtocolViolation::ValidationContract {
                    code: "repair_verification_failure_missing",
                })?;
        let selection = validation
            .selections
            .get(&failure.failure_revision_id)
            .filter(|selection| selection.repair_node.id == evidence.node_id)
            .ok_or(ProtocolViolation::ValidationContract {
                code: "repair_verification_selection_missing",
            })?;
        let eligibility = self.repair_eligibility_proof(selection)?;
        let mutation = self.mutation_verification_proof(evidence)?;
        if self.proofs.get(&eligibility.id) != Some(&eligibility)
            || self.proofs.get(&mutation.id) != Some(&mutation)
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_verification_parent_proof_missing",
            });
        }
        self.canonical_repair_verification_proof(selection, evidence, &eligibility, &mutation)
    }

    pub(super) fn canonical_repair_verification_proof(
        &self,
        selection: &RepairTargetSelection,
        evidence: &MutationVerificationEvidence,
        eligibility: &ProofRecord,
        mutation: &ProofRecord,
    ) -> Result<ProofRecord, ProtocolViolation> {
        if evidence.node_id != selection.repair_node.id
            || evidence.target_id != selection.intent.target_id
            || evidence.repository_revision_before != selection.intent.repository_revision
            || eligibility.kind != ProofKind::RepairEligibility
            || eligibility.repository_revision != selection.intent.repository_revision
            || !eligibility.node_ids.is_empty()
            || mutation.kind != ProofKind::MutationVerified
            || mutation.repository_revision != evidence.repository_revision_after
            || mutation.node_ids != vec![evidence.node_id.clone()]
            || mutation.related_evidence_ids != vec![evidence.evidence_id.clone()]
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_verification_parent_proof_mismatch",
            });
        }
        let mut related_proof_ids = vec![eligibility.id.clone(), mutation.id.clone()];
        related_proof_ids.sort();
        let related_evidence_ids = vec![evidence.evidence_id.clone()];
        let canonical = serde_json::to_string(&(
            &selection.selection_hash,
            &selection.intent,
            &evidence.context_manifest_id,
            &evidence.repository_revision_before,
            &evidence.repository_revision_after,
            &evidence.detail_hash,
            &related_proof_ids,
            &related_evidence_ids,
        ))
        .map_err(|error| ProtocolViolation::EventSerialization {
            detail: error.to_string(),
        })?;
        let detail_hash = stable_sha256(&[
            "execution-protocol-v1:repair-verification-proof",
            &canonical,
        ]);
        Ok(ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:repair-verification-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    selection.intent.repair_intent_id.as_str(),
                    evidence.evidence_id.as_str(),
                    &detail_hash,
                ])
            )),
            kind: ProofKind::RepairVerified,
            repository_revision: evidence.repository_revision_after.clone(),
            node_ids: vec![selection.repair_node.id.clone()],
            related_proof_ids,
            related_evidence_ids,
            detail_hash,
        })
    }

    pub(super) fn repair_eligibility_proof(
        &self,
        selection: &RepairTargetSelection,
    ) -> Result<ProofRecord, ProtocolViolation> {
        let validation = self
            .validation
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_state_missing",
            })?;
        if validation
            .selections
            .get(&selection.intent.failure_revision_id)
            != Some(selection)
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_selection_not_current",
            });
        }
        let failure_proof_id = self
            .latest_transition_proof
            .as_ref()
            .filter(|proof_id| self.proof_kind(proof_id) == Some(ProofKind::ValidationFailure))
            .ok_or(ProtocolViolation::ValidationContract {
                code: "repair_failure_proof_missing",
            })?
            .clone();
        let related_evidence_ids = selection
            .intent
            .supporting_evidence_ids
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let detail_hash = stable_sha256(&[
            "execution-protocol-v1:repair-eligibility-proof",
            &selection.selection_hash,
            selection.intent.repair_intent_id.as_str(),
        ]);
        Ok(ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:repair-eligibility-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    selection.intent.failure_revision_id.as_str(),
                    &selection.selection_hash,
                ])
            )),
            kind: ProofKind::RepairEligibility,
            repository_revision: selection.intent.repository_revision.clone(),
            node_ids: Vec::new(),
            related_proof_ids: vec![failure_proof_id],
            related_evidence_ids,
            detail_hash,
        })
    }

    pub(super) fn authoritative_repair_step(&self) -> RepairStep {
        let Some(validation) = &self.validation else {
            return RepairStep::RankCandidates;
        };
        if validation.convergence.is_some() || validation.pending_rerun.is_some() {
            return RepairStep::ScheduleRerun;
        }
        let Some(failure) = validation.current_failure() else {
            return RepairStep::ScheduleRerun;
        };
        if !validation
            .rankings
            .contains_key(&failure.failure_revision_id)
        {
            return RepairStep::RankCandidates;
        }
        if !validation
            .eligibility
            .contains_key(&failure.failure_revision_id)
        {
            return RepairStep::CheckEligibility;
        }
        let Some(selection) = validation.selections.get(&failure.failure_revision_id) else {
            return RepairStep::TargetSelected;
        };
        let Some(node) = self.nodes.get(&selection.repair_node.id) else {
            return RepairStep::TargetSelected;
        };
        if matches!(node.state, NodeState::Succeeded { .. }) {
            RepairStep::ScheduleRerun
        } else {
            RepairStep::ExecuteTarget
        }
    }

    pub(super) fn authoritative_repair_mutation_terminal_result(
        &self,
    ) -> Result<Option<CanonicalResult>, ProtocolViolation> {
        let mut failed = self.nodes.values().filter(|node| {
            node.kind == NodeKind::ValidationRepair
                && matches!(node.state, NodeState::FailedTerminal { .. })
        });
        let Some(node) = failed.next() else {
            return Ok(None);
        };
        if failed.next().is_some() {
            return Err(ProtocolViolation::ValidationContract {
                code: "multiple_terminal_repair_failures",
            });
        }
        let NodeState::FailedTerminal {
            failure_revision_id,
        } = &node.state
        else {
            unreachable!("failed repair node was selected")
        };
        if self.mutation_terminal_failure_revision(&node.id)? != failure_revision_id {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_failure_revision_not_authoritative",
            });
        }
        let target = self
            .mutation
            .current_target(&node.id)
            .expect("terminal repair mutation target was checked");
        let (disposition, mutation_code) = self.mutation_terminal_classification(target)?;
        let (mission, process_health, reason_code) = match disposition {
            MutationTerminalDisposition::BlockedNoDiff => {
                let code = match mutation_code {
                    "mutation_no_feasible_strategy" => "repair_no_feasible_strategy",
                    "mutation_context_rebuild_unavailable" => "repair_context_rebuild_unavailable",
                    _ => "repair_no_safe_fallback",
                };
                let blocker = FirstFatalBlocker {
                    category: "validation".into(),
                    code: code.into(),
                    node_id: Some(node.id.clone()),
                };
                (
                    MissionResult::NoValidRepair { failure: blocker },
                    ProcessHealth::Healthy,
                    code,
                )
            }
            MutationTerminalDisposition::BudgetBlocked => {
                let code = match mutation_code {
                    "mutation_admission_budget_exhausted" => "repair_admission_budget_exhausted",
                    "mutation_attempt_budget_exhausted" => {
                        "repair_mutation_attempt_budget_exhausted"
                    }
                    "mutation_context_rebuild_budget_exhausted" => {
                        "repair_context_rebuild_budget_exhausted"
                    }
                    _ => "repair_budget_exhausted",
                };
                let blocker = FirstFatalBlocker {
                    category: "budget".into(),
                    code: code.into(),
                    node_id: Some(node.id.clone()),
                };
                (
                    MissionResult::BudgetBlocked {
                        node_id: node.id.clone(),
                        failure: blocker,
                    },
                    ProcessHealth::Healthy,
                    code,
                )
            }
            MutationTerminalDisposition::InfrastructureFailed => {
                let code = match mutation_code {
                    "mutation_uncontacted_action_retry_exhausted" => {
                        "repair_uncontacted_action_retry_exhausted"
                    }
                    "mutation_provider_protocol_failure" => "repair_provider_protocol_failure",
                    "mutation_artifact_not_durable" => "repair_artifact_not_durable",
                    _ => "repair_infrastructure_failure",
                };
                let blocker = FirstFatalBlocker {
                    category: "infrastructure".into(),
                    code: code.into(),
                    node_id: Some(node.id.clone()),
                };
                (
                    MissionResult::InfrastructureFailed { failure: blocker },
                    ProcessHealth::Failed { code: code.into() },
                    code,
                )
            }
        };
        Ok(Some(CanonicalResult {
            mission,
            process_health,
            reason_code: reason_code.into(),
            repository_revision: self.repository_revision.clone(),
            remaining_work: self.unresolved_required_nodes().into_iter().collect(),
        }))
    }
}
