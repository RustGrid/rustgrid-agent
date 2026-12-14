use super::*;

impl ExecutionState {
    pub(super) fn apply_discovery_event(
        &mut self,
        event: &DiscoveryEvent,
    ) -> Result<(), ProtocolViolation> {
        match event {
            DiscoveryEvent::GoalRecorded { goal } => self.record_discovery_goal(goal.clone())?,
            DiscoveryEvent::ActionPrepared { prepared } => {
                self.prepare_discovery_action((**prepared).clone())?
            }
            DiscoveryEvent::ActionReleased { action_id } => {
                self.release_discovery_action(action_id)?
            }
            DiscoveryEvent::ActionRejected { action_id, reason } => {
                self.reject_discovery_action(action_id, *reason)?
            }
            DiscoveryEvent::SearchCompleted {
                action_id,
                evidence,
            } => self.record_discovery_search(action_id, evidence.clone())?,
            DiscoveryEvent::CandidatesRecorded {
                search_id,
                candidates,
            } => self.record_discovery_candidates(search_id, candidates)?,
            DiscoveryEvent::FileEvidenceRecorded {
                action_id,
                evidence,
                unresolved_questions,
            } => self.record_discovery_files(action_id, evidence, unresolved_questions)?,
            DiscoveryEvent::RelationshipEvidenceRecorded {
                action_id,
                evidence,
            } => self.record_discovery_relationships(action_id, evidence)?,
            DiscoveryEvent::ImpactMapRecorded {
                action_id,
                evidence,
            } => self.record_discovery_impact_map(action_id.as_ref(), evidence.clone())?,
            DiscoveryEvent::ConvergenceEvaluated { convergence } => {
                self.record_discovery_convergence(convergence.clone())?
            }
        }
        self.refresh_discovery_position();
        Ok(())
    }

    pub(super) fn record_discovery_goal(
        &mut self,
        goal: DiscoveryGoal,
    ) -> Result<(), ProtocolViolation> {
        if self.stage() != ProtocolStage::Profiling {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_goal_recorded_outside_profiling",
            });
        }
        let profile =
            self.repository_profile
                .as_ref()
                .ok_or(ProtocolViolation::DiscoveryContract {
                    code: "discovery_goal_requires_repository_profile",
                })?;
        if self.discovery.is_some() {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_goal_already_recorded",
            });
        }
        if self.protocol_mode == ExecutionProtocolModeV1::StrictV1
            && self.requested_discovery_goal.as_ref() != Some(&goal)
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "strict_v1_discovery_goal_mismatch",
            });
        }
        let discovery = DiscoveryState::new(
            NodeId::new("protocol-v1:discovery"),
            self.repository_revision.clone(),
            profile.profile_id.clone(),
            goal,
        );
        discovery.validate()?;
        self.discovery = Some(discovery);
        Ok(())
    }

    pub(super) fn prepare_discovery_action(
        &mut self,
        prepared: PreparedDiscoveryAction,
    ) -> Result<(), ProtocolViolation> {
        self.require_active_discovery_node()?;
        if self.current_discovery_action.is_some() {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_action_already_active",
            });
        }
        let discovery = self
            .discovery
            .as_ref()
            .ok_or(ProtocolViolation::DiscoveryContract {
                code: "discovery_state_missing",
            })?;
        if discovery.convergence.is_some() {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_action_after_convergence",
            });
        }
        prepared.context.validate()?;
        prepared
            .envelope
            .validate_against_context(&prepared.context)?;
        if prepared.envelope.node_id != discovery.node_id
            || prepared.envelope.repository_revision != self.repository_revision
            || prepared.envelope.budget_owner != discovery.node_id
            || prepared.admission.node_id != discovery.node_id
            || prepared.admission.action_id != prepared.envelope.action_id
            || prepared.admission.call_id.as_str() != prepared.envelope.reservation_id.as_str()
            || prepared.admission.payload_hash != prepared.envelope.payload_identity
            || prepared.admission.input_tokens != prepared.context.estimated_input_tokens
            || prepared.admission.output_tokens != prepared.envelope.output_token_allowance
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_action_admission_binding_mismatch",
            });
        }
        self.validate_discovery_action_constraints(discovery, &prepared.envelope)?;
        let remaining = self.discovery_budget_remaining(&discovery.node_id)?;
        let DiscoveryNextStep::Action(expected_class) =
            select_next_discovery_step(discovery, remaining.admissible_model_calls())
        else {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_action_prepared_when_convergence_required",
            });
        };
        if prepared.envelope.action_class != expected_class {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_action_class_not_authoritative",
            });
        }
        let expected = authoritative_prepared_discovery_action(self)?;
        if prepared != expected {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_action_not_authoritative",
            });
        }
        self.current_discovery_action = Some(prepared);
        Ok(())
    }

    pub(super) fn release_discovery_action(
        &mut self,
        action_id: &ActionId,
    ) -> Result<(), ProtocolViolation> {
        let prepared = self.require_current_discovery_action(action_id)?;
        let record = self
            .budgets
            .model_calls
            .get(&prepared.admission.call_id)
            .ok_or_else(|| ProtocolViolation::ModelCallLifecycle {
                call_id: prepared.admission.call_id.clone(),
                code: "discovery_action_release_without_call",
            })?;
        if record.state != ModelCallState::ReconciledReleased {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: prepared.admission.call_id.clone(),
                code: "discovery_action_release_before_reconciliation",
            });
        }
        self.current_discovery_action = None;
        Ok(())
    }

    pub(super) fn reject_discovery_action(
        &mut self,
        action_id: &ActionId,
        _reason: DiscoveryActionRejectionReason,
    ) -> Result<(), ProtocolViolation> {
        self.require_consumed_discovery_action(action_id)?;
        self.current_discovery_action = None;
        Ok(())
    }

    pub(super) fn record_discovery_search(
        &mut self,
        action_id: &ActionId,
        evidence: SearchEvidence,
    ) -> Result<(), ProtocolViolation> {
        let prepared = self.require_consumed_discovery_action(action_id)?;
        let DiscoveryActionConstraints::Search { request } = &prepared.envelope.constraints else {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "search_observation_for_non_search_action",
            });
        };
        if request != &evidence.request {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "search_observation_request_mismatch",
            });
        }
        let discovery = self.discovery.as_mut().expect("discovery was checked");
        if discovery
            .completed_searches
            .contains_key(&evidence.request.search_id)
        {
            return Err(ProtocolViolation::DuplicateSearch {
                search_id: evidence.request.search_id,
            });
        }
        discovery
            .completed_searches
            .insert(evidence.request.search_id.clone(), evidence);
        self.current_discovery_action = None;
        self.discovery
            .as_ref()
            .expect("discovery exists")
            .validate()?;
        Ok(())
    }

    pub(super) fn record_discovery_candidates(
        &mut self,
        search_id: &SearchId,
        candidates: &[CandidatePathEvidence],
    ) -> Result<(), ProtocolViolation> {
        self.require_active_discovery_node()?;
        if self.current_discovery_action.is_some() {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "candidate_projection_with_active_action",
            });
        }
        let discovery = self
            .discovery
            .as_ref()
            .ok_or(ProtocolViolation::DiscoveryContract {
                code: "discovery_state_missing",
            })?;
        let expected = canonical_candidate_projection(discovery, search_id)?;
        if candidates.is_empty() || candidates != expected {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "candidate_projection_not_authoritative",
            });
        }
        let discovery = self.discovery.as_mut().expect("discovery was checked");
        for candidate in candidates.iter().cloned() {
            discovery
                .candidates
                .insert(candidate.path.clone(), candidate);
        }
        discovery.validate()?;
        Ok(())
    }

    pub(super) fn record_discovery_files(
        &mut self,
        action_id: &ActionId,
        evidence: &[FileEvidence],
        unresolved_questions: &[UnresolvedQuestion],
    ) -> Result<(), ProtocolViolation> {
        let prepared = self.require_consumed_discovery_action(action_id)?;
        let permitted_paths = match &prepared.envelope.constraints {
            DiscoveryActionConstraints::ExactPaths { paths }
            | DiscoveryActionConstraints::NamedRelationship { paths, .. } => paths,
            _ => {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "file_observation_for_non_read_action",
                });
            }
        };
        let observed_paths = evidence
            .iter()
            .map(|item| item.path.clone())
            .collect::<BTreeSet<_>>();
        if evidence.is_empty()
            || observed_paths.len() != evidence.len()
            || &observed_paths != permitted_paths
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "file_observation_paths_incomplete",
            });
        }
        if unresolved_questions
            .iter()
            .map(|question| &question.id)
            .collect::<BTreeSet<_>>()
            .len()
            != unresolved_questions.len()
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "unresolved_question_observation_duplicate",
            });
        }
        let discovery = self.discovery.as_mut().expect("discovery was checked");
        for item in evidence {
            if discovery.file_evidence.contains_key(&item.evidence_id) {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "file_evidence_already_recorded",
                });
            }
        }
        for question in unresolved_questions {
            let subject_candidate = discovery.candidates.get(&question.subject_path);
            if discovery.unresolved_questions.contains_key(&question.id)
                || !permitted_paths.contains(&question.subject_path)
                || question.criterion_ids.is_empty()
                || subject_candidate.is_none()
                || !question.criterion_ids.is_subset(
                    &subject_candidate
                        .expect("question subject candidate was checked")
                        .criterion_ids,
                )
            {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "unresolved_question_observation_invalid",
                });
            }
        }
        for item in evidence.iter().cloned() {
            discovery
                .file_evidence
                .insert(item.evidence_id.clone(), item);
        }
        for question in unresolved_questions.iter().cloned() {
            discovery
                .unresolved_questions
                .insert(question.id.clone(), question);
        }
        self.current_discovery_action = None;
        self.discovery
            .as_ref()
            .expect("discovery exists")
            .validate()?;
        Ok(())
    }

    pub(super) fn record_discovery_relationships(
        &mut self,
        action_id: &ActionId,
        evidence: &[RelationshipEvidence],
    ) -> Result<(), ProtocolViolation> {
        let prepared = self.require_consumed_discovery_action(action_id)?;
        let DiscoveryActionConstraints::NamedRelationship {
            question, paths, ..
        } = &prepared.envelope.constraints
        else {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "relationship_observation_for_wrong_action",
            });
        };
        let discovery = self.discovery.as_ref().expect("discovery was checked");
        let subject_path = &question.subject_path;
        if evidence.is_empty()
            || evidence.len() > MAX_ACTION_PATHS
            || evidence.iter().any(|item| {
                let touches_subject = item.from == *subject_path || item.to == *subject_path;
                let related_path = if item.from == *subject_path {
                    &item.to
                } else {
                    &item.from
                };
                let related_path_is_authorized = paths.contains(related_path)
                    || discovery.candidates.contains_key(related_path)
                    || matches!(
                        question.kind,
                        RelationshipKind::Tests | RelationshipKind::TestedBy
                    );
                item.kind != question.kind
                    || !touches_subject
                    || !paths.contains(subject_path)
                    || !related_path_is_authorized
            })
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "relationship_observation_outside_authorized_paths",
            });
        }
        if evidence.iter().any(|item| {
            !item
                .supporting_evidence_ids
                .is_subset(&prepared.context.evidence_ids)
        }) {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "relationship_support_outside_prepared_context",
            });
        }
        if evidence.iter().any(|item| {
            !item.supporting_evidence_ids.iter().all(|support| {
                discovery.non_relationship_evidence_touches_path(support, subject_path)
            })
        }) {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "relationship_support_not_subject_evidence",
            });
        }
        let discovery = self.discovery.as_mut().expect("discovery was checked");
        for item in evidence {
            if discovery.relationships.contains_key(&item.evidence_id) {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "relationship_evidence_already_recorded",
                });
            }
        }
        for item in evidence.iter().cloned() {
            discovery
                .relationships
                .insert(item.evidence_id.clone(), item);
        }
        discovery.unresolved_questions.remove(&question.id);
        self.current_discovery_action = None;
        self.discovery
            .as_ref()
            .expect("discovery exists")
            .validate()?;
        Ok(())
    }

    pub(super) fn record_discovery_impact_map(
        &mut self,
        action_id: Option<&ActionId>,
        evidence: ImpactMapEvidence,
    ) -> Result<(), ProtocolViolation> {
        self.require_active_discovery_node()?;
        if self.discovery.as_ref().is_some_and(|state| {
            state
                .impact_map
                .as_ref()
                .is_some_and(|impact_map| impact_map_is_complete(state, impact_map))
        }) {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "complete_impact_map_already_recorded",
            });
        }
        if let Some(action_id) = action_id {
            let prepared = self.require_consumed_discovery_action(action_id)?;
            let DiscoveryActionConstraints::ImpactMap {
                criterion_ids,
                evidence_ids,
            } = &prepared.envelope.constraints
            else {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "impact_map_for_wrong_action",
                });
            };
            if evidence.areas.iter().any(|area| {
                !criterion_ids.contains(&area.criterion_id)
                    || !area.evidence_ids.is_subset(evidence_ids)
            }) {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "impact_map_observation_outside_action_context",
                });
            }
        } else {
            let Some(DiscoveryConvergence::EvidenceSufficientForDeterministicImpactMap { .. }) =
                self.discovery
                    .as_ref()
                    .and_then(|state| state.convergence.as_ref())
            else {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "deterministic_impact_map_without_convergence",
                });
            };
            let expected = self.deterministic_discovery_impact_map()?;
            if expected != evidence {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "deterministic_impact_map_mismatch",
                });
            }
        }
        let discovery = self.discovery.as_mut().expect("discovery was checked");
        discovery.impact_map = Some(evidence);
        if action_id.is_some() {
            self.current_discovery_action = None;
        }
        // The accepted convergence is a separate authoritative event. Clearing
        // the prior deterministic-synthesis decision preserves the ordering:
        // convergence evaluated -> impact map recorded -> map accepted.
        discovery.convergence = None;
        discovery.validate()?;
        Ok(())
    }

    pub(super) fn record_discovery_convergence(
        &mut self,
        convergence: DiscoveryConvergence,
    ) -> Result<(), ProtocolViolation> {
        self.require_active_discovery_node()?;
        if self.current_discovery_action.is_some() {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "convergence_with_active_discovery_action",
            });
        }
        let discovery_node_id = self
            .discovery
            .as_ref()
            .ok_or(ProtocolViolation::DiscoveryContract {
                code: "discovery_state_missing",
            })?
            .node_id
            .clone();
        let remaining = self.discovery_budget_remaining(&discovery_node_id)?;
        let discovery = self
            .discovery
            .as_mut()
            .ok_or(ProtocolViolation::DiscoveryContract {
                code: "discovery_state_missing",
            })?;
        let requires_exact_exhaustion =
            !matches!(convergence, DiscoveryConvergence::ImpactMapAccepted { .. });
        let early_search_exhaustion = matches!(
            convergence,
            DiscoveryConvergence::InsufficientEvidence { .. }
        ) && all_goal_searches_completed(discovery);
        if requires_exact_exhaustion
            && remaining.admissible_model_calls() != 0
            && !early_search_exhaustion
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_convergence_before_exact_exhaustion",
            });
        }
        if discovery.convergence.is_some()
            || convergence != evaluate_discovery_convergence(discovery)
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_convergence_not_authoritative",
            });
        }
        discovery.convergence = Some(convergence);
        discovery.validate()?;
        Ok(())
    }

    pub(super) fn require_active_discovery_node(&self) -> Result<(), ProtocolViolation> {
        if self.stage() != ProtocolStage::Discovery {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_event_outside_discovery",
            });
        }
        let Some(node) = self.active_node() else {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_event_without_active_node",
            });
        };
        if node.kind != NodeKind::Discovery || node.id.as_str() != "protocol-v1:discovery" {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_event_owner_mismatch",
            });
        }
        Ok(())
    }

    pub(super) fn require_current_discovery_action(
        &self,
        action_id: &ActionId,
    ) -> Result<PreparedDiscoveryAction, ProtocolViolation> {
        self.require_active_discovery_node()?;
        let prepared =
            self.current_discovery_action
                .as_ref()
                .ok_or(ProtocolViolation::DiscoveryContract {
                    code: "discovery_action_missing",
                })?;
        if &prepared.envelope.action_id != action_id {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "discovery_action_identity_mismatch",
            });
        }
        Ok(prepared.clone())
    }

    pub(super) fn require_consumed_discovery_action(
        &self,
        action_id: &ActionId,
    ) -> Result<PreparedDiscoveryAction, ProtocolViolation> {
        let prepared = self.require_current_discovery_action(action_id)?;
        let record = self
            .budgets
            .model_calls
            .get(&prepared.admission.call_id)
            .ok_or_else(|| ProtocolViolation::ModelCallLifecycle {
                call_id: prepared.admission.call_id.clone(),
                code: "discovery_observation_without_call",
            })?;
        if !matches!(record.state, ModelCallState::ReconciledConsumed { .. }) {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: prepared.admission.call_id.clone(),
                code: "discovery_observation_before_consumed_reconciliation",
            });
        }
        Ok(prepared)
    }

    pub(super) fn discovery_budget_remaining(
        &self,
        node_id: &NodeId,
    ) -> Result<DiscoveryBudgetRemaining, ProtocolViolation> {
        let node = self
            .nodes
            .get(node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: node_id.clone(),
            })?;
        let node_model_calls = node.budget.max_model_calls.saturating_sub(
            node.usage
                .model_calls_consumed
                .saturating_add(node.usage.model_calls_reserved),
        );
        let mission_model_calls = self.mission_budget.max_model_calls.saturating_sub(
            self.budgets
                .mission_usage
                .model_calls_consumed
                .saturating_add(self.budgets.mission_usage.model_calls_reserved),
        );
        let node_cost = node.budget.max_cost_micros.saturating_sub(
            node.usage
                .cost_micros_consumed
                .saturating_add(node.usage.cost_micros_reserved),
        );
        let mission_cost = self.mission_budget.max_cost_micros.saturating_sub(
            self.budgets
                .mission_usage
                .cost_micros_consumed
                .saturating_add(self.budgets.mission_usage.cost_micros_reserved),
        );
        let node_duration = node.budget.max_duration_ms.saturating_sub(
            node.usage
                .duration_ms_consumed
                .saturating_add(node.usage.duration_ms_reserved),
        );
        let mission_duration = self.mission_budget.max_duration_ms.saturating_sub(
            self.budgets
                .mission_usage
                .duration_ms_consumed
                .saturating_add(self.budgets.mission_usage.duration_ms_reserved),
        );
        Ok(DiscoveryBudgetRemaining {
            model_calls: node_model_calls.min(mission_model_calls),
            cost_micros: node_cost.min(mission_cost),
            duration_ms: node_duration.min(mission_duration),
        })
    }

    pub(super) fn discovery_budget_is_exhausted(
        &self,
        node_id: &NodeId,
    ) -> Result<bool, ProtocolViolation> {
        Ok(self.discovery_budget_remaining(node_id)?.is_exhausted())
    }

    pub(super) fn validate_discovery_action_constraints(
        &self,
        discovery: &DiscoveryState,
        envelope: &ActionEnvelope,
    ) -> Result<(), ProtocolViolation> {
        match &envelope.constraints {
            DiscoveryActionConstraints::Search { request } => {
                let known_evidence = discovery
                    .completed_searches
                    .values()
                    .map(|evidence| evidence.evidence_id.clone())
                    .chain(
                        discovery
                            .candidates
                            .values()
                            .map(|evidence| evidence.evidence_id.clone()),
                    )
                    .chain(discovery.file_evidence.keys().cloned())
                    .chain(discovery.relationships.keys().cloned())
                    .collect::<BTreeSet<_>>();
                if request.repository_profile_id != discovery.repository_profile_id
                    || request.repository_revision != discovery.repository_revision
                    || !request.context_evidence_ids.is_subset(&known_evidence)
                {
                    return Err(ProtocolViolation::DiscoveryContract {
                        code: "discovery_search_profile_binding_mismatch",
                    });
                }
                if let SearchAdmission::DuplicateCompleted { search_id } =
                    discovery.classify_search(request)
                {
                    return Err(ProtocolViolation::DuplicateSearch { search_id });
                }
            }
            DiscoveryActionConstraints::ExactPaths { paths } => {
                let expected = discovery
                    .ranked_candidate_paths()
                    .into_iter()
                    .collect::<BTreeSet<_>>();
                if paths != &expected {
                    return Err(ProtocolViolation::DiscoveryContract {
                        code: "discovery_read_paths_not_ranked_candidates",
                    });
                }
            }
            DiscoveryActionConstraints::NamedRelationship {
                question,
                paths,
                targeted_search,
            } => {
                let selected_question = discovery.unresolved_questions.values().next();
                let expected_paths = BTreeSet::from([question.subject_path.clone()]);
                if selected_question != Some(question)
                    || paths != &expected_paths
                    || !discovery.candidates.contains_key(&question.subject_path)
                    || targeted_search.is_some()
                {
                    return Err(ProtocolViolation::DiscoveryContract {
                        code: "discovery_relationship_action_not_authoritative",
                    });
                }
            }
            DiscoveryActionConstraints::ImpactMap {
                criterion_ids,
                evidence_ids,
            } => {
                let expected_evidence_ids = discovery.impact_map_evidence_ids();
                if criterion_ids != &discovery.goal.criterion_ids
                    || evidence_ids.is_empty()
                    || evidence_ids != &expected_evidence_ids
                {
                    return Err(ProtocolViolation::DiscoveryContract {
                        code: "discovery_impact_map_inputs_not_authoritative",
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn deterministic_discovery_impact_map(
        &self,
    ) -> Result<ImpactMapEvidence, ProtocolViolation> {
        let discovery = self
            .discovery
            .as_ref()
            .ok_or(ProtocolViolation::DiscoveryContract {
                code: "discovery_state_missing",
            })?;
        let Some(DiscoveryConvergence::EvidenceSufficientForDeterministicImpactMap {
            criterion_paths,
            evidence_ids,
        }) = discovery.convergence.as_ref()
        else {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "deterministic_impact_map_not_available",
            });
        };
        let mut areas = Vec::new();
        for (criterion_id, paths) in criterion_paths {
            let area_evidence = discovery
                .file_evidence
                .values()
                .filter(|evidence| paths.contains(&evidence.path))
                .map(|evidence| evidence.evidence_id.clone())
                .chain(discovery.relationships.values().filter_map(|evidence| {
                    (paths.contains(&evidence.from) || paths.contains(&evidence.to))
                        .then_some(evidence.evidence_id.clone())
                }))
                .filter(|evidence_id| evidence_ids.contains(evidence_id))
                .collect::<BTreeSet<_>>();
            if paths.is_empty() || area_evidence.is_empty() {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "deterministic_impact_area_has_no_grounding",
                });
            }
            areas.push(ImpactArea {
                criterion_id: criterion_id.clone(),
                paths: paths.clone(),
                evidence_ids: area_evidence,
                confidence: EvidenceConfidence::Medium,
            });
        }
        Ok(ImpactMapEvidence::new(
            discovery.node_id.clone(),
            discovery.repository_revision.clone(),
            areas,
            BTreeSet::new(),
        )?)
    }

    pub(super) fn refresh_discovery_position(&mut self) {
        if self.stage() != ProtocolStage::Discovery {
            return;
        }
        let Some(discovery) = &self.discovery else {
            return;
        };
        let step = match discovery.substate() {
            DiscoverySubstate::NeedCandidates => DiscoveryStep::NeedCandidates,
            DiscoverySubstate::NeedGroundedReads => DiscoveryStep::NeedGroundedReads,
            DiscoverySubstate::NeedRelations => DiscoveryStep::NeedRelations,
            DiscoverySubstate::ReadyToSynthesize => DiscoveryStep::ReadyToSynthesize,
        };
        self.position = ProtocolPosition::Discovery(step);
    }

    pub(super) fn has_discovery_evidence(&self, evidence_id: &EvidenceId) -> bool {
        self.discovery.as_ref().is_some_and(|discovery| {
            discovery
                .completed_searches
                .values()
                .any(|evidence| &evidence.evidence_id == evidence_id)
                || discovery
                    .candidates
                    .values()
                    .any(|evidence| &evidence.evidence_id == evidence_id)
                || discovery.file_evidence.contains_key(evidence_id)
                || discovery.relationships.contains_key(evidence_id)
                || discovery
                    .impact_map
                    .as_ref()
                    .is_some_and(|evidence| &evidence.evidence_id == evidence_id)
        })
    }
}
