use super::*;

impl ExecutionState {
    pub(super) fn completion_evaluation_proof(&self) -> Result<ProofRecord, ProtocolViolation> {
        let review = self
            .review
            .as_ref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_state_missing",
            })?;
        let completion = review
            .completion
            .as_deref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "completion_evaluation_missing",
            })?;
        if completion.disposition == CompletionDispositionV1::Incomplete {
            return Err(ProtocolViolation::ReviewContract {
                code: "completion_evaluation_incomplete",
            });
        }
        let required = self.required_validation_proof()?;
        let review_proof = self.review_completion_proof()?;
        if self.proofs.get(&required.id) != Some(&required)
            || self.proofs.get(&review_proof.id) != Some(&review_proof)
        {
            return Err(ProtocolViolation::ReviewContract {
                code: "completion_parent_proof_missing",
            });
        }
        let mut related_proof_ids = vec![required.id, review_proof.id];
        related_proof_ids.sort();
        let mut related_evidence_ids = vec![EvidenceId::new(completion.evaluation_id.as_str())];
        for criterion in completion.criteria.values() {
            if let CriterionCompletionStatusV1::Satisfied {
                supporting_evidence_ids,
            } = &criterion.status
            {
                related_evidence_ids.extend(supporting_evidence_ids.iter().cloned());
            }
        }
        related_evidence_ids.sort();
        related_evidence_ids.dedup();
        self.phase7_proof(
            ProofKind::CompletionEvaluated,
            vec![review.completion_node_id.clone()],
            related_proof_ids,
            related_evidence_ids,
            &(
                &completion.evaluation_id,
                &completion.evaluation_hash,
                completion.disposition,
                &review.ancestry.ancestry_hash,
            ),
        )
    }

    pub(super) fn phase7_proof(
        &self,
        kind: ProofKind,
        mut node_ids: Vec<NodeId>,
        mut related_proof_ids: Vec<ProofId>,
        mut related_evidence_ids: Vec<EvidenceId>,
        detail: &impl serde::Serialize,
    ) -> Result<ProofRecord, ProtocolViolation> {
        node_ids.sort();
        node_ids.dedup();
        related_proof_ids.sort();
        related_proof_ids.dedup();
        related_evidence_ids.sort();
        related_evidence_ids.dedup();
        let detail_json = serde_json::to_string(&(
            kind,
            &self.repository_revision,
            &node_ids,
            &related_proof_ids,
            &related_evidence_ids,
            detail,
        ))
        .map_err(|error| ProtocolViolation::EventSerialization {
            detail: error.to_string(),
        })?;
        let detail_hash = stable_sha256(&["execution-protocol-v1:phase7-proof", &detail_json]);
        Ok(ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:phase7-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    &format!("{kind:?}"),
                    &detail_hash,
                ])
            )),
            kind,
            repository_revision: self.repository_revision.clone(),
            node_ids,
            related_proof_ids,
            related_evidence_ids,
            detail_hash,
        })
    }

    /// Reconstructs the exact validation-to-engineering proof chain for the
    /// current repository revision. A repair advances the repository without
    /// minting a replacement implementation barrier, so publication authority
    /// must follow the recorded failure/eligibility/mutation/repair/rerun DAG
    /// back to the one original barrier.
    pub(super) fn implementation_barrier_proof(&self) -> Result<ProofRecord, ProtocolViolation> {
        let node_ids = self
            .node_order
            .iter()
            .filter(|node_id| {
                self.nodes
                    .get(*node_id)
                    .is_some_and(|node| node.kind == NodeKind::Implementation && node.required)
            })
            .cloned()
            .collect::<Vec<_>>();
        if node_ids.is_empty() {
            return Err(ProtocolViolation::ImplementationContract {
                code: "implementation_barrier_has_no_required_nodes",
            });
        }
        let related_proof_ids = node_ids
            .iter()
            .map(|node_id| {
                let node = self.nodes.get(node_id).expect("ordered node exists");
                let NodeState::Succeeded { proof_id } = &node.state else {
                    return Err(ProtocolViolation::InvalidNodeState {
                        node_id: node_id.clone(),
                        code: "implementation_barrier_node_not_succeeded",
                    });
                };
                if !matches!(
                    self.proof_kind(proof_id),
                    Some(ProofKind::MutationVerified | ProofKind::AlreadySatisfied)
                ) {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof_id.clone(),
                        code: "implementation_barrier_node_proof_invalid",
                    });
                }
                Ok(proof_id.clone())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let canonical =
            serde_json::to_string(&(&self.repository_revision, &node_ids, &related_proof_ids))
                .map_err(|error| ProtocolViolation::EventSerialization {
                    detail: error.to_string(),
                })?;
        let detail_hash = stable_sha256(&[
            "execution-protocol-v1:implementation-barrier-proof",
            &canonical,
        ]);
        Ok(ProofRecord {
            id: ProofId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:implementation-barrier-proof-id",
                    self.execution_id.as_str(),
                    &self.execution_attempt.to_string(),
                    &detail_hash,
                ])
            )),
            kind: ProofKind::ImplementationBarrier,
            repository_revision: self.repository_revision.clone(),
            node_ids,
            related_proof_ids,
            related_evidence_ids: Vec::new(),
            detail_hash,
        })
    }

    pub(super) fn record_proof(&mut self, proof: ProofRecord) -> Result<(), ProtocolViolation> {
        if proof.node_ids.iter().any(|node_id| {
            self.nodes
                .get(node_id)
                .is_some_and(|node| node.kind == NodeKind::Implementation)
                && self.mutation.current_target(node_id).is_some_and(|target| {
                    target.convergence.is_some() || target.readiness_convergence.is_some()
                })
        }) {
            return Err(ProtocolViolation::MutationContract {
                code: "implementation_proof_after_mutation_convergence",
            });
        }
        if self.proofs.contains_key(&proof.id) {
            return Err(ProtocolViolation::DuplicateProof { proof_id: proof.id });
        }
        self.validate_new_proof(&proof)?;
        self.proofs.insert(proof.id.clone(), proof);
        Ok(())
    }

    pub(super) fn validate_new_proof(&self, proof: &ProofRecord) -> Result<(), ProtocolViolation> {
        if proof.repository_revision != self.repository_revision {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "repository_revision_mismatch",
            });
        }
        if proof.detail_hash.trim().is_empty() {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "detail_hash_missing",
            });
        }
        let unique_nodes = proof.node_ids.iter().collect::<BTreeSet<_>>();
        if unique_nodes.len() != proof.node_ids.len() {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "duplicate_node_identity",
            });
        }
        let unique_evidence = proof.related_evidence_ids.iter().collect::<BTreeSet<_>>();
        if unique_evidence.len() != proof.related_evidence_ids.len() {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "duplicate_evidence_identity",
            });
        }
        for node_id in &proof.node_ids {
            if !self.nodes.contains_key(node_id) {
                return Err(ProtocolViolation::UnknownNode {
                    node_id: node_id.clone(),
                });
            }
        }
        match proof.kind {
            ProofKind::RepositoryProfile => {
                self.require_stage_for_proof(proof, ProtocolStage::Profiling)?;
                if self.protocol_mode == ExecutionProtocolModeV1::StrictV1
                    && self.repository_profile.is_none()
                {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "strict_v1_repository_profile_proof_requires_profile",
                    });
                }
                if let Some(profile) = &self.repository_profile
                    && (proof.detail_hash != repository_profile_proof_hash(&profile.profile_id)
                        || !proof.node_ids.is_empty()
                        || !proof.related_evidence_ids.is_empty())
                {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "repository_profile_proof_binding_mismatch",
                    });
                }
                if self.protocol_mode == ExecutionProtocolModeV1::StrictV1
                    && self
                        .repository_profile
                        .as_ref()
                        .is_some_and(|profile| proof != &strict_repository_profile_proof(profile))
                {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "strict_v1_repository_profile_proof_mismatch",
                    });
                }
            }
            ProofKind::DiscoveryImpactMap => {
                self.require_active_proof_node(proof, NodeKind::Discovery)?;
                if let Some(discovery) = &self.discovery {
                    let Some(impact_map) = &discovery.impact_map else {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "discovery_impact_map_evidence_missing",
                        });
                    };
                    if proof.related_evidence_ids != [impact_map.evidence_id.clone()]
                        || proof.detail_hash
                            != discovery_impact_map_proof_hash(&impact_map.evidence_id)
                        || discovery.convergence
                            != Some(DiscoveryConvergence::ImpactMapAccepted {
                                evidence_id: impact_map.evidence_id.clone(),
                            })
                    {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "discovery_impact_map_proof_binding_mismatch",
                        });
                    }
                }
            }
            ProofKind::PlanAccepted => {
                self.require_active_proof_node(proof, NodeKind::Planning)?;
                if let Some(planning) = &self.planning {
                    let plan = planning.accepted_plan.as_ref().ok_or_else(|| {
                        ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "plan_accepted_proof_without_accepted_plan",
                        }
                    })?;
                    if proof != &self.planning_acceptance_proof(plan) {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "plan_accepted_proof_binding_mismatch",
                        });
                    }
                }
            }
            ProofKind::MutationVerified => {
                self.require_one_active_node_matching(proof, |kind| {
                    matches!(kind, NodeKind::Implementation | NodeKind::ValidationRepair)
                })?;
                let node_id = proof
                    .node_ids
                    .first()
                    .expect("one active proof node was required");
                let is_typed_implementation_node =
                    self.implementation.as_ref().is_some_and(|implementation| {
                        implementation.node_targets.contains_key(node_id)
                    });
                let is_typed_repair_node = self.validation.as_ref().is_some_and(|validation| {
                    validation
                        .current_failure()
                        .and_then(|failure| validation.selections.get(&failure.failure_revision_id))
                        .is_some_and(|selection| selection.repair_node.id == *node_id)
                });
                if is_typed_implementation_node || is_typed_repair_node {
                    let evidence = self
                        .mutation
                        .current_target(node_id)
                        .and_then(|target| target.verified.as_ref())
                        .ok_or_else(|| ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "mutation_verification_evidence_missing",
                        })?;
                    if proof != &self.mutation_verification_proof(evidence)? {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "mutation_verification_proof_binding_mismatch",
                        });
                    }
                } else {
                    let evidence = self.event_log.iter().find_map(|stored| {
                        let DomainEvent::Mutation(MutationEvent::MutationVerified { evidence }) =
                            &stored.envelope.payload
                        else {
                            return None;
                        };
                        proof
                            .related_evidence_ids
                            .contains(&evidence.evidence_id)
                            .then_some(evidence)
                    });
                    let has_recorded_mutation_for_node =
                        proof.node_ids.first().is_some_and(|node_id| {
                            self.event_log.iter().any(|stored| {
                                matches!(
                                    &stored.envelope.payload,
                                    DomainEvent::Mutation(MutationEvent::MutationVerified { evidence })
                                        if &evidence.node_id == node_id
                                )
                            })
                        });
                    if has_recorded_mutation_for_node && evidence.is_none() {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "mutation_verification_evidence_missing",
                        });
                    }
                    if let Some(evidence) = evidence
                        && proof != &self.mutation_verification_proof(evidence)?
                    {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "mutation_verification_proof_binding_mismatch",
                        });
                    }
                }
            }
            ProofKind::AlreadySatisfied => {
                self.require_one_active_node_matching(proof, |kind| {
                    matches!(kind, NodeKind::Implementation | NodeKind::ValidationRepair)
                })?;
                let node_id = proof
                    .node_ids
                    .first()
                    .expect("one active proof node was required");
                if self.validation.is_some()
                    && self
                        .nodes
                        .get(node_id)
                        .is_some_and(|node| node.kind == NodeKind::ValidationRepair)
                {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "repair_already_satisfied_proof_unavailable",
                    });
                }
                if self
                    .implementation
                    .as_ref()
                    .is_some_and(|implementation| implementation.node_targets.contains_key(node_id))
                {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "already_satisfied_proof_unavailable",
                    });
                }
            }
            ProofKind::ImplementationBarrier => {
                self.validate_implementation_barrier_proof(proof)?;
            }
            ProofKind::ValidationPassed => {
                self.require_active_proof_node(proof, NodeKind::Validation)?;
                let node_id = proof
                    .node_ids
                    .first()
                    .expect("one active validation node was required");
                if self.validation.is_some() && proof != &self.validation_pass_proof(node_id)? {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "validation_pass_proof_binding_mismatch",
                    });
                }
            }
            ProofKind::ValidationFailure => {
                self.require_failed_validation_proof(proof)?;
                if let Some(validation) = &self.validation {
                    let failure = validation.current_failure().ok_or_else(|| {
                        ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "validation_failure_revision_missing",
                        }
                    })?;
                    if proof != &self.validation_failure_proof(failure)? {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "validation_failure_proof_binding_mismatch",
                        });
                    }
                }
            }
            ProofKind::RepairEligibility => {
                self.require_stage_for_proof(proof, ProtocolStage::Repair)?;
                let Some(current_failure) = self.latest_transition_proof.as_ref() else {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "current_validation_failure_proof_missing",
                    });
                };
                let [related_failure] = proof.related_proof_ids.as_slice() else {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "repair_eligibility_not_bound_to_current_failure",
                    });
                };
                if self.proof_kind(current_failure) != Some(ProofKind::ValidationFailure)
                    || related_failure != current_failure
                {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "repair_eligibility_not_bound_to_current_failure",
                    });
                }
                if let Some(validation) = &self.validation {
                    let failure_id = validation.active_failure.as_ref().ok_or_else(|| {
                        ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "repair_failure_revision_missing",
                        }
                    })?;
                    let selection = validation.selections.get(failure_id).ok_or_else(|| {
                        ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "repair_selection_missing",
                        }
                    })?;
                    if proof != &self.repair_eligibility_proof(selection)? {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "repair_eligibility_proof_binding_mismatch",
                        });
                    }
                }
            }
            ProofKind::RepairVerified => {
                self.require_active_proof_node(proof, NodeKind::ValidationRepair)?;
                if self.validation.is_some() {
                    let evidence = proof
                        .related_evidence_ids
                        .first()
                        .and_then(|evidence_id| {
                            self.mutation
                                .current_target(
                                    proof
                                        .node_ids
                                        .first()
                                        .expect("active repair proof node was required"),
                                )
                                .and_then(|target| target.verified.as_ref())
                                .filter(|evidence| &evidence.evidence_id == evidence_id)
                        })
                        .ok_or_else(|| ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "repair_verification_evidence_missing",
                        })?;
                    if proof != &self.repair_verification_proof(evidence)? {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "repair_verification_proof_binding_mismatch",
                        });
                    }
                }
            }
            ProofKind::ValidationRerunScheduled => {
                self.validate_validation_rerun_proof(proof)?;
                if let Some(validation) = &self.validation {
                    let rerun = validation.pending_rerun.as_ref().ok_or_else(|| {
                        ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "validation_rerun_record_missing",
                        }
                    })?;
                    if proof != &self.validation_rerun_proof(rerun)? {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "validation_rerun_proof_binding_mismatch",
                        });
                    }
                }
            }
            ProofKind::RequiredValidationPassed => {
                self.validate_required_validation_proof(proof)?;
                if self.validation.is_some() && proof != &self.required_validation_proof()? {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "required_validation_proof_binding_mismatch",
                    });
                }
            }
            ProofKind::ReviewCompleted => {
                self.require_active_proof_node(proof, NodeKind::Review)?;
                if self.review.is_some() && proof != &self.review_completion_proof()? {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "review_completion_proof_binding_mismatch",
                    });
                }
            }
            ProofKind::CompletionEvaluated => {
                self.require_active_proof_node(proof, NodeKind::CompletionEvaluation)?;
                if self.review.is_some() && proof != &self.completion_evaluation_proof()? {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "completion_evaluation_proof_binding_mismatch",
                    });
                }
            }
            ProofKind::PublicationEligibility => {
                self.validate_publication_eligibility_proof(proof)?;
            }
            ProofKind::PublicationCompleted => {
                self.require_active_proof_node(proof, NodeKind::Publication)?;
                if self.publication.is_some() && proof != &self.publication_completion_proof()? {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof.id.clone(),
                        code: "publication_completion_proof_binding_mismatch",
                    });
                }
            }
            ProofKind::NoOpSatisfied => {
                self.require_active_proof_node(proof, NodeKind::Planning)?;
                if let Some(planning) = &self.planning {
                    let no_op = planning.accepted_no_op.as_ref().ok_or_else(|| {
                        ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "no_op_proof_without_accepted_no_op",
                        }
                    })?;
                    if proof != &self.planning_no_op_proof(no_op) {
                        return Err(ProtocolViolation::InvalidProof {
                            proof_id: proof.id.clone(),
                            code: "no_op_proof_binding_mismatch",
                        });
                    }
                }
            }
        }
        for related_proof_id in &proof.related_proof_ids {
            if !self.proofs.contains_key(related_proof_id) {
                return Err(ProtocolViolation::UnknownProof {
                    proof_id: related_proof_id.clone(),
                });
            }
        }
        for evidence_id in &proof.related_evidence_ids {
            if !self.has_protocol_evidence(evidence_id) {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof.id.clone(),
                    code: "related_evidence_missing",
                });
            }
        }
        Ok(())
    }

    pub(super) fn require_stage_for_proof(
        &self,
        proof: &ProofRecord,
        expected: ProtocolStage,
    ) -> Result<(), ProtocolViolation> {
        if self.stage() != expected {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "proof_recorded_in_wrong_position",
            });
        }
        Ok(())
    }

    pub(super) fn require_active_proof_node(
        &self,
        proof: &ProofRecord,
        expected: NodeKind,
    ) -> Result<(), ProtocolViolation> {
        self.require_one_active_node_matching(proof, |kind| kind == expected)
    }

    pub(super) fn validate_implementation_barrier_proof(
        &self,
        proof: &ProofRecord,
    ) -> Result<(), ProtocolViolation> {
        self.require_stage_for_proof(proof, ProtocolStage::Implementation)?;
        let required = self
            .required_nodes(NodeKind::Implementation)
            .into_iter()
            .map(|node| node.id.clone())
            .collect::<BTreeSet<_>>();
        let supplied = proof.node_ids.iter().cloned().collect::<BTreeSet<_>>();
        if required.is_empty() || supplied != required {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "implementation_barrier_node_set_mismatch",
            });
        }
        for node_id in required {
            let node = self.nodes.get(&node_id).expect("required node exists");
            if !matches!(
                self.succeeded_proof_kind(node),
                Some(ProofKind::MutationVerified | ProofKind::AlreadySatisfied)
            ) {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof.id.clone(),
                    code: "implementation_node_not_verified",
                });
            }
        }
        if self.event_log.iter().any(|stored| {
            matches!(
                stored.envelope.payload,
                DomainEvent::Mutation(MutationEvent::MutationVerified { .. })
            )
        }) && proof != &self.implementation_barrier_proof()?
        {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "implementation_barrier_proof_binding_mismatch",
            });
        }
        Ok(())
    }

    pub(super) fn has_proof_kind_for_current_revision(&self, kind: ProofKind) -> bool {
        self.proofs.values().any(|proof| {
            proof.kind == kind && proof.repository_revision == self.repository_revision
        })
    }
}
