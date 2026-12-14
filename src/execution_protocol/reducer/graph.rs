use super::*;

impl ExecutionState {
    pub(super) fn plan_graph_mission_capacity(&self) -> PlanMissionCapacity {
        let mut consumed_model_calls = 0_u32;
        let mut consumed_cost_micros = 0_u64;
        let mut consumed_duration_ms = 0_u64;
        for node in self
            .nodes
            .values()
            .filter(|node| matches!(node.kind, NodeKind::Discovery | NodeKind::Planning))
        {
            consumed_model_calls =
                consumed_model_calls.saturating_add(node.usage.model_calls_consumed);
            consumed_cost_micros =
                consumed_cost_micros.saturating_add(node.usage.cost_micros_consumed);
            consumed_duration_ms =
                consumed_duration_ms.saturating_add(node.usage.duration_ms_consumed);
        }
        PlanMissionCapacity {
            remaining_model_calls: self
                .mission_budget
                .max_model_calls
                .saturating_sub(consumed_model_calls),
            remaining_cost_micros: self
                .mission_budget
                .max_cost_micros
                .saturating_sub(consumed_cost_micros),
            remaining_duration_ms: self
                .mission_budget
                .max_duration_ms
                .saturating_sub(consumed_duration_ms),
        }
    }

    pub(super) fn record_plan_candidate(
        &mut self,
        action_id: &ActionId,
        call_id: &ModelCallId,
        candidate: PlanCandidate,
    ) -> Result<(), ProtocolViolation> {
        let prepared = self.require_consumed_planning_action(action_id, Some(call_id))?;
        if &prepared.admission.call_id != call_id {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_candidate_call_binding_mismatch",
            });
        }
        candidate.validate_output_allowance(prepared.envelope.output_token_allowance)?;
        let profile =
            self.repository_profile
                .as_ref()
                .ok_or(ProtocolViolation::PlanningContract {
                    code: "planning_repository_profile_missing",
                })?;
        let discovery = self
            .discovery
            .as_ref()
            .ok_or(ProtocolViolation::PlanningContract {
                code: "planning_discovery_state_missing",
            })?;
        let planning = self
            .planning
            .as_ref()
            .ok_or(ProtocolViolation::PlanningContract {
                code: "planning_state_missing",
            })?;
        candidate.validate_identity()?;
        if candidate.revision_index != planning.next_revision_index()
            || candidate.repository_revision != planning.repository_revision
            || candidate.discovery_impact_map_id != planning.discovery_impact_map_id
        {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_candidate_binding_mismatch",
            });
        }
        let mission_capacity = self.plan_graph_mission_capacity();
        let validation = validate_plan_candidate(
            &candidate,
            profile,
            discovery,
            &self.plan_graph_budget,
            mission_capacity,
        );
        let planning = self.planning.as_mut().expect("typed planning was checked");
        planning.candidate_records.push(PlanCandidateRecord {
            candidate,
            mission_capacity,
            validation: validation.clone(),
        });
        match validation {
            PlanValidationResult::Accepted { plan } => planning.accepted_plan = Some(plan),
            PlanValidationResult::AcceptedNoOp { no_op } => planning.accepted_no_op = Some(no_op),
            PlanValidationResult::Rejected { .. } => {}
        }
        self.current_planning_action = None;
        planning.validate(profile, discovery, &self.plan_graph_budget)?;
        Ok(())
    }

    pub(super) fn single_required_node_id(
        &self,
        kind: NodeKind,
    ) -> Result<NodeId, ProtocolViolation> {
        let nodes = self.required_nodes(kind);
        let [node] = nodes.as_slice() else {
            return Err(ProtocolViolation::Invariant {
                code: "phase7_required_node_cardinality_invalid",
                detail: format!("expected exactly one required {kind:?} node"),
            });
        };
        Ok(node.id.clone())
    }

    pub(super) fn apply_graph_event(
        &mut self,
        event: &GraphEvent,
    ) -> Result<(), ProtocolViolation> {
        let continuing_node_id = match event {
            GraphEvent::NodeWaiting { node_id, .. }
            | GraphEvent::NodeResumed { node_id, .. }
            | GraphEvent::NodeSucceeded { node_id, .. } => Some(node_id),
            _ => None,
        };
        if continuing_node_id.is_some_and(|node_id| {
            self.nodes
                .get(node_id)
                .is_some_and(|node| node.kind == NodeKind::Implementation)
                && self.mutation.current_target(node_id).is_some_and(|target| {
                    target.convergence.is_some() || target.readiness_convergence.is_some()
                })
        }) {
            return Err(ProtocolViolation::MutationContract {
                code: "implementation_progress_after_mutation_convergence",
            });
        }
        match event {
            GraphEvent::NodesAdded {
                plan_proof_id,
                nodes,
            } => self.add_plan_nodes(plan_proof_id, nodes),
            GraphEvent::ValidationRepairNodeAdded {
                eligibility_proof_id,
                node,
            } => self.add_validation_repair_node(eligibility_proof_id, node),
            GraphEvent::NodeStarted { node_id, attempt } => self.start_node(node_id, *attempt),
            GraphEvent::NodeWaiting { node_id, effect_id } => self.wait_node(node_id, effect_id),
            GraphEvent::NodeResumed { node_id, effect_id } => self.resume_node(node_id, effect_id),
            GraphEvent::NodeSucceeded { node_id, proof_id } => self.succeed_node(node_id, proof_id),
            GraphEvent::NodeFailed {
                node_id,
                failure_revision_id,
                terminal,
            } => self.fail_node(node_id, failure_revision_id, *terminal),
        }?;
        self.refresh_implementation_step();
        self.refresh_validation_step();
        Ok(())
    }

    pub(super) fn require_one_active_node_matching(
        &self,
        proof: &ProofRecord,
        accepts: impl FnOnce(NodeKind) -> bool,
    ) -> Result<(), ProtocolViolation> {
        let [node_id] = proof.node_ids.as_slice() else {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "exactly_one_node_required",
            });
        };
        let node = self
            .nodes
            .get(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        if !accepts(node.kind) || !matches!(&node.state, NodeState::Active { .. }) {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "active_node_kind_mismatch",
            });
        }
        Ok(())
    }

    pub(super) fn add_plan_nodes(
        &mut self,
        plan_proof_id: &ProofId,
        nodes: &[NodeSpec],
    ) -> Result<(), ProtocolViolation> {
        if self.stage() != ProtocolStage::Planning {
            return Err(ProtocolViolation::IllegalTransition {
                from: self.stage(),
                to: ProtocolStage::Implementation,
            });
        }
        if self.proof_kind(plan_proof_id) != Some(ProofKind::PlanAccepted) {
            return Err(ProtocolViolation::MissingTransitionProof {
                required: ProofKind::PlanAccepted,
            });
        }
        if let Some(planning) = &self.planning {
            let plan =
                planning
                    .accepted_plan
                    .as_ref()
                    .ok_or(ProtocolViolation::PlanningContract {
                        code: "plan_graph_without_accepted_plan",
                    })?;
            let expected_proof = self.planning_acceptance_proof(plan);
            if plan_proof_id != &expected_proof.id
                || self.proofs.get(plan_proof_id) != Some(&expected_proof)
                || nodes != self.materialized_planning_nodes(plan)?
            {
                return Err(ProtocolViolation::PlanningContract {
                    code: "plan_graph_not_accepted_plan_projection",
                });
            }
        }
        if self.event_log.iter().any(|stored| {
            matches!(
                stored.envelope.payload,
                DomainEvent::Graph(GraphEvent::NodesAdded { .. })
            )
        }) {
            return Err(ProtocolViolation::InvalidGraph {
                code: "plan_graph_already_materialized",
                node_id: None,
            });
        }
        if nodes.is_empty() {
            return Err(ProtocolViolation::InvalidGraph {
                code: "accepted_mutation_plan_has_no_nodes",
                node_id: None,
            });
        }
        let incoming_ids = nodes
            .iter()
            .map(|node| node.id.clone())
            .collect::<BTreeSet<_>>();
        if incoming_ids.len() != nodes.len() {
            return Err(ProtocolViolation::InvalidGraph {
                code: "duplicate_incoming_node_id",
                node_id: None,
            });
        }
        for node in nodes {
            if self.nodes.contains_key(&node.id) {
                return Err(ProtocolViolation::DuplicateNode {
                    node_id: node.id.clone(),
                });
            }
            if matches!(
                node.kind,
                NodeKind::Discovery | NodeKind::Planning | NodeKind::ValidationRepair
            ) {
                return Err(ProtocolViolation::InvalidGraph {
                    code: "plan_contains_illegal_node_kind",
                    node_id: Some(node.id.clone()),
                });
            }
            self.validate_node_budget(node)?;
            for dependency in &node.dependencies {
                if !self.nodes.contains_key(dependency) && !incoming_ids.contains(dependency) {
                    return Err(ProtocolViolation::InvalidGraph {
                        code: "unknown_dependency",
                        node_id: Some(node.id.clone()),
                    });
                }
                if dependency == &node.id {
                    return Err(ProtocolViolation::InvalidGraph {
                        code: "self_dependency",
                        node_id: Some(node.id.clone()),
                    });
                }
            }
        }
        for spec in nodes.iter().cloned() {
            self.node_order.push(spec.id.clone());
            self.nodes
                .insert(spec.id.clone(), ExecutionNode::from(spec));
        }
        self.validate_graph_acyclic()?;
        self.validate_plan_topology()?;
        Ok(())
    }

    pub(super) fn start_node(
        &mut self,
        node_id: &NodeId,
        attempt: u32,
    ) -> Result<(), ProtocolViolation> {
        if let Some(active) = self.active_node() {
            return Err(ProtocolViolation::ActiveOwnerConflict {
                active_node_id: active.id.clone(),
                requested_node_id: node_id.clone(),
            });
        }
        let node = self
            .nodes
            .get(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        if node.kind == NodeKind::Discovery && self.repository_profile.is_some() {
            let discovery =
                self.discovery
                    .as_ref()
                    .ok_or(ProtocolViolation::DiscoveryContract {
                        code: "discovery_start_without_goal",
                    })?;
            if discovery.node_id != node.id
                || self
                    .repository_profile
                    .as_ref()
                    .is_none_or(|profile| profile.profile_id != discovery.repository_profile_id)
            {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "discovery_start_profile_binding_mismatch",
                });
            }
        }
        if node.kind == NodeKind::Planning
            && self.repository_profile.is_some()
            && self
                .planning
                .as_ref()
                .is_none_or(|planning| planning.node_id != node.id)
        {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_start_without_authoritative_state",
            });
        }
        if node.kind == NodeKind::Validation
            && self.validation.as_ref().is_some_and(|validation| {
                validation
                    .next_gate()
                    .is_none_or(|gate| gate.node_id != node.id)
            })
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_node_is_not_canonical_next_gate",
            });
        }
        if node.kind == NodeKind::ValidationRepair
            && self.validation.as_ref().is_some_and(|validation| {
                validation
                    .active_failure
                    .as_ref()
                    .and_then(|failure_id| validation.selections.get(failure_id))
                    .is_none_or(|selection| selection.repair_node.id != node.id)
            })
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_node_is_not_authoritative_selection",
            });
        }
        if node.kind.stage() != self.stage() {
            return Err(ProtocolViolation::WrongPosition {
                node_id: node_id.clone(),
                position: self.stage(),
            });
        }
        if node.state != NodeState::Ready || attempt != node.attempts_started.saturating_add(1) {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node_id.clone(),
                code: "node_started",
            });
        }
        self.ensure_dependencies_satisfied(node_id)?;
        let node = self.nodes.get_mut(node_id).expect("node was checked");
        node.attempts_started = attempt;
        node.state = NodeState::Active { attempt };
        Ok(())
    }

    pub(super) fn wait_node(
        &mut self,
        node_id: &NodeId,
        effect_id: &EffectId,
    ) -> Result<(), ProtocolViolation> {
        if (self.review.is_some() || self.publication.is_some())
            && self.nodes.get(node_id).is_some_and(|node| {
                matches!(
                    node.kind,
                    NodeKind::Review | NodeKind::CompletionEvaluation | NodeKind::Publication
                )
            })
        {
            return Err(ProtocolViolation::ReviewContract {
                code: "phase7_graph_wait_unavailable",
            });
        }
        if self.validation.is_some()
            && self
                .nodes
                .get(node_id)
                .is_some_and(|node| node.kind == NodeKind::ValidationRepair)
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_execution_effect_unavailable",
            });
        }
        if self.has_open_model_call_for_node(node_id) {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node_id.clone(),
                code: "node_waiting_with_open_model_call",
            });
        }
        let node = self
            .nodes
            .get_mut(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        let NodeState::Active { attempt } = node.state else {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node_id.clone(),
                code: "node_waiting",
            });
        };
        node.state = NodeState::Waiting {
            attempt,
            effect_id: effect_id.clone(),
        };
        Ok(())
    }

    pub(super) fn resume_node(
        &mut self,
        node_id: &NodeId,
        effect_id: &EffectId,
    ) -> Result<(), ProtocolViolation> {
        if (self.review.is_some() || self.publication.is_some())
            && self.nodes.get(node_id).is_some_and(|node| {
                matches!(
                    node.kind,
                    NodeKind::Review | NodeKind::CompletionEvaluation | NodeKind::Publication
                )
            })
        {
            return Err(ProtocolViolation::ReviewContract {
                code: "phase7_graph_resume_unavailable",
            });
        }
        if self.validation.is_some()
            && self
                .nodes
                .get(node_id)
                .is_some_and(|node| node.kind == NodeKind::ValidationRepair)
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_execution_effect_unavailable",
            });
        }
        let node = self
            .nodes
            .get_mut(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        let NodeState::Waiting {
            attempt,
            effect_id: active_effect_id,
        } = &node.state
        else {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node_id.clone(),
                code: "node_resumed",
            });
        };
        if active_effect_id != effect_id {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node_id.clone(),
                code: "effect_identity_mismatch",
            });
        }
        node.state = NodeState::Active { attempt: *attempt };
        Ok(())
    }

    pub(super) fn succeed_node(
        &mut self,
        node_id: &NodeId,
        proof_id: &ProofId,
    ) -> Result<(), ProtocolViolation> {
        if self.has_open_model_call_for_node(node_id) {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node_id.clone(),
                code: "node_succeeded_with_open_model_call",
            });
        }
        let proof = self
            .proofs
            .get(proof_id)
            .ok_or_else(|| ProtocolViolation::UnknownProof {
                proof_id: proof_id.clone(),
            })?;
        let node = self
            .nodes
            .get(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        if node.kind == NodeKind::Discovery && self.repository_profile.is_some() {
            let discovery =
                self.discovery
                    .as_ref()
                    .ok_or(ProtocolViolation::DiscoveryContract {
                        code: "discovery_state_missing",
                    })?;
            let impact_map_id = discovery.impact_map.as_ref().map(|map| &map.evidence_id);
            if self.current_discovery_action.is_some()
                || !matches!(
                    (&discovery.convergence, impact_map_id),
                    (
                        Some(DiscoveryConvergence::ImpactMapAccepted { evidence_id }),
                        Some(actual_id)
                    ) if evidence_id == actual_id
                )
            {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "discovery_success_without_accepted_impact_map",
                });
            }
        }
        if node.kind == NodeKind::Planning
            && let Some(planning) = &self.planning
        {
            let accepted_plan_graph_exists = planning.accepted_plan.as_ref().is_some_and(|plan| {
                self.event_log.iter().any(|stored| {
                    matches!(
                        &stored.envelope.payload,
                        DomainEvent::Graph(GraphEvent::NodesAdded { plan_proof_id, nodes })
                            if plan_proof_id == proof_id
                                && self.materialized_planning_nodes(plan).ok().as_ref() == Some(nodes)
                    )
                })
            });
            let accepted_no_op = planning.accepted_no_op.is_some()
                && !self
                    .nodes
                    .values()
                    .any(|candidate| is_planned_node(candidate.kind));
            if self.current_planning_action.is_some()
                || planning.convergence.is_some()
                || !(accepted_plan_graph_exists || accepted_no_op)
            {
                return Err(ProtocolViolation::PlanningContract {
                    code: "planning_success_without_accepted_projection",
                });
            }
        }
        if node.kind == NodeKind::Validation && self.validation.is_some() {
            let expected = self.validation_pass_proof(node_id).map_err(|_| {
                ProtocolViolation::InvalidProof {
                    proof_id: proof_id.clone(),
                    code: "validation_node_success_proof_not_current",
                }
            })?;
            if proof_id != &expected.id || proof != &expected {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof_id.clone(),
                    code: "validation_node_success_proof_not_current",
                });
            }
        }
        if node.kind == NodeKind::Review && self.review.is_some() {
            let expected = self.review_completion_proof()?;
            if proof_id != &expected.id || proof != &expected {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof_id.clone(),
                    code: "review_node_success_proof_not_current",
                });
            }
        }
        if node.kind == NodeKind::CompletionEvaluation && self.review.is_some() {
            let expected = self.completion_evaluation_proof()?;
            if proof_id != &expected.id || proof != &expected {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof_id.clone(),
                    code: "completion_node_success_proof_not_current",
                });
            }
        }
        if node.kind == NodeKind::Publication && self.publication.is_some() {
            let expected = self.publication_completion_proof()?;
            if proof_id != &expected.id || proof != &expected {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof_id.clone(),
                    code: "publication_node_success_proof_not_current",
                });
            }
        }
        if !matches!(&node.state, NodeState::Active { .. }) || !proof.node_ids.contains(node_id) {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node_id.clone(),
                code: "node_succeeded",
            });
        }
        if !proof_satisfies_node(node.kind, proof.kind) {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof_id.clone(),
                code: "proof_kind_does_not_satisfy_node",
            });
        }
        self.nodes.get_mut(node_id).expect("node was checked").state = NodeState::Succeeded {
            proof_id: proof_id.clone(),
        };
        self.refresh_ready_nodes();
        Ok(())
    }

    pub(super) fn fail_node(
        &mut self,
        node_id: &NodeId,
        failure_revision_id: &FailureRevisionId,
        terminal: bool,
    ) -> Result<(), ProtocolViolation> {
        if self.has_open_model_call_for_node(node_id) {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node_id.clone(),
                code: "node_failed_with_open_model_call",
            });
        }
        if self.repository_profile.is_some()
            && self
                .nodes
                .get(node_id)
                .is_some_and(|node| node.kind == NodeKind::Discovery)
            && (!terminal
                || self.current_discovery_action.is_some()
                || !self.discovery.as_ref().is_some_and(|discovery| {
                    matches!(
                        discovery.convergence,
                        Some(
                            DiscoveryConvergence::InsufficientEvidence { .. }
                                | DiscoveryConvergence::BudgetBlocked { .. }
                        )
                    )
                }))
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_failure_without_blocking_convergence",
            });
        }
        if self.planning.is_some()
            && self
                .nodes
                .get(node_id)
                .is_some_and(|node| node.kind == NodeKind::Planning)
            && (!terminal
                || self.current_planning_action.is_some()
                || self
                    .planning
                    .as_ref()
                    .is_none_or(|planning| planning.convergence.is_none()))
        {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_failure_without_blocking_convergence",
            });
        }
        if self
            .nodes
            .get(node_id)
            .is_some_and(|node| node.kind == NodeKind::Implementation)
        {
            let expected = self
                .mutation_terminal_failure_revision(node_id)
                .map_err(|_| ProtocolViolation::MutationContract {
                    code: "implementation_failure_without_exact_mutation_convergence",
                })?;
            if !terminal || expected != failure_revision_id {
                return Err(ProtocolViolation::MutationContract {
                    code: "implementation_failure_without_exact_mutation_convergence",
                });
            }
        }
        if self.validation.is_some()
            && self
                .nodes
                .get(node_id)
                .is_some_and(|node| node.kind == NodeKind::ValidationRepair)
        {
            let expected = self
                .mutation_terminal_failure_revision(node_id)
                .map_err(|_| ProtocolViolation::ValidationContract {
                    code: "repair_failure_without_exact_mutation_convergence",
                })?;
            if !terminal || expected != failure_revision_id {
                return Err(ProtocolViolation::ValidationContract {
                    code: "repair_failure_without_exact_mutation_convergence",
                });
            }
        }
        if self
            .nodes
            .get(node_id)
            .is_some_and(|node| node.kind == NodeKind::Validation)
            && let Some(validation) = &self.validation
        {
            let authorized = if terminal {
                validation.convergence.as_ref().is_some_and(|convergence| {
                    &convergence.failure_revision_id == failure_revision_id
                })
            } else {
                validation.current_failure().is_some_and(|failure| {
                    &failure.node_id == node_id
                        && &failure.failure_revision_id == failure_revision_id
                })
            };
            if !authorized {
                return Err(ProtocolViolation::ValidationContract {
                    code: "validation_failure_without_exact_convergence",
                });
            }
        }
        if self.review.is_some()
            && self.nodes.get(node_id).is_some_and(|node| {
                matches!(node.kind, NodeKind::Review | NodeKind::CompletionEvaluation)
            })
        {
            let convergence = self
                .review
                .as_ref()
                .and_then(|review| review.convergence.as_ref())
                .ok_or(ProtocolViolation::ReviewContract {
                    code: "review_failure_without_exact_convergence",
                })?;
            let expected = review_convergence_failure_revision(convergence);
            if !terminal || failure_revision_id != &expected {
                return Err(ProtocolViolation::ReviewContract {
                    code: "review_failure_without_exact_convergence",
                });
            }
        }
        if self.publication.is_some()
            && self
                .nodes
                .get(node_id)
                .is_some_and(|node| node.kind == NodeKind::Publication)
        {
            let convergence = self
                .publication
                .as_ref()
                .and_then(|publication| publication.convergence.as_ref())
                .ok_or(ProtocolViolation::PublicationContract {
                    code: "publication_failure_without_exact_convergence",
                })?;
            let expected = publication_convergence_failure_revision(convergence);
            if !terminal || failure_revision_id != &expected {
                return Err(ProtocolViolation::PublicationContract {
                    code: "publication_failure_without_exact_convergence",
                });
            }
        }
        let node = self
            .nodes
            .get_mut(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        if !matches!(node.state, NodeState::Active { .. }) {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node_id.clone(),
                code: "node_failed",
            });
        }
        node.state = if terminal {
            NodeState::FailedTerminal {
                failure_revision_id: failure_revision_id.clone(),
            }
        } else {
            NodeState::FailedRecoverable {
                failure_revision_id: failure_revision_id.clone(),
            }
        };
        Ok(())
    }

    pub(super) fn ensure_dependencies_satisfied(
        &self,
        node_id: &NodeId,
    ) -> Result<(), ProtocolViolation> {
        let node = self
            .nodes
            .get(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        for dependency_id in &node.dependencies {
            let dependency =
                self.nodes
                    .get(dependency_id)
                    .ok_or_else(|| ProtocolViolation::InvalidGraph {
                        code: "unknown_dependency",
                        node_id: Some(node_id.clone()),
                    })?;
            if !dependency.state.satisfies_dependency() {
                return Err(ProtocolViolation::UnsatisfiedDependency {
                    node_id: node_id.clone(),
                    dependency_id: dependency_id.clone(),
                });
            }
        }
        Ok(())
    }

    pub(super) fn refresh_ready_nodes(&mut self) {
        let stage = self.stage();
        let ready = self
            .node_order
            .iter()
            .filter_map(|node_id| self.nodes.get(node_id))
            .filter(|node| {
                node.kind.stage() == stage
                    && (matches!(&node.state, NodeState::Pending)
                        || (node.kind == NodeKind::Validation
                            && matches!(&node.state, NodeState::FailedRecoverable { .. })))
                    && node.dependencies.iter().all(|dependency_id| {
                        self.nodes
                            .get(dependency_id)
                            .is_some_and(|dependency| dependency.state.satisfies_dependency())
                    })
            })
            .map(|node| node.id.clone())
            .collect::<Vec<_>>();
        for node_id in ready {
            if let Some(node) = self.nodes.get_mut(&node_id) {
                node.state = NodeState::Ready;
            }
        }
    }

    pub(super) fn validate_graph(&self) -> Result<(), ProtocolViolation> {
        if self.nodes.iter().any(|(node_id, node)| node_id != &node.id) {
            return Err(ProtocolViolation::InvalidGraph {
                code: "node_map_key_identity_mismatch",
                node_id: None,
            });
        }
        let ordered_ids = self.node_order.iter().cloned().collect::<BTreeSet<_>>();
        let mapped_ids = self.nodes.keys().cloned().collect::<BTreeSet<_>>();
        if ordered_ids.len() != self.node_order.len() || ordered_ids != mapped_ids {
            return Err(ProtocolViolation::InvalidGraph {
                code: "stable_order_node_map_mismatch",
                node_id: None,
            });
        }
        self.validate_graph_acyclic()?;
        let planned_nodes_present = self.nodes.values().any(|node| is_planned_node(node.kind));
        let materialization_events = self
            .event_log
            .iter()
            .filter(|stored| {
                matches!(
                    stored.envelope.payload,
                    DomainEvent::Graph(GraphEvent::NodesAdded { .. })
                )
            })
            .count();
        if materialization_events != usize::from(planned_nodes_present) {
            return Err(ProtocolViolation::InvalidGraph {
                code: "plan_graph_materialization_event_mismatch",
                node_id: None,
            });
        }
        if planned_nodes_present {
            self.validate_plan_topology()?;
            if let Some(planning) = &self.planning {
                let plan =
                    planning
                        .accepted_plan
                        .as_ref()
                        .ok_or(ProtocolViolation::PlanningContract {
                            code: "materialized_graph_has_no_accepted_plan",
                        })?;
                let expected_nodes = self.materialized_planning_nodes(plan)?;
                let expected_proof = self.planning_acceptance_proof(plan);
                let exact_event =
                    self.event_log
                        .iter()
                        .find_map(|stored| match &stored.envelope.payload {
                            DomainEvent::Graph(GraphEvent::NodesAdded {
                                plan_proof_id,
                                nodes,
                            }) => Some((plan_proof_id, nodes)),
                            _ => None,
                        });
                if exact_event != Some((&expected_proof.id, &expected_nodes)) {
                    return Err(ProtocolViolation::PlanningContract {
                        code: "materialized_graph_projection_mismatch",
                    });
                }
            }
        }
        let owners = self
            .nodes
            .values()
            .filter(|node| node.state.owns_execution())
            .collect::<Vec<_>>();
        if owners.len() > 1 {
            return Err(ProtocolViolation::Invariant {
                code: "multiple_active_owners",
                detail: owners
                    .iter()
                    .map(|node| node.id.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            });
        }
        if let Some(owner) = owners.first()
            && owner.kind.stage() != self.stage()
        {
            return Err(ProtocolViolation::WrongPosition {
                node_id: owner.id.clone(),
                position: self.stage(),
            });
        }
        for node in self.nodes.values() {
            if node.kind.requires_model()
                && (node.budget.max_model_calls == 0
                    || node.budget.max_input_tokens_per_call == 0
                    || node.budget.max_output_tokens_per_call == 0)
            {
                return Err(ProtocolViolation::InvalidGraph {
                    code: "model_node_has_no_viable_budget",
                    node_id: Some(node.id.clone()),
                });
            }
            let dependencies_satisfied = node.dependencies.iter().all(|dependency_id| {
                self.nodes
                    .get(dependency_id)
                    .is_some_and(|dependency| dependency.state.satisfies_dependency())
            });
            let ready_eligible = node.kind.stage() == self.stage() && dependencies_satisfied;
            match &node.state {
                NodeState::Pending if ready_eligible => {
                    return Err(ProtocolViolation::InvalidNodeState {
                        node_id: node.id.clone(),
                        code: "eligible_node_is_not_ready",
                    });
                }
                NodeState::Ready if !ready_eligible && self.terminal.is_none() => {
                    return Err(ProtocolViolation::InvalidNodeState {
                        node_id: node.id.clone(),
                        code: "ready_node_is_not_eligible",
                    });
                }
                NodeState::FailedRecoverable { .. }
                    if ready_eligible
                        && node.kind == NodeKind::Validation
                        && self
                            .validation
                            .as_ref()
                            .is_some_and(|validation| validation.pending_rerun.is_some())
                        && self
                            .latest_transition_proof
                            .as_ref()
                            .is_some_and(|proof_id| {
                                self.proof_kind(proof_id)
                                    == Some(ProofKind::ValidationRerunScheduled)
                            }) =>
                {
                    return Err(ProtocolViolation::InvalidNodeState {
                        node_id: node.id.clone(),
                        code: "scheduled_validation_rerun_is_not_ready",
                    });
                }
                _ => {}
            }
            for dependency_id in &node.dependencies {
                if !self.nodes.contains_key(dependency_id) {
                    return Err(ProtocolViolation::InvalidGraph {
                        code: "unknown_dependency",
                        node_id: Some(node.id.clone()),
                    });
                }
            }
            if matches!(
                node.state,
                NodeState::Ready | NodeState::Active { .. } | NodeState::Waiting { .. }
            ) {
                self.ensure_dependencies_satisfied(&node.id)?;
            }
            if let NodeState::Succeeded { proof_id } | NodeState::Skipped { proof_id } = &node.state
            {
                let proof =
                    self.proofs
                        .get(proof_id)
                        .ok_or_else(|| ProtocolViolation::UnknownProof {
                            proof_id: proof_id.clone(),
                        })?;
                if !proof.node_ids.contains(&node.id)
                    || !proof_satisfies_node(node.kind, proof.kind)
                {
                    return Err(ProtocolViolation::InvalidProof {
                        proof_id: proof_id.clone(),
                        code: "node_success_proof_mismatch",
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn validate_plan_topology(&self) -> Result<(), ProtocolViolation> {
        for kind in [
            NodeKind::Implementation,
            NodeKind::Validation,
            NodeKind::Review,
            NodeKind::CompletionEvaluation,
            NodeKind::Publication,
        ] {
            if self.required_nodes(kind).is_empty() {
                return Err(ProtocolViolation::InvalidGraph {
                    code: "required_plan_stage_missing",
                    node_id: None,
                });
            }
        }

        let stable_indexes = self
            .node_order
            .iter()
            .enumerate()
            .map(|(index, node_id)| (node_id.clone(), index))
            .collect::<BTreeMap<_, _>>();
        for node in self.nodes.values() {
            let unique_dependencies = node.dependencies.iter().collect::<BTreeSet<_>>();
            if unique_dependencies.len() != node.dependencies.len() {
                return Err(ProtocolViolation::InvalidGraph {
                    code: "duplicate_dependency",
                    node_id: Some(node.id.clone()),
                });
            }
            let node_rank = protocol_node_order(node.kind);
            let node_index = stable_indexes
                .get(&node.id)
                .copied()
                .expect("stable order was validated before topology");
            for dependency_id in &node.dependencies {
                let dependency = self.nodes.get(dependency_id).ok_or_else(|| {
                    ProtocolViolation::InvalidGraph {
                        code: "unknown_dependency",
                        node_id: Some(node.id.clone()),
                    }
                })?;
                let dependency_rank = protocol_node_order(dependency.kind);
                let dependency_index = stable_indexes
                    .get(dependency_id)
                    .copied()
                    .expect("stable order was validated before topology");
                if dependency_rank > node_rank
                    || (dependency_rank == node_rank && dependency_index >= node_index)
                {
                    return Err(ProtocolViolation::InvalidGraph {
                        code: "dependency_is_not_stage_monotonic",
                        node_id: Some(node.id.clone()),
                    });
                }
            }
        }

        let required_reviews = self
            .required_nodes(NodeKind::Review)
            .into_iter()
            .map(|node| node.id.clone())
            .collect::<Vec<_>>();
        for completion in self.required_nodes(NodeKind::CompletionEvaluation) {
            if required_reviews
                .iter()
                .any(|review_id| !self.has_dependency_path(&completion.id, review_id))
            {
                return Err(ProtocolViolation::InvalidGraph {
                    code: "completion_does_not_depend_on_required_review",
                    node_id: Some(completion.id.clone()),
                });
            }
        }

        let required_completions = self
            .required_nodes(NodeKind::CompletionEvaluation)
            .into_iter()
            .map(|node| node.id.clone())
            .collect::<Vec<_>>();
        for publication in self.required_nodes(NodeKind::Publication) {
            if required_completions
                .iter()
                .any(|completion_id| !self.has_dependency_path(&publication.id, completion_id))
            {
                return Err(ProtocolViolation::InvalidGraph {
                    code: "publication_does_not_depend_on_completion",
                    node_id: Some(publication.id.clone()),
                });
            }
        }
        Ok(())
    }

    pub(super) fn has_dependency_path(&self, node_id: &NodeId, ancestor_id: &NodeId) -> bool {
        let mut pending = self
            .nodes
            .get(node_id)
            .map_or_else(Vec::new, |node| node.dependencies.clone());
        let mut visited = BTreeSet::new();
        while let Some(candidate) = pending.pop() {
            if &candidate == ancestor_id {
                return true;
            }
            if visited.insert(candidate.clone())
                && let Some(node) = self.nodes.get(&candidate)
            {
                pending.extend(node.dependencies.iter().cloned());
            }
        }
        false
    }

    pub(super) fn validate_graph_acyclic(&self) -> Result<(), ProtocolViolation> {
        let mut indegree = self
            .nodes
            .keys()
            .map(|node_id| (node_id.clone(), 0_usize))
            .collect::<BTreeMap<_, _>>();
        let mut dependents = BTreeMap::<NodeId, Vec<NodeId>>::new();
        for node in self.nodes.values() {
            for dependency in &node.dependencies {
                if dependency == &node.id {
                    return Err(ProtocolViolation::InvalidGraph {
                        code: "self_dependency",
                        node_id: Some(node.id.clone()),
                    });
                }
                if !self.nodes.contains_key(dependency) {
                    return Err(ProtocolViolation::InvalidGraph {
                        code: "unknown_dependency",
                        node_id: Some(node.id.clone()),
                    });
                }
                *indegree.get_mut(&node.id).expect("node has indegree") += 1;
                dependents
                    .entry(dependency.clone())
                    .or_default()
                    .push(node.id.clone());
            }
        }
        let mut ready = indegree
            .iter()
            .filter_map(|(node_id, degree)| (*degree == 0).then_some(node_id.clone()))
            .collect::<VecDeque<_>>();
        let mut visited = 0_usize;
        while let Some(node_id) = ready.pop_front() {
            visited += 1;
            for dependent in dependents.get(&node_id).into_iter().flatten() {
                let degree = indegree.get_mut(dependent).expect("dependent has indegree");
                *degree = degree.saturating_sub(1);
                if *degree == 0 {
                    ready.push_back(dependent.clone());
                }
            }
        }
        if visited != self.nodes.len() {
            return Err(ProtocolViolation::InvalidGraph {
                code: "dependency_cycle",
                node_id: None,
            });
        }
        Ok(())
    }
}
