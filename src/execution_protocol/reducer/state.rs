use super::*;

impl ExecutionState {
    pub(super) fn validate_event_envelope(
        &self,
        event: &ProtocolEventEnvelope,
    ) -> Result<(), ProtocolViolation> {
        if event.protocol_version != EXECUTION_PROTOCOL_VERSION {
            return Err(ProtocolViolation::UnsupportedVersion {
                found: event.protocol_version,
            });
        }
        if event.event_schema_version != PROTOCOL_EVENT_SCHEMA_VERSION {
            return Err(ProtocolViolation::EnvelopeMismatch {
                field: "event_schema_version",
            });
        }
        if event.execution_id != self.execution_id {
            return Err(ProtocolViolation::EnvelopeMismatch {
                field: "execution_id",
            });
        }
        if event.execution_attempt != self.execution_attempt {
            return Err(ProtocolViolation::EnvelopeMismatch {
                field: "execution_attempt",
            });
        }
        // A writer that built its event from an older state also derived its
        // context from that state, so report the stale revision first.
        if event.aggregate_revision_before != self.aggregate_revision {
            return Err(ProtocolViolation::RevisionConflict {
                expected: event.aggregate_revision_before,
                actual: self.aggregate_revision,
            });
        }
        event.validate_context_against(self)?;
        if event.repository_revision != self.repository_revision {
            return Err(ProtocolViolation::EnvelopeMismatch {
                field: "repository_revision",
            });
        }
        if event.semantic_key.trim().is_empty()
            || event.semantic_identity != event.expected_semantic_identity()?
        {
            return Err(ProtocolViolation::InvalidEventIdentity {
                event_id: event.event_id.clone(),
            });
        }
        if event.event_id != event.expected_event_id()? {
            return Err(ProtocolViolation::InvalidEventIdentity {
                event_id: event.event_id.clone(),
            });
        }
        let expected_sequence = self.next_sequence();
        if event.sequence != expected_sequence {
            return Err(ProtocolViolation::SequenceConflict {
                expected: expected_sequence,
                actual: event.sequence,
            });
        }
        Ok(())
    }

    pub(super) fn apply_payload(&mut self, payload: &DomainEvent) -> Result<(), ProtocolViolation> {
        match payload {
            DomainEvent::Profile(event) => self.apply_profile_event(event),
            DomainEvent::Discovery(event) => self.apply_discovery_event(event),
            DomainEvent::Planning(event) => self.apply_planning_event(event),
            DomainEvent::Implementation(event) => self.apply_implementation_event(event),
            DomainEvent::Mutation(event) => self.apply_mutation_event(event),
            DomainEvent::Validation(event) => self.apply_validation_event(event),
            DomainEvent::Review(event) => self.apply_review_event(event),
            DomainEvent::Publication(event) => self.apply_publication_event(event),
            DomainEvent::Evidence(event) => self.apply_evidence_event(event),
            DomainEvent::Graph(event) => self.apply_graph_event(event),
            DomainEvent::Budget(event) => self.apply_budget_event(event),
            DomainEvent::Lifecycle(event) => self.apply_lifecycle_event(event),
            DomainEvent::Terminal(event) => self.apply_terminal_event(event),
        }
    }

    pub(super) fn apply_profile_event(
        &mut self,
        event: &ProfileEvent,
    ) -> Result<(), ProtocolViolation> {
        match event {
            ProfileEvent::RepositoryProfileRecorded { profile } => {
                if self.stage() != ProtocolStage::Profiling {
                    return Err(ProtocolViolation::RepositoryProfile {
                        code: "repository_profile_recorded_outside_profiling",
                    });
                }
                if self.repository_profile.is_some() {
                    return Err(ProtocolViolation::RepositoryProfile {
                        code: "repository_profile_already_recorded",
                    });
                }
                profile.validate()?;
                if profile.repository_revision != self.repository_revision {
                    return Err(ProtocolViolation::RepositoryProfile {
                        code: "repository_profile_revision_mismatch",
                    });
                }
                self.repository_profile = Some(profile.clone());
                Ok(())
            }
        }
    }

    pub(super) fn engineering_ancestry(&self) -> Result<EngineeringAncestryV1, ProtocolViolation> {
        let required = self.required_validation_proof()?;
        if self.proofs.get(&required.id) != Some(&required) {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_required_validation_proof_missing",
            });
        }
        let mut anchors = BTreeSet::new();
        let mut validation_pass_ids = required.related_proof_ids.clone();
        validation_pass_ids.sort();
        for proof_id in &validation_pass_ids {
            let proof =
                self.proofs
                    .get(proof_id)
                    .ok_or_else(|| ProtocolViolation::UnknownProof {
                        proof_id: proof_id.clone(),
                    })?;
            if proof.kind != ProofKind::ValidationPassed
                || proof.repository_revision != self.repository_revision
                || proof.related_proof_ids.len() != 1
            {
                return Err(ProtocolViolation::ReviewContract {
                    code: "review_validation_pass_ancestry_invalid",
                });
            }
            anchors.insert(proof.related_proof_ids[0].clone());
        }
        let anchors = anchors.into_iter().collect::<Vec<_>>();
        let [current_anchor] = anchors.as_slice() else {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_validation_anchor_ambiguous",
            });
        };
        let mut visited = BTreeSet::new();
        let mut ordered = self.trace_engineering_anchor(current_anchor, &mut visited)?;
        let implementation_barrier_proof_id =
            ordered
                .first()
                .cloned()
                .ok_or(ProtocolViolation::ReviewContract {
                    code: "review_implementation_barrier_missing",
                })?;
        ordered.extend(validation_pass_ids);
        ordered.push(required.id.clone());
        let repository_fingerprints = self
            .event_log
            .iter()
            .filter_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::MutationVerified { evidence })
                    if evidence.repository_revision_after == self.repository_revision =>
                {
                    Some(evidence.repository_fingerprint_after.clone())
                }
                _ => None,
            })
            .collect::<BTreeSet<_>>();
        let repository_fingerprints = repository_fingerprints.into_iter().collect::<Vec<_>>();
        let [repository_fingerprint] = repository_fingerprints.as_slice() else {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_repository_fingerprint_ambiguous",
            });
        };
        EngineeringAncestryV1::new(
            self.repository_revision.clone(),
            repository_fingerprint.clone(),
            implementation_barrier_proof_id,
            required.id,
            ordered,
        )
        .map_err(Into::into)
    }

    pub(super) fn trace_engineering_anchor(
        &self,
        anchor_id: &ProofId,
        visited: &mut BTreeSet<ProofId>,
    ) -> Result<Vec<ProofId>, ProtocolViolation> {
        if !visited.insert(anchor_id.clone()) {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_engineering_ancestry_cycle",
            });
        }
        let anchor = self
            .proofs
            .get(anchor_id)
            .ok_or_else(|| ProtocolViolation::UnknownProof {
                proof_id: anchor_id.clone(),
            })?;
        match anchor.kind {
            ProofKind::ImplementationBarrier => {
                let lifecycle_barriers = self
                    .event_log
                    .iter()
                    .filter_map(|stored| match &stored.envelope.payload {
                        DomainEvent::Lifecycle(LifecycleEvent::PositionAdvanced {
                            from: ProtocolStage::Implementation,
                            to: ProtocolStage::Validation,
                            proof_id,
                        }) => Some(proof_id),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                if lifecycle_barriers != [anchor_id] {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_implementation_barrier_not_authoritative",
                    });
                }
                Ok(vec![anchor_id.clone()])
            }
            ProofKind::ValidationRerunScheduled => {
                let [repair_id] = anchor.related_proof_ids.as_slice() else {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_rerun_parent_invalid",
                    });
                };
                let repair =
                    self.proofs
                        .get(repair_id)
                        .ok_or_else(|| ProtocolViolation::UnknownProof {
                            proof_id: repair_id.clone(),
                        })?;
                if repair.kind != ProofKind::RepairVerified {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_rerun_repair_parent_invalid",
                    });
                }
                let eligibility_id = repair
                    .related_proof_ids
                    .iter()
                    .find(|proof_id| {
                        self.proof_kind(proof_id) == Some(ProofKind::RepairEligibility)
                    })
                    .cloned()
                    .ok_or(ProtocolViolation::ReviewContract {
                        code: "review_repair_eligibility_parent_missing",
                    })?;
                let mutation_id = repair
                    .related_proof_ids
                    .iter()
                    .find(|proof_id| self.proof_kind(proof_id) == Some(ProofKind::MutationVerified))
                    .cloned()
                    .ok_or(ProtocolViolation::ReviewContract {
                        code: "review_repair_mutation_parent_missing",
                    })?;
                if repair.related_proof_ids.len() != 2 {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_repair_parent_set_invalid",
                    });
                }
                let eligibility = self.proofs.get(&eligibility_id).ok_or_else(|| {
                    ProtocolViolation::UnknownProof {
                        proof_id: eligibility_id.clone(),
                    }
                })?;
                let [failure_id] = eligibility.related_proof_ids.as_slice() else {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_repair_failure_parent_invalid",
                    });
                };
                let failure =
                    self.proofs
                        .get(failure_id)
                        .ok_or_else(|| ProtocolViolation::UnknownProof {
                            proof_id: failure_id.clone(),
                        })?;
                if failure.kind != ProofKind::ValidationFailure {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_repair_failure_parent_invalid",
                    });
                }
                let [previous_anchor] = failure.related_proof_ids.as_slice() else {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_previous_validation_anchor_invalid",
                    });
                };
                let mut ordered = self.trace_engineering_anchor(previous_anchor, visited)?;
                for proof_id in [failure_id, &eligibility_id, &mutation_id, repair_id] {
                    if !visited.insert(proof_id.clone()) {
                        return Err(ProtocolViolation::ReviewContract {
                            code: "review_engineering_ancestry_duplicate",
                        });
                    }
                    ordered.push(proof_id.clone());
                }
                ordered.push(anchor_id.clone());
                Ok(ordered)
            }
            _ => Err(ProtocolViolation::ReviewContract {
                code: "review_validation_anchor_kind_invalid",
            }),
        }
    }

    pub(super) fn authoritative_implementation_step(&self) -> ImplementationStep {
        let Some(implementation) = &self.implementation else {
            return ImplementationStep::SelectTarget;
        };
        let Some(node) = self.active_node() else {
            let required = self.required_nodes(NodeKind::Implementation);
            return if !required.is_empty()
                && required
                    .iter()
                    .all(|node| matches!(node.state, NodeState::Succeeded { .. }))
            {
                ImplementationStep::Barrier
            } else {
                ImplementationStep::SelectTarget
            };
        };
        if node.kind != NodeKind::Implementation {
            return ImplementationStep::SelectTarget;
        }
        let Some(context) = implementation.context_for_node(&node.id) else {
            return ImplementationStep::PrepareContext;
        };
        let Some(target) = self.mutation.contexts.get(&context.context_manifest_id) else {
            return ImplementationStep::GenerateCandidate;
        };
        if target.verified.is_some() {
            return ImplementationStep::VerifyRepository;
        }
        let Some(attempt) = target.attempts.values().next_back() else {
            return ImplementationStep::GenerateCandidate;
        };
        if attempt.application.is_some() {
            return ImplementationStep::VerifyRepository;
        }
        if attempt.candidate.is_some() {
            ImplementationStep::ApplyCandidate
        } else {
            ImplementationStep::GenerateCandidate
        }
    }

    pub(super) fn refresh_implementation_step(&mut self) {
        if self.stage() == ProtocolStage::Implementation {
            self.position =
                ProtocolPosition::Implementation(self.authoritative_implementation_step());
        }
    }

    pub(super) fn apply_evidence_event(
        &mut self,
        event: &EvidenceEvent,
    ) -> Result<(), ProtocolViolation> {
        match event {
            EvidenceEvent::ProofRecorded { proof } => self.record_proof(proof.clone()),
        }
    }

    pub(super) fn apply_implementation_event(
        &mut self,
        event: &ImplementationEvent,
    ) -> Result<(), ProtocolViolation> {
        if self.stage() != ProtocolStage::Implementation {
            return Err(ProtocolViolation::ImplementationContract {
                code: "implementation_event_outside_implementation",
            });
        }
        let node_id = match event {
            ImplementationEvent::TargetContextPrepared { prepared } => &prepared.node_id,
            ImplementationEvent::TargetContextSuperseded { supersession } => &supersession.node_id,
        };
        if self.mutation.current_target(node_id).is_some_and(|target| {
            target.verified.is_some()
                || target.convergence.is_some()
                || target.readiness_convergence.is_some()
        }) {
            return Err(ProtocolViolation::MutationContract {
                code: "implementation_context_change_after_mutation_terminal",
            });
        }
        match event {
            ImplementationEvent::TargetContextPrepared { prepared } => {
                let node = self.nodes.get(&prepared.node_id).ok_or_else(|| {
                    ProtocolViolation::UnknownNode {
                        node_id: prepared.node_id.clone(),
                    }
                })?;
                if node.kind != NodeKind::Implementation {
                    return Err(ProtocolViolation::ImplementationContract {
                        code: "target_context_node_kind_mismatch",
                    });
                }
                let NodeState::Active { attempt } = node.state else {
                    return Err(ProtocolViolation::InvalidNodeState {
                        node_id: node.id.clone(),
                        code: "target_context_owner_not_active",
                    });
                };
                if attempt != prepared.node_attempt {
                    return Err(ProtocolViolation::ImplementationContract {
                        code: "target_context_node_attempt_mismatch",
                    });
                }
                let planning =
                    self.planning
                        .as_ref()
                        .ok_or(ProtocolViolation::ImplementationContract {
                            code: "implementation_planning_state_missing",
                        })?;
                let plan = planning.accepted_plan.as_ref().ok_or(
                    ProtocolViolation::ImplementationContract {
                        code: "implementation_accepted_plan_missing",
                    },
                )?;
                let discovery =
                    self.discovery
                        .as_ref()
                        .ok_or(ProtocolViolation::ImplementationContract {
                            code: "implementation_discovery_state_missing",
                        })?;
                let expected = build_target_context_load_request(
                    &self.execution_id,
                    self.execution_attempt,
                    &self.repository_revision,
                    node,
                    plan,
                    discovery,
                )?;
                prepared.validate_against_request(&expected)?;
                self.implementation
                    .as_mut()
                    .ok_or(ProtocolViolation::ImplementationContract {
                        code: "implementation_state_missing",
                    })?
                    .record_prepared_context((**prepared).clone())?;
                self.refresh_implementation_step();
                Ok(())
            }
            ImplementationEvent::TargetContextSuperseded { supersession } => {
                let node = self.nodes.get(&supersession.node_id).ok_or_else(|| {
                    ProtocolViolation::UnknownNode {
                        node_id: supersession.node_id.clone(),
                    }
                })?;
                if node.kind != NodeKind::Implementation {
                    return Err(ProtocolViolation::ImplementationContract {
                        code: "target_context_supersession_node_kind_mismatch",
                    });
                }
                let NodeState::Active { attempt } = node.state else {
                    return Err(ProtocolViolation::InvalidNodeState {
                        node_id: node.id.clone(),
                        code: "target_context_supersession_owner_not_active",
                    });
                };
                if attempt != supersession.node_attempt {
                    return Err(ProtocolViolation::ImplementationContract {
                        code: "target_context_supersession_binding_mismatch",
                    });
                }
                let authoritative_drift = {
                    let (bound_node, target, context) =
                        self.mutation_binding(&node.id, &supersession.context_manifest_id)?;
                    let mutation_target = self.mutation.current_target(&node.id).ok_or(
                        ProtocolViolation::MutationContract {
                            code: "mutation_current_target_missing",
                        },
                    )?;
                    let mutation_attempt = mutation_target.attempts.values().next_back().ok_or(
                        ProtocolViolation::MutationContract {
                            code: "mutation_attempt_missing",
                        },
                    )?;
                    let failure = mutation_attempt.failure.as_ref().ok_or(
                        ProtocolViolation::MutationContract {
                            code: "target_context_drift_adoption_not_authoritative",
                        },
                    )?;
                    match select_mutation_recovery(
                        bound_node,
                        &target,
                        context,
                        &mutation_target.feasibility,
                        &mutation_attempt.policy,
                        failure,
                    )? {
                        MutationRecoveryDecision::RebuildContext { drift } => drift,
                        _ => {
                            return Err(ProtocolViolation::MutationContract {
                                code: "target_context_drift_adoption_not_authoritative",
                            });
                        }
                    }
                };
                if supersession.prepared_repository_revision != self.repository_revision
                    || authoritative_drift.expected_revision != self.repository_revision
                    || authoritative_drift.observed_revision
                        != supersession.replacement_repository_revision
                    || !authoritative_drift.context_rebuild_required
                {
                    return Err(ProtocolViolation::MutationContract {
                        code: "target_context_drift_adoption_not_authoritative",
                    });
                }
                let rebuilds = node.usage.context_rebuilds.saturating_add(1);
                if rebuilds > node.budget.max_context_rebuilds {
                    return Err(ProtocolViolation::BudgetExceeded {
                        node_id: Some(node.id.clone()),
                        dimension: "context_rebuilds",
                    });
                }
                let node_id = node.id.clone();
                self.implementation
                    .as_mut()
                    .ok_or(ProtocolViolation::ImplementationContract {
                        code: "implementation_state_missing",
                    })?
                    .supersede_context((**supersession).clone())?;
                self.nodes
                    .get_mut(&node_id)
                    .expect("context owner was checked")
                    .usage
                    .context_rebuilds = rebuilds;
                self.budgets.mission_usage.context_rebuilds = self
                    .budgets
                    .mission_usage
                    .context_rebuilds
                    .saturating_add(1);
                self.repository_revision = supersession.replacement_repository_revision.clone();
                self.refresh_implementation_step();
                Ok(())
            }
        }
    }

    pub(super) fn apply_lifecycle_event(
        &mut self,
        event: &LifecycleEvent,
    ) -> Result<(), ProtocolViolation> {
        match event {
            LifecycleEvent::PositionAdvanced { from, to, proof_id } => {
                self.advance_position(*from, *to, proof_id)
            }
        }
    }

    pub(super) fn advance_position(
        &mut self,
        from: ProtocolStage,
        to: ProtocolStage,
        proof_id: &ProofId,
    ) -> Result<(), ProtocolViolation> {
        if self.stage() != from {
            return Err(ProtocolViolation::IllegalTransition {
                from: self.stage(),
                to,
            });
        }
        if self.repository_profile.is_some() {
            match (from, to) {
                (ProtocolStage::Profiling, ProtocolStage::Discovery) => {
                    let discovery =
                        self.discovery
                            .as_ref()
                            .ok_or(ProtocolViolation::DiscoveryContract {
                                code: "discovery_transition_without_goal",
                            })?;
                    if self
                        .repository_profile
                        .as_ref()
                        .is_none_or(|profile| profile.profile_id != discovery.repository_profile_id)
                    {
                        return Err(ProtocolViolation::DiscoveryContract {
                            code: "discovery_transition_profile_binding_mismatch",
                        });
                    }
                }
                (ProtocolStage::Discovery, ProtocolStage::Planning)
                    if self.current_discovery_action.is_some()
                        || !self.discovery.as_ref().is_some_and(|discovery| {
                            matches!(
                                &discovery.convergence,
                                Some(DiscoveryConvergence::ImpactMapAccepted { .. })
                            )
                        }) =>
                {
                    return Err(ProtocolViolation::DiscoveryContract {
                        code: "planning_transition_without_discovery_convergence",
                    });
                }
                _ => {}
            }
        }
        if self.active_node().is_some() || self.has_open_model_call() {
            return Err(ProtocolViolation::Invariant {
                code: "transition_with_active_owner",
                detail: format!("cannot leave {from:?} while work remains active"),
            });
        }
        if self.repository_profile.is_some()
            && from == ProtocolStage::Planning
            && to == ProtocolStage::Implementation
        {
            let planning = self
                .planning
                .as_ref()
                .ok_or(ProtocolViolation::PlanningContract {
                    code: "planning_transition_without_state",
                })?;
            if self.current_planning_action.is_some()
                || planning.accepted_plan.is_none()
                || planning.accepted_no_op.is_some()
                || planning.convergence.is_some()
            {
                return Err(ProtocolViolation::PlanningContract {
                    code: "implementation_transition_without_accepted_plan",
                });
            }
        }
        let required =
            transition_proof(from, to).ok_or(ProtocolViolation::IllegalTransition { from, to })?;
        if self.proof_kind(proof_id) != Some(required) {
            return Err(ProtocolViolation::MissingTransitionProof { required });
        }
        self.validate_transition_completion(from, to, proof_id)?;
        if let Some(profile) = self.repository_profile.as_ref()
            && from == ProtocolStage::Discovery
            && to == ProtocolStage::Planning
        {
            if self.planning.is_some() || self.current_planning_action.is_some() {
                return Err(ProtocolViolation::PlanningContract {
                    code: "planning_state_already_initialized",
                });
            }
            let discovery = self
                .discovery
                .as_ref()
                .ok_or(ProtocolViolation::PlanningContract {
                    code: "planning_discovery_state_missing",
                })?;
            self.planning = Some(PlanningState::new(
                NodeId::new("protocol-v1:planning"),
                profile,
                discovery,
            )?);
        }
        if self.repository_profile.is_some()
            && from == ProtocolStage::Planning
            && to == ProtocolStage::Implementation
        {
            if self.implementation.is_some() {
                return Err(ProtocolViolation::ImplementationContract {
                    code: "implementation_state_already_initialized",
                });
            }
            let plan = self
                .planning
                .as_ref()
                .and_then(|planning| planning.accepted_plan.as_ref())
                .ok_or(ProtocolViolation::ImplementationContract {
                    code: "implementation_accepted_plan_missing",
                })?;
            self.implementation = Some(ImplementationState::new(plan)?);
        }
        if from == ProtocolStage::Implementation
            && to == ProtocolStage::Validation
            && let Some(policy) = self.validation_policy.as_ref()
        {
            if self.validation.is_some() {
                return Err(ProtocolViolation::ValidationContract {
                    code: "validation_state_already_initialized",
                });
            }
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
            let graph = materialize_accepted_plan(plan, &self.plan_graph_budget)?;
            let gates =
                build_validation_gates(plan, &graph, profile, policy, &self.repository_revision)?;
            self.validation = Some(ValidationState::new(gates, policy, plan)?);
        }
        if from == ProtocolStage::Validation && to == ProtocolStage::Repair {
            for node in self
                .nodes
                .values_mut()
                .filter(|node| node.kind == NodeKind::Validation && node.state == NodeState::Ready)
            {
                node.state = NodeState::Pending;
            }
        }
        if from == ProtocolStage::Validation
            && to == ProtocolStage::Review
            && let Some(policy) = self.finalization_policy.as_ref().cloned()
        {
            if self.review.is_some() {
                return Err(ProtocolViolation::ReviewContract {
                    code: "review_state_already_initialized",
                });
            }
            policy.validate()?;
            let plan = self
                .planning
                .as_ref()
                .and_then(|planning| planning.accepted_plan.as_ref())
                .ok_or(ProtocolViolation::ReviewContract {
                    code: "review_accepted_plan_missing",
                })?;
            let review_node_id = self.single_required_node_id(NodeKind::Review)?;
            let completion_node_id =
                self.single_required_node_id(NodeKind::CompletionEvaluation)?;
            let ancestry = self.engineering_ancestry()?;
            self.review = Some(ReviewStateV1::new(
                plan,
                &policy,
                ancestry,
                review_node_id,
                completion_node_id,
            )?);
        }
        if from == ProtocolStage::Review
            && to == ProtocolStage::Publication
            && let Some(policy) = self.finalization_policy.as_ref().cloned()
        {
            if self.publication.is_some() {
                return Err(ProtocolViolation::PublicationContract {
                    code: "publication_state_already_initialized",
                });
            }
            let eligibility = self
                .review
                .as_ref()
                .and_then(|review| review.eligibility.as_deref())
                .ok_or(ProtocolViolation::PublicationContract {
                    code: "publication_eligibility_missing",
                })?;
            let publication_node_id = self.single_required_node_id(NodeKind::Publication)?;
            self.publication = Some(PublicationStateV1::new(
                self.execution_id.clone(),
                publication_node_id,
                &policy.publication,
                eligibility,
            )?);
        }
        self.position = ProtocolPosition::initial(to);
        self.latest_transition_proof = Some(proof_id.clone());
        self.refresh_ready_nodes();
        self.refresh_implementation_step();
        self.refresh_validation_step();
        self.refresh_review_step();
        self.refresh_publication_step();
        Ok(())
    }

    pub(super) fn validate_transition_completion(
        &self,
        from: ProtocolStage,
        to: ProtocolStage,
        proof_id: &ProofId,
    ) -> Result<(), ProtocolViolation> {
        let expected_node = match (from, to) {
            (ProtocolStage::Discovery, ProtocolStage::Planning) => Some(NodeKind::Discovery),
            (ProtocolStage::Planning, ProtocolStage::Implementation) => Some(NodeKind::Planning),
            (ProtocolStage::Validation, ProtocolStage::Repair) if self.validation.is_some() => {
                let failure = self
                    .validation
                    .as_ref()
                    .and_then(ValidationState::current_failure)
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "validation_transition_failure_missing",
                    })?;
                let expected = self.validation_failure_proof(failure)?;
                if proof_id != &expected.id || self.proofs.get(proof_id) != Some(&expected) {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof_id.clone(),
                        code: "validation_failure_transition_proof_mismatch",
                    });
                }
                None
            }
            (ProtocolStage::Repair, ProtocolStage::Validation) if self.validation.is_some() => {
                if !self
                    .required_nodes(NodeKind::ValidationRepair)
                    .into_iter()
                    .all(|node| matches!(node.state, NodeState::Succeeded { .. }))
                {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof_id.clone(),
                        code: "repair_node_not_completed",
                    });
                }
                let rerun = self
                    .validation
                    .as_ref()
                    .and_then(|validation| validation.pending_rerun.as_ref())
                    .ok_or(ProtocolViolation::ValidationContract {
                        code: "repair_transition_rerun_missing",
                    })?;
                let expected = self.validation_rerun_proof(rerun)?;
                if proof_id != &expected.id || self.proofs.get(proof_id) != Some(&expected) {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof_id.clone(),
                        code: "validation_rerun_transition_proof_mismatch",
                    });
                }
                None
            }
            (ProtocolStage::Validation, ProtocolStage::Review) if self.validation.is_some() => {
                let expected = self.required_validation_proof()?;
                if proof_id != &expected.id || self.proofs.get(proof_id) != Some(&expected) {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof_id.clone(),
                        code: "required_validation_transition_proof_mismatch",
                    });
                }
                None
            }
            (ProtocolStage::Review, ProtocolStage::Publication) if self.review.is_some() => {
                let expected = self.publication_eligibility_proof()?;
                if proof_id != &expected.id || self.proofs.get(proof_id) != Some(&expected) {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof_id.clone(),
                        code: "publication_eligibility_transition_proof_mismatch",
                    });
                }
                None
            }
            _ => None,
        };
        if let Some(expected_node) = expected_node
            && self
                .required_nodes(expected_node)
                .into_iter()
                .any(|node| !matches!(node.state, NodeState::Succeeded { .. }))
        {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof_id.clone(),
                code: "phase_owner_node_not_completed",
            });
        }
        Ok(())
    }

    pub(super) fn has_protocol_evidence(&self, evidence_id: &EvidenceId) -> bool {
        self.has_discovery_evidence(evidence_id)
            || self
                .finalization_policy
                .as_ref()
                .is_some_and(|policy| &policy.policy_evidence_id == evidence_id)
            || self.review.as_ref().is_some_and(|review| {
                review
                    .diff_manifest
                    .as_ref()
                    .is_some_and(|manifest| manifest.manifest_id.as_str() == evidence_id.as_str())
                    || review.page_reviews.values().any(|page| {
                        page.observation_id.as_str() == evidence_id.as_str()
                            || page
                                .findings
                                .iter()
                                .any(|finding| &finding.finding_id == evidence_id)
                    })
                    || review
                        .diff_review
                        .as_ref()
                        .is_some_and(|record| record.review_id.as_str() == evidence_id.as_str())
                    || review
                        .completion
                        .as_ref()
                        .is_some_and(|record| record.evaluation_id.as_str() == evidence_id.as_str())
                    || review
                        .authority
                        .as_ref()
                        .is_some_and(|record| record.authority_id.as_str() == evidence_id.as_str())
                    || review.eligibility.as_ref().is_some_and(|record| {
                        record.eligibility_id.as_str() == evidence_id.as_str()
                    })
            })
            || self.publication.as_ref().is_some_and(|publication| {
                publication.attempts.iter().any(|record| {
                    record
                        .observation
                        .as_ref()
                        .is_some_and(|observation| match observation {
                            PublicationAttemptObservationV1::Commit(observation) => {
                                observation.observation_id.as_str() == evidence_id.as_str()
                            }
                            PublicationAttemptObservationV1::Push(observation) => {
                                observation.observation_id.as_str() == evidence_id.as_str()
                            }
                            PublicationAttemptObservationV1::PullRequest(observation) => {
                                observation.observation_id.as_str() == evidence_id.as_str()
                            }
                        })
                }) || publication.completion.as_ref().is_some_and(|completion| {
                    completion.completion_id.as_str() == evidence_id.as_str()
                })
            })
            || self.validation.as_ref().is_some_and(|validation| {
                validation.evidence.values().any(|evidence| {
                    evidence.evidence_id.as_str() == evidence_id.as_str()
                        || evidence
                            .diagnostics
                            .iter()
                            .any(|diagnostic| &diagnostic.diagnostic_id == evidence_id)
                }) || validation
                    .reruns
                    .values()
                    .any(|rerun| &rerun.rerun_id == evidence_id)
            })
            || self.event_log.iter().any(|stored| {
                matches!(
                    &stored.envelope.payload,
                    DomainEvent::Mutation(MutationEvent::MutationVerified { evidence })
                        if &evidence.evidence_id == evidence_id
                )
            })
    }

    pub(crate) fn validate_invariants(&self) -> Result<(), ProtocolViolation> {
        if self.protocol_version != EXECUTION_PROTOCOL_VERSION {
            return Err(ProtocolViolation::UnsupportedVersion {
                found: self.protocol_version,
            });
        }
        if self.protocol_mode == ExecutionProtocolModeV1::StrictV1 {
            self.validate_strict_bootstrap_contract()?;
        }
        if self.execution_id.is_empty() {
            return Err(ProtocolViolation::InvalidIdentity {
                field: "execution_id",
            });
        }
        if self.execution_attempt == 0 {
            return Err(ProtocolViolation::InvalidIdentity {
                field: "execution_attempt",
            });
        }
        if self.initial_repository_revision.is_empty() || self.repository_revision.is_empty() {
            return Err(ProtocolViolation::InvalidIdentity {
                field: "repository_revision",
            });
        }
        self.plan_graph_budget.validate()?;
        self.validate_event_log()?;
        self.validate_phase2_invariants()?;
        self.validate_phase3_invariants()?;
        self.validate_phase4_invariants()?;
        self.validate_phase5_invariants()?;
        self.validate_phase6_invariants()?;
        self.validate_phase7_invariants()?;
        self.validate_cached_position()?;
        self.validate_graph()?;
        self.validate_budget_invariants()?;
        self.validate_terminal_invariants()?;
        Ok(())
    }

    pub(in crate::execution_protocol) fn require_trusted_bootstrap(
        &self,
    ) -> Result<(), ProtocolViolation> {
        if !self.trusted_bootstrap {
            return Err(ProtocolViolation::Invariant {
                code: "untrusted_execution_snapshot",
                detail: "snapshot must be restored from a separately trusted bootstrap".into(),
            });
        }
        Ok(())
    }

    pub(super) fn validate_event_log(&self) -> Result<(), ProtocolViolation> {
        if self.aggregate_revision != self.event_log.len() as u64 {
            return Err(ProtocolViolation::Invariant {
                code: "aggregate_revision_event_count_mismatch",
                detail: format!(
                    "revision={} events={}",
                    self.aggregate_revision,
                    self.event_log.len()
                ),
            });
        }
        if self.event_payload_hashes.len() != self.event_log.len() {
            return Err(ProtocolViolation::Invariant {
                code: "event_index_size_mismatch",
                detail: "event hash index does not match event log".into(),
            });
        }
        let mut recorded_proofs = BTreeMap::new();
        let mut recorded_model_calls = BTreeMap::new();
        let mut recorded_event_ids = BTreeSet::new();
        let mut correlation_id = None;
        let mut derived_repository_revision = self.initial_repository_revision.clone();
        for (index, stored) in self.event_log.iter().enumerate() {
            let expected_sequence = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
            if stored.envelope.sequence != expected_sequence
                || stored.envelope.aggregate_revision_before != expected_sequence.saturating_sub(1)
            {
                return Err(ProtocolViolation::Invariant {
                    code: "event_sequence_is_not_contiguous",
                    detail: format!(
                        "event `{}` has sequence {}",
                        stored.envelope.event_id, stored.envelope.sequence
                    ),
                });
            }
            if stored.envelope.protocol_version != EXECUTION_PROTOCOL_VERSION
                || stored.envelope.event_schema_version != PROTOCOL_EVENT_SCHEMA_VERSION
                || stored.envelope.execution_id != self.execution_id
                || stored.envelope.execution_attempt != self.execution_attempt
                || stored.envelope.repository_revision != derived_repository_revision
                || stored.envelope.semantic_key.trim().is_empty()
                || stored.envelope.semantic_identity
                    != stored.envelope.expected_semantic_identity()?
                || stored.envelope.event_id != stored.envelope.expected_event_id()?
            {
                return Err(ProtocolViolation::Invariant {
                    code: "stored_event_envelope_invalid",
                    detail: format!(
                        "event `{}` does not bind to the aggregate",
                        stored.envelope.event_id
                    ),
                });
            }
            if (index == 0) != stored.envelope.causation_id.is_none()
                || stored
                    .envelope
                    .causation_id
                    .as_ref()
                    .is_some_and(|cause| !recorded_event_ids.contains(cause))
                || correlation_id
                    .as_ref()
                    .is_some_and(|expected| expected != &stored.envelope.correlation_id)
                || stored
                    .envelope
                    .node_id
                    .as_ref()
                    .is_some_and(|node_id| !self.nodes.contains_key(node_id))
            {
                return Err(ProtocolViolation::Invariant {
                    code: "stored_event_context_invalid",
                    detail: format!(
                        "event `{}` has invalid causation, correlation, or node ownership",
                        stored.envelope.event_id
                    ),
                });
            }
            correlation_id.get_or_insert_with(|| stored.envelope.correlation_id.clone());
            let hash = stored.envelope.canonical_hash()?;
            if stored.payload_hash != hash
                || self.event_payload_hashes.get(&stored.envelope.event_id) != Some(&hash)
            {
                return Err(ProtocolViolation::Invariant {
                    code: "stored_event_hash_mismatch",
                    detail: format!("event `{}` hash is inconsistent", stored.envelope.event_id),
                });
            }
            match &stored.envelope.payload {
                DomainEvent::Evidence(EvidenceEvent::ProofRecorded { proof }) => {
                    if recorded_proofs
                        .insert(proof.id.clone(), proof.clone())
                        .is_some()
                    {
                        return Err(ProtocolViolation::Invariant {
                            code: "event_log_contains_duplicate_proof",
                            detail: format!("proof `{}` appears more than once", proof.id),
                        });
                    }
                }
                DomainEvent::Budget(BudgetEvent::ModelCallAdmitted { admission }) => {
                    if recorded_model_calls
                        .insert(
                            admission.call_id.clone(),
                            ModelCallRecord {
                                admission: admission.clone(),
                                state: ModelCallState::Admitted,
                            },
                        )
                        .is_some()
                    {
                        return Err(ProtocolViolation::Invariant {
                            code: "event_log_model_call_lifecycle_invalid",
                            detail: format!(
                                "model call `{}` was admitted more than once",
                                admission.call_id
                            ),
                        });
                    }
                }
                DomainEvent::Budget(BudgetEvent::ModelCallReserved { call_id }) => {
                    let Some(record) = recorded_model_calls.get_mut(call_id) else {
                        return Err(ProtocolViolation::Invariant {
                            code: "event_log_model_call_lifecycle_invalid",
                            detail: format!("model call `{call_id}` was reserved before admission"),
                        });
                    };
                    if record.state != ModelCallState::Admitted {
                        return Err(ProtocolViolation::Invariant {
                            code: "event_log_model_call_lifecycle_invalid",
                            detail: format!("model call `{call_id}` has duplicate reservation"),
                        });
                    }
                    record.state = ModelCallState::Reserved;
                }
                DomainEvent::Budget(BudgetEvent::ProviderDispatchStarted {
                    call_id,
                    payload_hash,
                }) => {
                    let Some(record) = recorded_model_calls.get_mut(call_id) else {
                        return Err(ProtocolViolation::Invariant {
                            code: "event_log_model_call_lifecycle_invalid",
                            detail: format!("model call `{call_id}` dispatched before admission"),
                        });
                    };
                    if record.state != ModelCallState::Reserved
                        || record.admission.payload_hash != *payload_hash
                    {
                        return Err(ProtocolViolation::Invariant {
                            code: "event_log_model_call_lifecycle_invalid",
                            detail: format!(
                                "model call `{call_id}` dispatch did not match reservation"
                            ),
                        });
                    }
                    record.state = ModelCallState::Dispatched;
                }
                DomainEvent::Budget(BudgetEvent::ModelCallReconciled { call_id, result }) => {
                    let Some(record) = recorded_model_calls.get_mut(call_id) else {
                        return Err(ProtocolViolation::Invariant {
                            code: "event_log_model_call_lifecycle_invalid",
                            detail: format!("model call `{call_id}` reconciled before admission"),
                        });
                    };
                    record.state = match result {
                        ModelCallReconciliation::Consumed {
                            actual_cost_micros,
                            duration_ms,
                        } if record.state == ModelCallState::Dispatched => {
                            ModelCallState::ReconciledConsumed {
                                actual_cost_micros: *actual_cost_micros,
                                duration_ms: *duration_ms,
                            }
                        }
                        ModelCallReconciliation::ReleasedUncontacted
                            if record.state.owns_reservation() =>
                        {
                            ModelCallState::ReconciledReleased
                        }
                        _ => {
                            return Err(ProtocolViolation::Invariant {
                                code: "event_log_model_call_lifecycle_invalid",
                                detail: format!(
                                    "model call `{call_id}` has invalid reconciliation order"
                                ),
                            });
                        }
                    };
                }
                _ => {}
            }
            recorded_event_ids.insert(stored.envelope.event_id.clone());
            derived_repository_revision = repository_revision_after_event(
                &stored.envelope.payload,
                &derived_repository_revision,
            )?;
        }
        if derived_repository_revision != self.repository_revision {
            return Err(ProtocolViolation::Invariant {
                code: "repository_revision_event_chain_mismatch",
                detail: format!(
                    "derived={} aggregate={}",
                    derived_repository_revision, self.repository_revision
                ),
            });
        }
        if recorded_proofs != self.proofs {
            return Err(ProtocolViolation::Invariant {
                code: "proof_ledger_does_not_match_event_log",
                detail: "proof ledger diverged from committed proof events".into(),
            });
        }
        if recorded_model_calls != self.budgets.model_calls {
            return Err(ProtocolViolation::Invariant {
                code: "model_call_ledger_does_not_match_event_log",
                detail: "model call ledger diverged from committed budget events".into(),
            });
        }
        Ok(())
    }

    pub(super) fn validate_cached_position(&self) -> Result<(), ProtocolViolation> {
        let mut derived = ProtocolPosition::Profiling(ProfileStep::InspectingMetadata);
        let mut latest_transition_proof = None;
        for stored in &self.event_log {
            match &stored.envelope.payload {
                DomainEvent::Lifecycle(LifecycleEvent::PositionAdvanced { from, to, proof_id }) => {
                    if derived.stage() != *from {
                        return Err(ProtocolViolation::Invariant {
                            code: "event_log_transition_source_mismatch",
                            detail: format!("derived={:?} event_from={from:?}", derived.stage()),
                        });
                    }
                    derived = ProtocolPosition::initial(*to);
                    latest_transition_proof = Some(proof_id.clone());
                }
                DomainEvent::Terminal(TerminalEvent::CanonicalResultRecorded { .. }) => {
                    derived = ProtocolPosition::Terminal;
                }
                _ => {}
            }
        }
        if derived.stage() == ProtocolStage::Discovery
            && let Some(discovery) = &self.discovery
        {
            derived = ProtocolPosition::Discovery(match discovery.substate() {
                DiscoverySubstate::NeedCandidates => DiscoveryStep::NeedCandidates,
                DiscoverySubstate::NeedGroundedReads => DiscoveryStep::NeedGroundedReads,
                DiscoverySubstate::NeedRelations => DiscoveryStep::NeedRelations,
                DiscoverySubstate::ReadyToSynthesize => DiscoveryStep::ReadyToSynthesize,
            });
        }
        if derived.stage() == ProtocolStage::Planning
            && let Some(planning) = &self.planning
        {
            derived = if self.current_planning_action.is_some() {
                ProtocolPosition::Planning(PlanningStep::AwaitingPlan)
            } else if planning.candidate_records.last().is_some_and(|record| {
                matches!(record.validation, PlanValidationResult::Rejected { .. })
            }) {
                ProtocolPosition::Planning(PlanningStep::EvidenceGap)
            } else {
                ProtocolPosition::Planning(PlanningStep::ReadyToSynthesize)
            };
        }
        if derived.stage() == ProtocolStage::Implementation {
            derived = ProtocolPosition::Implementation(self.authoritative_implementation_step());
        }
        if derived.stage() == ProtocolStage::Validation {
            derived = ProtocolPosition::Validation(self.authoritative_validation_step());
        }
        if derived.stage() == ProtocolStage::Repair {
            derived = ProtocolPosition::Repair(self.authoritative_repair_step());
        }
        if derived.stage() == ProtocolStage::Review {
            let step = self
                .review
                .as_ref()
                .map_or(ReviewStep::DiffReview, |review| {
                    if review.completion.is_none() {
                        if review.diff_review.is_some() {
                            ReviewStep::CompletionEvaluation
                        } else {
                            ReviewStep::DiffReview
                        }
                    } else {
                        ReviewStep::PublicationEligibility
                    }
                });
            derived = ProtocolPosition::Review(step);
        }
        if derived.stage() == ProtocolStage::Publication {
            let step = self
                .publication
                .as_ref()
                .map_or(PublicationStep::Commit, authoritative_publication_step);
            derived = ProtocolPosition::Publication(step);
        }
        if self.position != derived || self.latest_transition_proof != latest_transition_proof {
            return Err(ProtocolViolation::Invariant {
                code: "cached_protocol_position_mismatch",
                detail: format!("cached={:?} derived={derived:?}", self.position),
            });
        }
        Ok(())
    }
}
