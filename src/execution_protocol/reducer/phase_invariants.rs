use super::*;

impl ExecutionState {
    pub(super) fn validate_phase2_invariants(&self) -> Result<(), ProtocolViolation> {
        match (&self.repository_profile, &self.discovery) {
            (None, None) => {
                if self.current_discovery_action.is_some() {
                    return Err(ProtocolViolation::Invariant {
                        code: "profileless_state_has_discovery_action",
                        detail: "a discovery action requires a typed repository profile".into(),
                    });
                }
                return Ok(());
            }
            (None, Some(_)) => {
                return Err(ProtocolViolation::Invariant {
                    code: "discovery_state_has_no_repository_profile",
                    detail: "typed discovery cannot outlive its repository profile".into(),
                });
            }
            (Some(profile), discovery) => {
                profile.validate()?;
                if profile.repository_revision != self.initial_repository_revision {
                    return Err(ProtocolViolation::RepositoryProfile {
                        code: "repository_profile_revision_mismatch",
                    });
                }
                let profile_event_count = self
                    .event_log
                    .iter()
                    .filter(|stored| {
                        matches!(
                            stored.envelope.payload,
                            DomainEvent::Profile(ProfileEvent::RepositoryProfileRecorded { .. })
                        )
                    })
                    .count();
                if profile_event_count != 1 {
                    return Err(ProtocolViolation::Invariant {
                        code: "repository_profile_event_mismatch",
                        detail: format!("profile events={profile_event_count}"),
                    });
                }
                if let Some(discovery) = discovery {
                    discovery.validate()?;
                    if discovery.repository_revision != self.initial_repository_revision
                        || discovery.repository_profile_id != profile.profile_id
                        || discovery.node_id.as_str() != "protocol-v1:discovery"
                    {
                        return Err(ProtocolViolation::DiscoveryContract {
                            code: "discovery_state_aggregate_binding_mismatch",
                        });
                    }
                    let goal_event_count = self
                        .event_log
                        .iter()
                        .filter(|stored| {
                            matches!(
                                stored.envelope.payload,
                                DomainEvent::Discovery(DiscoveryEvent::GoalRecorded { .. })
                            )
                        })
                        .count();
                    if goal_event_count != 1 {
                        return Err(ProtocolViolation::Invariant {
                            code: "discovery_goal_event_mismatch",
                            detail: format!("goal events={goal_event_count}"),
                        });
                    }
                } else if self.stage() != ProtocolStage::Profiling {
                    return Err(ProtocolViolation::DiscoveryContract {
                        code: "profiled_execution_left_profiling_without_discovery_goal",
                    });
                }
            }
        }

        if let Some(prepared) = &self.current_discovery_action {
            self.require_active_discovery_node()?;
            prepared.context.validate()?;
            prepared
                .envelope
                .validate_against_context(&prepared.context)?;
            let discovery = self.discovery.as_ref().expect("typed discovery exists");
            let expected_context = build_discovery_context(
                discovery,
                prepared.envelope.action_id.clone(),
                &prepared.envelope.constraints,
                prepared.context.input_token_ceiling,
            )?;
            let node = self.nodes.get(&discovery.node_id).ok_or_else(|| {
                ProtocolViolation::UnknownNode {
                    node_id: discovery.node_id.clone(),
                }
            })?;
            if prepared.admission.node_id != discovery.node_id
                || prepared.admission.action_id != prepared.envelope.action_id
                || prepared.admission.call_id.as_str() != prepared.envelope.reservation_id.as_str()
                || prepared.admission.payload_hash != prepared.envelope.payload_identity
                || prepared.admission.input_tokens != prepared.context.estimated_input_tokens
                || prepared.admission.output_tokens != prepared.envelope.output_token_allowance
                || prepared.context != expected_context
                || prepared.context.input_token_ceiling != node.budget.max_input_tokens_per_call
                || prepared.envelope.input_token_ceiling != node.budget.max_input_tokens_per_call
                || prepared.envelope.output_token_allowance
                    != node.budget.max_output_tokens_per_call
            {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "prepared_discovery_action_binding_mismatch",
                });
            }
            self.validate_discovery_action_constraints(discovery, &prepared.envelope)?;
            if let Some(record) = self.budgets.model_calls.get(&prepared.admission.call_id)
                && record.admission != prepared.admission
            {
                return Err(ProtocolViolation::ModelCallLifecycle {
                    call_id: prepared.admission.call_id.clone(),
                    code: "prepared_action_call_record_mismatch",
                });
            }
        }

        if self.stage() != ProtocolStage::Profiling && self.discovery.is_none() {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "typed_profile_has_no_discovery_state",
            });
        }
        let terminal_discovery_block = self.terminal.as_ref().is_some_and(|terminal| {
            matches!(
                (
                    &terminal.mission,
                    self.discovery
                        .as_ref()
                        .and_then(|state| state.convergence.as_ref())
                ),
                (
                    MissionResult::InsufficientEvidence { .. },
                    Some(DiscoveryConvergence::InsufficientEvidence { .. })
                ) | (
                    MissionResult::BudgetBlocked { .. },
                    Some(DiscoveryConvergence::BudgetBlocked { .. })
                )
            )
        });
        if matches!(
            self.stage(),
            ProtocolStage::Planning
                | ProtocolStage::Implementation
                | ProtocolStage::Validation
                | ProtocolStage::Repair
                | ProtocolStage::Review
                | ProtocolStage::Publication
        ) && !self.discovery.as_ref().is_some_and(|discovery| {
            matches!(
                &discovery.convergence,
                Some(DiscoveryConvergence::ImpactMapAccepted { .. })
            )
        }) || self.stage() == ProtocolStage::Terminal
            && !terminal_discovery_block
            && !self.discovery.as_ref().is_some_and(|discovery| {
                matches!(
                    &discovery.convergence,
                    Some(DiscoveryConvergence::ImpactMapAccepted { .. })
                )
            })
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "post_discovery_state_has_no_accepted_impact_map",
            });
        }
        Ok(())
    }

    pub(super) fn validate_phase3_invariants(&self) -> Result<(), ProtocolViolation> {
        let Some(planning) = &self.planning else {
            if self.current_planning_action.is_some()
                || self
                    .event_log
                    .iter()
                    .any(|stored| matches!(stored.envelope.payload, DomainEvent::Planning(_)))
            {
                return Err(ProtocolViolation::PlanningContract {
                    code: "planning_state_missing_for_planning_events",
                });
            }
            if self.repository_profile.is_some()
                && matches!(
                    self.stage(),
                    ProtocolStage::Planning
                        | ProtocolStage::Implementation
                        | ProtocolStage::Validation
                        | ProtocolStage::Repair
                        | ProtocolStage::Review
                        | ProtocolStage::Publication
                )
            {
                return Err(ProtocolViolation::PlanningContract {
                    code: "post_discovery_state_has_no_planning_state",
                });
            }
            return Ok(());
        };
        let profile =
            self.repository_profile
                .as_ref()
                .ok_or(ProtocolViolation::PlanningContract {
                    code: "planning_state_has_no_repository_profile",
                })?;
        let discovery = self
            .discovery
            .as_ref()
            .ok_or(ProtocolViolation::PlanningContract {
                code: "planning_state_has_no_discovery_state",
            })?;
        let node =
            self.nodes
                .get(&planning.node_id)
                .ok_or_else(|| ProtocolViolation::UnknownNode {
                    node_id: planning.node_id.clone(),
                })?;
        if planning.node_id.as_str() != "protocol-v1:planning"
            || node.kind != NodeKind::Planning
            || (self.stage() == ProtocolStage::Planning
                && planning.repository_revision != self.repository_revision)
            || self.stage() == ProtocolStage::Profiling
            || self.stage() == ProtocolStage::Discovery
        {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_state_aggregate_binding_mismatch",
            });
        }
        planning.validate(profile, discovery, &self.plan_graph_budget)?;
        let recorded_candidates = self
            .event_log
            .iter()
            .filter_map(|stored| match &stored.envelope.payload {
                DomainEvent::Planning(PlanningEvent::CandidateRecorded { candidate, .. }) => {
                    Some(candidate)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if recorded_candidates.len() != planning.candidate_records.len()
            || recorded_candidates
                .iter()
                .zip(&planning.candidate_records)
                .any(|(candidate, record)| *candidate != &record.candidate)
        {
            return Err(ProtocolViolation::PlanningContract {
                code: "planning_candidate_event_projection_mismatch",
            });
        }
        if let Some(prepared) = &self.current_planning_action {
            self.require_active_planning_node()?;
            prepared
                .envelope
                .validate_against_context(&prepared.context)?;
            let expected_context = build_planning_context(
                planning,
                discovery,
                prepared.envelope.action_id.clone(),
                node.budget.max_input_tokens_per_call,
            )?;
            if prepared.context != expected_context
                || prepared.admission.node_id != planning.node_id
                || prepared.admission.action_id != prepared.envelope.action_id
                || prepared.admission.call_id.as_str() != prepared.envelope.reservation_id.as_str()
                || prepared.admission.payload_hash != prepared.envelope.payload_identity
                || prepared.admission.input_tokens != prepared.context.estimated_input_tokens
                || prepared.admission.output_tokens != prepared.envelope.output_token_allowance
                || prepared.envelope.input_token_ceiling != node.budget.max_input_tokens_per_call
                || prepared.envelope.output_token_allowance
                    != node.budget.max_output_tokens_per_call
            {
                return Err(ProtocolViolation::PlanningContract {
                    code: "prepared_planning_action_binding_mismatch",
                });
            }
            if let Some(record) = self.budgets.model_calls.get(&prepared.admission.call_id)
                && record.admission != prepared.admission
            {
                return Err(ProtocolViolation::ModelCallLifecycle {
                    call_id: prepared.admission.call_id.clone(),
                    code: "prepared_planning_call_record_mismatch",
                });
            }
        }
        if planning.accepted_plan.is_some() {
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
            if self.stage() != ProtocolStage::Planning && materialization_events != 1 {
                return Err(ProtocolViolation::PlanningContract {
                    code: "accepted_plan_not_materialized",
                });
            }
        }
        Ok(())
    }

    pub(super) fn validate_phase4_invariants(&self) -> Result<(), ProtocolViolation> {
        let Some(implementation) = &self.implementation else {
            if self
                .event_log
                .iter()
                .any(|stored| matches!(stored.envelope.payload, DomainEvent::Implementation(_)))
            {
                return Err(ProtocolViolation::ImplementationContract {
                    code: "implementation_state_missing_for_events",
                });
            }
            if self.repository_profile.is_some()
                && matches!(
                    self.stage(),
                    ProtocolStage::Implementation
                        | ProtocolStage::Validation
                        | ProtocolStage::Repair
                        | ProtocolStage::Review
                        | ProtocolStage::Publication
                )
            {
                return Err(ProtocolViolation::ImplementationContract {
                    code: "post_planning_state_has_no_implementation_state",
                });
            }
            return Ok(());
        };
        if matches!(
            self.stage(),
            ProtocolStage::Profiling | ProtocolStage::Discovery | ProtocolStage::Planning
        ) {
            return Err(ProtocolViolation::ImplementationContract {
                code: "implementation_state_before_implementation_transition",
            });
        }
        let planning = self
            .planning
            .as_ref()
            .ok_or(ProtocolViolation::ImplementationContract {
                code: "implementation_planning_state_missing",
            })?;
        let plan =
            planning
                .accepted_plan
                .as_ref()
                .ok_or(ProtocolViolation::ImplementationContract {
                    code: "implementation_accepted_plan_missing",
                })?;
        implementation.validate(plan)?;
        if implementation.repository_revision != self.initial_repository_revision {
            return Err(ProtocolViolation::ImplementationContract {
                code: "implementation_repository_revision_mismatch",
            });
        }
        let discovery =
            self.discovery
                .as_ref()
                .ok_or(ProtocolViolation::ImplementationContract {
                    code: "implementation_discovery_state_missing",
                })?;
        let mut recorded = ImplementationState::new(plan)?;
        let mut active_attempts = BTreeMap::<NodeId, u32>::new();
        let mut current_mutation_attempts = BTreeMap::<ContextManifestId, MutationAttemptId>::new();
        let mut mutation_failures = BTreeMap::<MutationAttemptId, MutationFailure>::new();
        for stored in &self.event_log {
            match &stored.envelope.payload {
                DomainEvent::Graph(GraphEvent::NodeStarted { node_id, attempt })
                    if self
                        .nodes
                        .get(node_id)
                        .is_some_and(|node| node.kind == NodeKind::Implementation) =>
                {
                    active_attempts.insert(node_id.clone(), *attempt);
                }
                DomainEvent::Graph(
                    GraphEvent::NodeSucceeded { node_id, .. }
                    | GraphEvent::NodeFailed { node_id, .. },
                ) => {
                    active_attempts.remove(node_id);
                }
                DomainEvent::Implementation(ImplementationEvent::TargetContextPrepared {
                    prepared,
                }) => {
                    let node = self.nodes.get(&prepared.node_id).ok_or_else(|| {
                        ProtocolViolation::UnknownNode {
                            node_id: prepared.node_id.clone(),
                        }
                    })?;
                    if node.kind != NodeKind::Implementation
                        || active_attempts.get(&prepared.node_id) != Some(&prepared.node_attempt)
                    {
                        return Err(ProtocolViolation::ImplementationContract {
                            code: "prepared_target_context_node_binding_mismatch",
                        });
                    }
                    let expected = build_target_context_load_request_for_attempt(
                        &self.execution_id,
                        self.execution_attempt,
                        &stored.envelope.repository_revision,
                        node,
                        prepared.node_attempt,
                        plan,
                        discovery,
                    )?;
                    prepared.validate_against_request(&expected)?;
                    recorded.record_prepared_context((**prepared).clone())?;
                }
                DomainEvent::Implementation(ImplementationEvent::TargetContextSuperseded {
                    supersession,
                }) => {
                    if active_attempts.get(&supersession.node_id)
                        != Some(&supersession.node_attempt)
                    {
                        return Err(ProtocolViolation::ImplementationContract {
                            code: "target_context_supersession_event_binding_mismatch",
                        });
                    }
                    if supersession.replacement_repository_revision
                        != stored.envelope.repository_revision
                    {
                        let drift = current_mutation_attempts
                            .get(&supersession.context_manifest_id)
                            .and_then(|attempt_id| mutation_failures.get(attempt_id))
                            .filter(|failure| {
                                failure.node_id == supersession.node_id
                                    && failure.context_manifest_id
                                        == supersession.context_manifest_id
                            })
                            .and_then(|failure| failure.repository_drift.as_ref());
                        if supersession.prepared_repository_revision
                            != stored.envelope.repository_revision
                            || drift.is_none_or(|drift| {
                                drift.expected_revision != stored.envelope.repository_revision
                                    || drift.observed_revision
                                        != supersession.replacement_repository_revision
                                    || !drift.context_rebuild_required
                            })
                        {
                            return Err(ProtocolViolation::MutationContract {
                                code: "target_context_drift_adoption_not_authoritative",
                            });
                        }
                    }
                    recorded.supersede_context((**supersession).clone())?;
                }
                DomainEvent::Mutation(MutationEvent::AttemptPolicySelected { policy }) => {
                    current_mutation_attempts.insert(
                        policy.context_manifest_id.clone(),
                        policy.attempt_id.clone(),
                    );
                }
                DomainEvent::Mutation(
                    MutationEvent::ActionRejected { failure }
                    | MutationEvent::AttemptFailed { failure },
                ) => {
                    mutation_failures.insert(failure.attempt_id.clone(), failure.clone());
                }
                _ => {}
            }
        }
        if &recorded != implementation {
            return Err(ProtocolViolation::ImplementationContract {
                code: "implementation_context_event_projection_mismatch",
            });
        }
        Ok(())
    }

    pub(super) fn validate_phase5_invariants(&self) -> Result<(), ProtocolViolation> {
        self.mutation.validate()?;
        let Some(implementation) = &self.implementation else {
            if self.mutation != MutationLedger::default()
                || self
                    .event_log
                    .iter()
                    .any(|stored| matches!(stored.envelope.payload, DomainEvent::Mutation(_)))
            {
                return Err(ProtocolViolation::MutationContract {
                    code: "mutation_state_without_implementation",
                });
            }
            return Ok(());
        };
        for (context_id, target) in &self.mutation.contexts {
            let prepared = self.prepared_mutation_context(context_id).ok_or(
                ProtocolViolation::MutationContract {
                    code: "mutation_context_has_no_prepared_manifest",
                },
            )?;
            let owner_target_matches = match &prepared.manifest.purpose {
                TargetExecutionPurpose::Implementation { .. } => {
                    implementation.node_targets.get(&target.node_id) == Some(&target.target_id)
                }
                TargetExecutionPurpose::ValidationRepair {
                    failure_revision_id,
                    ..
                } => self.validation.as_ref().is_some_and(|validation| {
                    validation
                        .selections
                        .get(failure_revision_id)
                        .is_some_and(|selection| {
                            selection.repair_node.id == target.node_id
                                && selection.intent.target_id == target.target_id
                        })
                }),
            };
            if target.node_id != prepared.node_id
                || target.target_id != prepared.target_id
                || target.context_manifest_id != prepared.context_manifest_id
                || target.repository_revision != prepared.manifest.repository_revision
                || target.feasibility.node_attempt != prepared.node_attempt
                || !owner_target_matches
            {
                return Err(ProtocolViolation::MutationContract {
                    code: "mutation_context_projection_binding_mismatch",
                });
            }
        }
        for (node_id, context_id) in &self.mutation.current_by_node {
            if self
                .mutation
                .contexts
                .get(context_id)
                .is_none_or(|target| &target.node_id != node_id)
            {
                return Err(ProtocolViolation::MutationContract {
                    code: "mutation_current_context_projection_mismatch",
                });
            }
            let current = implementation.context_for_node(node_id).or_else(|| {
                self.validation
                    .as_ref()
                    .and_then(|validation| validation.repair_contexts.context_for_node(node_id))
            });
            if let Some(current) = current
                && current.context_manifest_id != *context_id
                && self.mutation.contexts.get(context_id).is_none_or(|target| {
                    target.attempts.values().next_back().is_none_or(|attempt| {
                        attempt.failure.as_ref().is_none_or(|failure| {
                            failure.retryability != MutationRetryability::RebuildContext
                        })
                    })
                })
            {
                return Err(ProtocolViolation::MutationContract {
                    code: "mutation_current_context_not_latest_prepared_context",
                });
            }
        }
        let mut recorded = MutationLedger::default();
        for event in self.event_log.iter().filter_map(|stored| {
            let DomainEvent::Mutation(event) = &stored.envelope.payload else {
                return None;
            };
            Some(event)
        }) {
            recorded.apply(event)?;
        }
        if recorded != self.mutation {
            return Err(ProtocolViolation::MutationContract {
                code: "mutation_event_projection_mismatch",
            });
        }
        Ok(())
    }

    pub(super) fn validate_phase6_invariants(&self) -> Result<(), ProtocolViolation> {
        let validation_events = self
            .event_log
            .iter()
            .filter_map(|stored| match &stored.envelope.payload {
                DomainEvent::Validation(event) => Some(event),
                _ => None,
            })
            .collect::<Vec<_>>();
        let Some(validation) = &self.validation else {
            if !validation_events.is_empty() {
                return Err(ProtocolViolation::ValidationContract {
                    code: "validation_state_missing_for_events",
                });
            }
            if self.validation_policy.is_some()
                && matches!(
                    self.stage(),
                    ProtocolStage::Validation
                        | ProtocolStage::Repair
                        | ProtocolStage::Review
                        | ProtocolStage::Publication
                )
            {
                return Err(ProtocolViolation::ValidationContract {
                    code: "post_implementation_state_has_no_validation_state",
                });
            }
            return Ok(());
        };
        if matches!(
            self.stage(),
            ProtocolStage::Profiling
                | ProtocolStage::Discovery
                | ProtocolStage::Planning
                | ProtocolStage::Implementation
        ) {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_state_before_validation_transition",
            });
        }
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
        let pending_verified_repair_handoff = self.pending_verified_repair_handoff()?.is_some();
        let pending_repair_convergence_revision_adoption =
            self.pending_repair_convergence_revision_adoption()?;
        let pending_review_drift_revision_adoption =
            self.pending_review_drift_revision_adoption()?;
        if validation.schema_version != VALIDATION_SCHEMA_VERSION
            || validation.policy_id != policy.policy_id
            || validation.plan_id != plan.plan_id
            || validation.plan_revision_id != plan.plan_revision_id
            || (validation.repository_revision != self.repository_revision
                && !pending_verified_repair_handoff
                && !pending_repair_convergence_revision_adoption
                && !pending_review_drift_revision_adoption)
        {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_state_aggregate_binding_mismatch",
            });
        }
        let initial_revision = validation
            .gate_order
            .first()
            .and_then(|gate_id| validation.gates.get(gate_id))
            .map(|gate| gate.repository_revision.clone())
            .ok_or(ProtocolViolation::ValidationContract {
                code: "validation_gate_set_missing",
            })?;
        let graph = materialize_accepted_plan(plan, &self.plan_graph_budget)?;
        let gates = build_validation_gates(plan, &graph, profile, policy, &initial_revision)?;
        let mut recorded = ValidationState::new(gates, policy, plan)?;
        for event in validation_events {
            recorded.apply(event, policy)?;
        }
        if &recorded != validation {
            return Err(ProtocolViolation::ValidationContract {
                code: "validation_event_projection_mismatch",
            });
        }
        for gate in validation.gates.values() {
            if self
                .nodes
                .get(&gate.node_id)
                .is_none_or(|node| node.kind != NodeKind::Validation)
            {
                return Err(ProtocolViolation::ValidationContract {
                    code: "validation_gate_graph_binding_mismatch",
                });
            }
        }
        Ok(())
    }

    pub(super) fn validate_phase7_invariants(&self) -> Result<(), ProtocolViolation> {
        let review_events = self
            .event_log
            .iter()
            .filter_map(|stored| match &stored.envelope.payload {
                DomainEvent::Review(event) => Some(event),
                _ => None,
            })
            .collect::<Vec<_>>();
        let publication_events = self
            .event_log
            .iter()
            .filter_map(|stored| match &stored.envelope.payload {
                DomainEvent::Publication(event) => Some(event),
                _ => None,
            })
            .collect::<Vec<_>>();
        let Some(policy) = &self.finalization_policy else {
            if self.review.is_some()
                || self.publication.is_some()
                || !review_events.is_empty()
                || !publication_events.is_empty()
            {
                return Err(ProtocolViolation::ReviewContract {
                    code: "phase7_state_without_finalization_policy",
                });
            }
            return Ok(());
        };
        policy.validate()?;
        if matches!(
            self.stage(),
            ProtocolStage::Profiling
                | ProtocolStage::Discovery
                | ProtocolStage::Planning
                | ProtocolStage::Implementation
                | ProtocolStage::Validation
                | ProtocolStage::Repair
        ) {
            if self.review.is_some()
                || self.publication.is_some()
                || !review_events.is_empty()
                || !publication_events.is_empty()
            {
                return Err(ProtocolViolation::ReviewContract {
                    code: "phase7_state_before_review",
                });
            }
            return Ok(());
        }
        if self.stage() == ProtocolStage::Terminal && self.review.is_none() {
            if self.publication.is_some()
                || !review_events.is_empty()
                || !publication_events.is_empty()
            {
                return Err(ProtocolViolation::ReviewContract {
                    code: "phase7_state_without_review",
                });
            }
            // Discovery, planning, implementation, validation, and repair may
            // terminate before Review exists. Their exact source-stage result
            // authority is replayed and checked by terminal invariants.
            return Ok(());
        }
        let plan = self
            .planning
            .as_ref()
            .and_then(|planning| planning.accepted_plan.as_ref())
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_accepted_plan_missing",
            })?;
        let review = self
            .review
            .as_ref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_state_missing",
            })?;
        let pending_review_drift_revision_adoption =
            self.pending_review_drift_revision_adoption()?;
        let ancestry = if pending_review_drift_revision_adoption {
            review.ancestry.clone()
        } else {
            self.engineering_ancestry()?
        };
        if review.ancestry != ancestry
            || (review.repository_revision != self.repository_revision
                && !pending_review_drift_revision_adoption)
            || review.review_node_id != self.single_required_node_id(NodeKind::Review)?
            || review.completion_node_id
                != self.single_required_node_id(NodeKind::CompletionEvaluation)?
        {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_state_aggregate_binding_mismatch",
            });
        }
        review.validate(plan, policy)?;
        let mut recorded = ReviewStateV1::new(
            plan,
            policy,
            ancestry,
            review.review_node_id.clone(),
            review.completion_node_id.clone(),
        )?;
        for event in review_events {
            recorded.apply(event, plan, policy)?;
        }
        if &recorded != review {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_event_projection_mismatch",
            });
        }
        let review_converged_terminal =
            self.stage() == ProtocolStage::Terminal && review.convergence.is_some();
        if review_converged_terminal {
            if self.publication.is_some() || !publication_events.is_empty() {
                return Err(ProtocolViolation::PublicationContract {
                    code: "publication_state_after_review_convergence",
                });
            }
        } else if matches!(
            self.stage(),
            ProtocolStage::Publication | ProtocolStage::Terminal
        ) {
            let eligibility =
                review
                    .eligibility
                    .as_deref()
                    .ok_or(ProtocolViolation::PublicationContract {
                        code: "publication_eligibility_missing",
                    })?;
            let publication =
                self.publication
                    .as_ref()
                    .ok_or(ProtocolViolation::PublicationContract {
                        code: "publication_state_missing",
                    })?;
            if publication.publication_node_id
                != self.single_required_node_id(NodeKind::Publication)?
                || publication.repository_revision != self.repository_revision
            {
                return Err(ProtocolViolation::PublicationContract {
                    code: "publication_state_aggregate_binding_mismatch",
                });
            }
            publication.validate(&policy.publication, eligibility)?;
            let manifest =
                review
                    .diff_manifest
                    .as_deref()
                    .ok_or(ProtocolViolation::PublicationContract {
                        code: "publication_diff_manifest_missing",
                    })?;
            let authority =
                review
                    .authority
                    .as_ref()
                    .ok_or(ProtocolViolation::PublicationContract {
                        code: "publication_authority_missing",
                    })?;
            let expected_tree =
                CommitTreeBindingV1::from_review_authority(eligibility, manifest, authority)?;
            let expected_pr_material = publication_pull_request_material(publication)?;
            if publication
                .attempts
                .iter()
                .any(|record| match &record.intent {
                    PublicationAttemptIntentV1::Commit(intent) => intent.tree != expected_tree,
                    PublicationAttemptIntentV1::Push(_) => false,
                    PublicationAttemptIntentV1::PullRequest(intent) => {
                        intent.execution_marker_hash
                            != publication.pull_request_execution_marker_hash()
                            || intent.title_hash != expected_pr_material.title_hash()
                            || intent.body_hash != expected_pr_material.body_hash()
                            || intent.title_bytes
                                != u64::try_from(expected_pr_material.title().len())
                                    .unwrap_or(u64::MAX)
                            || intent.body_bytes
                                != u64::try_from(expected_pr_material.body().len())
                                    .unwrap_or(u64::MAX)
                    }
                })
            {
                return Err(ProtocolViolation::PublicationContract {
                    code: "publication_event_aggregate_authority_mismatch",
                });
            }
            let mut replay = PublicationStateV1::new(
                self.execution_id.clone(),
                publication.publication_node_id.clone(),
                &policy.publication,
                eligibility,
            )?;
            for event in publication_events {
                replay.apply(event, &policy.publication, eligibility)?;
            }
            if &replay != publication {
                return Err(ProtocolViolation::PublicationContract {
                    code: "publication_event_projection_mismatch",
                });
            }
        } else if self.publication.is_some() || !publication_events.is_empty() {
            return Err(ProtocolViolation::PublicationContract {
                code: "publication_state_before_publication",
            });
        }
        Ok(())
    }
}
