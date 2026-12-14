use super::*;

impl ExecutionState {
    pub(super) fn apply_terminal_event(
        &mut self,
        event: &TerminalEvent,
    ) -> Result<(), ProtocolViolation> {
        match event {
            TerminalEvent::CanonicalResultRecorded { result } => {
                self.record_canonical_result(result.clone())
            }
        }
    }

    pub(super) fn record_canonical_result(
        &mut self,
        result: CanonicalResult,
    ) -> Result<(), ProtocolViolation> {
        if self.terminal.is_some() {
            return Err(ProtocolViolation::TerminalImmutable);
        }
        if self.active_node().is_some() || self.has_open_model_call() {
            return Err(ProtocolViolation::TerminalPredicate {
                code: "active_work_or_reservation",
            });
        }
        let source_stage = self.stage();
        self.validate_canonical_result(&result, source_stage)?;
        self.position = ProtocolPosition::Terminal;
        self.terminal = Some(result);
        Ok(())
    }

    pub(super) fn validate_canonical_result(
        &self,
        result: &CanonicalResult,
        source_stage: ProtocolStage,
    ) -> Result<(), ProtocolViolation> {
        if result.repository_revision != self.repository_revision {
            return Err(ProtocolViolation::TerminalPredicate {
                code: "repository_revision_mismatch",
            });
        }
        if result.reason_code.trim().is_empty() {
            return Err(ProtocolViolation::TerminalPredicate {
                code: "reason_code_missing",
            });
        }
        let unresolved = self
            .unresolved_required_nodes()
            .into_iter()
            .collect::<Vec<_>>();
        if result.remaining_work != unresolved {
            return Err(ProtocolViolation::TerminalPredicate {
                code: "remaining_work_is_not_canonical",
            });
        }
        self.validate_terminal_mission(result, source_stage)
    }

    pub(super) fn validate_terminal_mission(
        &self,
        result: &CanonicalResult,
        source_stage: ProtocolStage,
    ) -> Result<(), ProtocolViolation> {
        if source_stage == ProtocolStage::Publication && self.publication.is_some() {
            if result != &self.authoritative_publication_terminal_result()? {
                return Err(ProtocolViolation::TerminalPredicate {
                    code: "publication_terminal_result_not_authoritative",
                });
            }
            return Ok(());
        }
        if source_stage == ProtocolStage::Review && self.review.is_some() {
            if self
                .review
                .as_ref()
                .is_none_or(|review| review.convergence.is_none())
            {
                return Err(ProtocolViolation::TerminalPredicate {
                    code: "review_terminal_without_convergence",
                });
            }
            if result != &self.authoritative_review_terminal_result()? {
                return Err(ProtocolViolation::TerminalPredicate {
                    code: "review_terminal_result_not_authoritative",
                });
            }
            return Ok(());
        }
        if source_stage == ProtocolStage::Implementation
            && let Some(expected) = self.authoritative_mutation_terminal_result()?
        {
            if result != &expected {
                return Err(ProtocolViolation::TerminalPredicate {
                    code: "mutation_terminal_result_not_authoritative",
                });
            }
            return Ok(());
        }
        if source_stage == ProtocolStage::Repair
            && let Some(expected) = self.authoritative_repair_mutation_terminal_result()?
        {
            if result != &expected {
                return Err(ProtocolViolation::TerminalPredicate {
                    code: "repair_mutation_terminal_result_not_authoritative",
                });
            }
            return Ok(());
        }
        if matches!(
            source_stage,
            ProtocolStage::Validation | ProtocolStage::Repair
        ) && self.validation.is_some()
        {
            if self
                .validation
                .as_ref()
                .is_none_or(|validation| validation.convergence.is_none())
            {
                return Err(ProtocolViolation::TerminalPredicate {
                    code: "validation_terminal_without_convergence",
                });
            }
            if result != &self.authoritative_validation_terminal_result()? {
                return Err(ProtocolViolation::TerminalPredicate {
                    code: "validation_terminal_result_not_authoritative",
                });
            }
            return Ok(());
        }
        match &result.mission {
            MissionResult::Succeeded {
                publication_proof_id,
            }
            | MissionResult::PartialReviewable {
                publication_proof_id,
                ..
            } => {
                let required_publication = self.required_nodes(NodeKind::Publication);
                if source_stage != ProtocolStage::Publication
                    || self.proof_kind(publication_proof_id)
                        != Some(ProofKind::PublicationCompleted)
                    || required_publication.is_empty()
                    || required_publication
                        .iter()
                        .any(|node| !matches!(node.state, NodeState::Succeeded { .. }))
                    || required_publication.iter().all(|node| {
                        !matches!(
                            &node.state,
                            NodeState::Succeeded { proof_id }
                                if proof_id == publication_proof_id
                        )
                    })
                {
                    return Err(ProtocolViolation::TerminalPredicate {
                        code: "successful_publication_proof_missing",
                    });
                }
                if let MissionResult::PartialReviewable {
                    external_review_reason_code,
                    ..
                } = &result.mission
                    && external_review_reason_code.trim().is_empty()
                {
                    return Err(ProtocolViolation::TerminalPredicate {
                        code: "external_review_reason_missing",
                    });
                }
            }
            MissionResult::SucceededNoOp { no_op_proof_id } => {
                if source_stage != ProtocolStage::Planning
                    || self.proof_kind(no_op_proof_id) != Some(ProofKind::NoOpSatisfied)
                {
                    return Err(ProtocolViolation::TerminalPredicate {
                        code: "no_op_proof_missing",
                    });
                }
                if let Some(planning) = &self.planning
                    && (planning.accepted_no_op.is_none()
                        || planning.accepted_plan.is_some()
                        || planning.convergence.is_some()
                        || self.required_nodes(NodeKind::Planning).iter().any(|node| {
                            !matches!(
                                &node.state,
                                NodeState::Succeeded { proof_id } if proof_id == no_op_proof_id
                            )
                        }))
                {
                    return Err(ProtocolViolation::TerminalPredicate {
                        code: "typed_planning_no_op_not_satisfied",
                    });
                }
                if self.nodes.values().any(|node| is_planned_node(node.kind))
                    || self.event_log.iter().any(|stored| {
                        matches!(
                            stored.envelope.payload,
                            DomainEvent::Graph(GraphEvent::NodesAdded { .. })
                        )
                    })
                {
                    return Err(ProtocolViolation::TerminalPredicate {
                        code: "no_op_conflicts_with_materialized_plan",
                    });
                }
            }
            MissionResult::BlockedNoDiff { .. } => {
                require_terminal_stage(
                    source_stage,
                    &[ProtocolStage::Implementation, ProtocolStage::Review],
                )?;
            }
            MissionResult::NoValidRepair { .. } => {
                require_terminal_stage(source_stage, &[ProtocolStage::Repair])?;
            }
            MissionResult::InsufficientEvidence { .. } => {
                require_terminal_stage(
                    source_stage,
                    &[ProtocolStage::Discovery, ProtocolStage::Planning],
                )?;
                if source_stage == ProtocolStage::Planning
                    && let Some(planning) = &self.planning
                    && (!matches!(
                        planning.convergence,
                        Some(PlanningConvergence::InsufficientEvidence { .. })
                    ) || self
                        .required_nodes(NodeKind::Planning)
                        .iter()
                        .any(|node| !matches!(node.state, NodeState::FailedTerminal { .. })))
                {
                    return Err(ProtocolViolation::TerminalPredicate {
                        code: "planning_insufficient_evidence_not_converged",
                    });
                }
            }
            MissionResult::ValidationFailed { .. } => {
                require_terminal_stage(
                    source_stage,
                    &[ProtocolStage::Validation, ProtocolStage::Repair],
                )?;
            }
            MissionResult::BudgetBlocked { node_id, .. } => {
                let node =
                    self.nodes
                        .get(node_id)
                        .ok_or_else(|| ProtocolViolation::UnknownNode {
                            node_id: node_id.clone(),
                        })?;
                let budget_is_exhausted =
                    if node.kind == NodeKind::Discovery && self.repository_profile.is_some() {
                        self.discovery_budget_is_exhausted(node_id)?
                    } else if node.kind == NodeKind::Planning && self.planning.is_some() {
                        self.planning_budget_remaining(node_id)?.is_exhausted()
                    } else {
                        node_budget_is_exhausted(node)
                    };
                if !node.required
                    || node.kind.stage() != source_stage
                    || node.state.satisfies_dependency()
                    || !budget_is_exhausted
                {
                    return Err(ProtocolViolation::TerminalPredicate {
                        code: "budget_owner_is_not_current_unresolved_work",
                    });
                }
                if node.kind == NodeKind::Planning
                    && let Some(planning) = &self.planning
                    && !matches!(
                        planning.convergence,
                        Some(PlanningConvergence::BudgetBlocked { .. })
                    )
                {
                    return Err(ProtocolViolation::TerminalPredicate {
                        code: "planning_budget_not_converged",
                    });
                }
            }
            MissionResult::InfrastructureFailed { .. } => {}
            MissionResult::Canceled {
                cancellation_reason_code,
            } => {
                if cancellation_reason_code.trim().is_empty() {
                    return Err(ProtocolViolation::TerminalPredicate {
                        code: "cancellation_reason_missing",
                    });
                }
            }
            MissionResult::PublicationFailed { .. } => {
                require_terminal_stage(source_stage, &[ProtocolStage::Publication])?;
            }
        }
        if result.mission.outcome().is_success()
            && matches!(result.process_health, ProcessHealth::Failed { .. })
        {
            return Err(ProtocolViolation::TerminalPredicate {
                code: "successful_result_has_failed_process_health",
            });
        }
        if let Some(failure) = result.mission.first_fatal_blocker()
            && (failure.category.trim().is_empty() || failure.code.trim().is_empty())
        {
            return Err(ProtocolViolation::TerminalPredicate {
                code: "first_fatal_blocker_is_incomplete",
            });
        }
        if let Some(node_id) = result
            .mission
            .first_fatal_blocker()
            .and_then(|failure| failure.node_id.as_ref())
            && !self.nodes.contains_key(node_id)
        {
            return Err(ProtocolViolation::TerminalPredicate {
                code: "first_fatal_blocker_node_unknown",
            });
        }
        match &result.process_health {
            ProcessHealth::Degraded { code } | ProcessHealth::Failed { code }
                if code.trim().is_empty() =>
            {
                Err(ProtocolViolation::TerminalPredicate {
                    code: "process_health_code_missing",
                })
            }
            _ => Ok(()),
        }
    }

    pub(super) fn validate_terminal_invariants(&self) -> Result<(), ProtocolViolation> {
        let mut source_stage = ProtocolStage::Profiling;
        let mut terminal_event = None;
        for (index, stored) in self.event_log.iter().enumerate() {
            match &stored.envelope.payload {
                DomainEvent::Lifecycle(LifecycleEvent::PositionAdvanced { to, .. }) => {
                    source_stage = *to;
                }
                DomainEvent::Terminal(TerminalEvent::CanonicalResultRecorded { result }) => {
                    match terminal_event {
                        None => terminal_event = Some((index, result)),
                        Some(_) => {
                            return Err(ProtocolViolation::Invariant {
                                code: "multiple_canonical_result_events",
                                detail: "event log contains more than one canonical result".into(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        match (&self.terminal, self.position) {
            (Some(result), ProtocolPosition::Terminal) => {
                if self.active_node().is_some() || self.has_open_model_call() {
                    return Err(ProtocolViolation::Invariant {
                        code: "terminal_state_has_active_work",
                        detail: "terminal state retains an owner or model call".into(),
                    });
                }
                let Some((terminal_index, event_result)) = terminal_event else {
                    return Err(ProtocolViolation::Invariant {
                        code: "canonical_result_event_missing",
                        detail: "terminal snapshot has no canonical result event".into(),
                    });
                };
                if terminal_index.saturating_add(1) != self.event_log.len() {
                    return Err(ProtocolViolation::Invariant {
                        code: "canonical_result_event_is_not_final",
                        detail: "protocol progress appears after the canonical result".into(),
                    });
                }
                if event_result != result {
                    return Err(ProtocolViolation::Invariant {
                        code: "canonical_result_does_not_match_event_log",
                        detail: "terminal snapshot differs from its committed event".into(),
                    });
                }
                self.validate_canonical_result(result, source_stage)?;
            }
            (None, ProtocolPosition::Terminal) => {
                return Err(ProtocolViolation::Invariant {
                    code: "terminal_position_without_result",
                    detail: "position is terminal but canonical result is absent".into(),
                });
            }
            (Some(_), _) => {
                return Err(ProtocolViolation::Invariant {
                    code: "canonical_result_without_terminal_position",
                    detail: "canonical result is present outside terminal position".into(),
                });
            }
            (None, _) => {
                if terminal_event.is_some() {
                    return Err(ProtocolViolation::Invariant {
                        code: "canonical_result_event_without_snapshot_result",
                        detail: "event log is terminal but snapshot result is absent".into(),
                    });
                }
            }
        }
        Ok(())
    }
}
