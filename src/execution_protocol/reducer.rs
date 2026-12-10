use std::collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry};

use super::*;

mod append;
mod budget;
mod decisions;
mod discovery;
mod graph;
mod mutation;
mod phase_invariants;
mod planning;
mod proof;
mod publication;
mod repair;
mod review;
mod state;
mod terminal;
mod validation;
use decisions::*;
pub(crate) use decisions::{decide, decide_strict_v1};

pub(crate) fn repository_profile_proof_hash(profile_id: &RepositoryProfileId) -> String {
    stable_sha256(&[
        "execution-protocol-v1:repository-profile-proof",
        profile_id.as_str(),
    ])
}

fn strict_repository_profile_proof(profile: &RepositoryProfile) -> ProofRecord {
    let detail_hash = repository_profile_proof_hash(&profile.profile_id);
    ProofRecord {
        id: ProofId::new(format!(
            "proof:epv1:{}",
            stable_sha256(&[
                "execution-protocol-v1:strict-repository-profile-proof",
                profile.profile_id.as_str(),
                profile.repository_revision.as_str(),
                &detail_hash,
            ])
        )),
        kind: ProofKind::RepositoryProfile,
        repository_revision: profile.repository_revision.clone(),
        node_ids: Vec::new(),
        related_proof_ids: Vec::new(),
        related_evidence_ids: Vec::new(),
        detail_hash,
    }
}

pub(crate) fn discovery_impact_map_proof_hash(evidence_id: &EvidenceId) -> String {
    stable_sha256(&[
        "execution-protocol-v1:discovery-impact-map-proof",
        evidence_id.as_str(),
    ])
}

pub(crate) fn build_prepared_discovery_action(
    state: &ExecutionState,
) -> Result<PreparedDiscoveryAction, ProtocolViolation> {
    validate_state(state)?;
    authoritative_prepared_discovery_action(state)
}

pub(crate) fn build_prepared_planning_action(
    state: &ExecutionState,
) -> Result<PreparedPlanningAction, ProtocolViolation> {
    validate_state(state)?;
    authoritative_prepared_planning_action(state)
}

fn authoritative_prepared_planning_action(
    state: &ExecutionState,
) -> Result<PreparedPlanningAction, ProtocolViolation> {
    let planning = state
        .planning
        .as_ref()
        .ok_or(ProtocolViolation::PlanningContract {
            code: "planning_state_missing",
        })?;
    state.require_active_planning_node()?;
    if state.current_planning_action.is_some() {
        return Err(ProtocolViolation::PlanningContract {
            code: "planning_action_already_active",
        });
    }
    if planning.accepted_plan.is_some()
        || planning.accepted_no_op.is_some()
        || planning.convergence.is_some()
    {
        return Err(ProtocolViolation::PlanningContract {
            code: "planning_action_after_convergence",
        });
    }
    let node =
        state
            .nodes
            .get(&planning.node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: planning.node_id.clone(),
            })?;
    let NodeState::Active { attempt } = node.state else {
        return Err(ProtocolViolation::InvalidNodeState {
            node_id: node.id.clone(),
            code: "planning_action_owner_not_active",
        });
    };
    let remaining = state.planning_budget_remaining(&planning.node_id)?;
    if remaining.is_exhausted() {
        return Err(ProtocolViolation::PlanningContract {
            code: "planning_action_after_budget_exhaustion",
        });
    }
    let action_ordinal = state
        .event_log
        .iter()
        .filter(|stored| {
            matches!(
                stored.envelope.payload,
                DomainEvent::Planning(PlanningEvent::ActionPrepared { .. })
            )
        })
        .count()
        .saturating_add(1);
    let action_id = ActionId::new(format!(
        "epv1:{}",
        stable_sha256(&[
            "execution-protocol-v1:planning-action",
            state.execution_id.as_str(),
            &state.execution_attempt.to_string(),
            planning.node_id.as_str(),
            &attempt.to_string(),
            &action_ordinal.to_string(),
            &planning.next_revision_index().to_string(),
            state.repository_revision.as_str(),
            planning.discovery_impact_map_id.as_str(),
        ])
    ));
    let reservation_value = format!(
        "epv1:{}",
        stable_sha256(&[
            "execution-protocol-v1:planning-reservation",
            action_id.as_str(),
            planning.node_id.as_str(),
            &action_ordinal.to_string(),
        ])
    );
    let discovery = state
        .discovery
        .as_ref()
        .ok_or(ProtocolViolation::PlanningContract {
            code: "planning_discovery_state_missing",
        })?;
    let context = build_planning_context(
        planning,
        discovery,
        action_id.clone(),
        node.budget.max_input_tokens_per_call,
    )?;
    let envelope = PlanningActionEnvelope::new(
        action_id.clone(),
        planning.node_id.clone(),
        state.repository_revision.clone(),
        &context,
        node.budget.max_input_tokens_per_call,
        node.budget.max_output_tokens_per_call,
        planning.node_id.clone(),
        ReservationId::new(reservation_value.clone()),
    )?;
    let admission = ModelCallAdmission {
        call_id: ModelCallId::new(reservation_value),
        node_id: planning.node_id.clone(),
        action_id,
        payload_hash: envelope.payload_identity.clone(),
        input_tokens: context.estimated_input_tokens,
        output_tokens: envelope.output_token_allowance,
        reserved_cost_micros: remaining.cost_micros,
        duration_allowance_ms: remaining.duration_ms,
    };
    Ok(PreparedPlanningAction {
        context,
        envelope,
        admission,
    })
}

fn authoritative_prepared_discovery_action(
    state: &ExecutionState,
) -> Result<PreparedDiscoveryAction, ProtocolViolation> {
    let discovery = state
        .discovery
        .as_ref()
        .ok_or(ProtocolViolation::DiscoveryContract {
            code: "discovery_state_missing",
        })?;
    state.require_active_discovery_node()?;
    if state.current_discovery_action.is_some() {
        return Err(ProtocolViolation::DiscoveryContract {
            code: "discovery_action_already_active",
        });
    }
    let node =
        state
            .nodes
            .get(&discovery.node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: discovery.node_id.clone(),
            })?;
    let NodeState::Active { attempt } = node.state else {
        return Err(ProtocolViolation::InvalidNodeState {
            node_id: node.id.clone(),
            code: "discovery_action_owner_not_active",
        });
    };
    let remaining = state.discovery_budget_remaining(&discovery.node_id)?;
    let DiscoveryNextStep::Action(action_class) =
        select_next_discovery_step(discovery, remaining.admissible_model_calls())
    else {
        return Err(ProtocolViolation::DiscoveryContract {
            code: "discovery_action_prepared_when_convergence_required",
        });
    };
    let constraints = match action_class {
        DiscoveryActionClass::DiscoverCandidates => {
            let mut selected_search = None;
            'criteria: for criterion_id in &discovery.goal.criterion_ids {
                for term in &discovery.goal.normalized_search_terms {
                    let criterion_ids = BTreeSet::from([criterion_id.clone()]);
                    let already_completed = discovery.completed_searches.values().any(|evidence| {
                        evidence.request.criterion_ids == criterion_ids
                            && evidence.request.normalized_query == *term
                    });
                    if !already_completed {
                        selected_search = Some((criterion_ids, term));
                        break 'criteria;
                    }
                }
            }
            let (criterion_ids, query) =
                selected_search.ok_or(ProtocolViolation::DiscoveryContract {
                    code: "discovery_search_terms_exhausted",
                })?;
            DiscoveryActionConstraints::Search {
                request: SearchRequest::new(
                    discovery.repository_revision.clone(),
                    discovery.repository_profile_id.clone(),
                    criterion_ids,
                    query,
                    SearchScope::repository(),
                    Vec::<String>::new(),
                    SearchMode::LiteralCaseInsensitive,
                    BTreeSet::new(),
                )?,
            }
        }
        DiscoveryActionClass::GroundCandidateEvidence => DiscoveryActionConstraints::ExactPaths {
            paths: discovery.ranked_candidate_paths().into_iter().collect(),
        },
        DiscoveryActionClass::ResolveNamedRelationship => {
            let question = discovery
                .unresolved_questions
                .values()
                .next()
                .cloned()
                .ok_or(ProtocolViolation::DiscoveryContract {
                    code: "discovery_relationship_question_missing",
                })?;
            DiscoveryActionConstraints::NamedRelationship {
                paths: BTreeSet::from([question.subject_path.clone()]),
                question,
                targeted_search: None,
            }
        }
        DiscoveryActionClass::RecordImpactMap => DiscoveryActionConstraints::ImpactMap {
            criterion_ids: discovery.goal.criterion_ids.clone(),
            evidence_ids: discovery.impact_map_evidence_ids(),
        },
    };
    let action_ordinal = state
        .budgets
        .model_calls
        .values()
        .filter(|record| record.admission.node_id == discovery.node_id)
        .count()
        .saturating_add(1);
    let constraints_identity = serde_json::to_string(&constraints).map_err(|error| {
        ProtocolViolation::EventSerialization {
            detail: error.to_string(),
        }
    })?;
    let action_id = ActionId::new(format!(
        "epv1:{}",
        stable_sha256(&[
            "execution-protocol-v1:discovery-action",
            state.execution_id.as_str(),
            &state.execution_attempt.to_string(),
            discovery.node_id.as_str(),
            &attempt.to_string(),
            &action_ordinal.to_string(),
            state.repository_revision.as_str(),
            &constraints_identity,
        ])
    ));
    let reservation_value = format!(
        "epv1:{}",
        stable_sha256(&[
            "execution-protocol-v1:discovery-reservation",
            action_id.as_str(),
            discovery.node_id.as_str(),
            &action_ordinal.to_string(),
        ])
    );
    let context = build_discovery_context(
        discovery,
        action_id.clone(),
        &constraints,
        node.budget.max_input_tokens_per_call,
    )?;
    let envelope = ActionEnvelope::new(
        action_id.clone(),
        discovery.node_id.clone(),
        state.repository_revision.clone(),
        &context,
        constraints,
        node.budget.max_input_tokens_per_call,
        node.budget.max_output_tokens_per_call,
        discovery.node_id.clone(),
        ReservationId::new(reservation_value.clone()),
    )?;
    let admission = ModelCallAdmission {
        call_id: ModelCallId::new(reservation_value),
        node_id: discovery.node_id.clone(),
        action_id,
        payload_hash: envelope.payload_identity.clone(),
        input_tokens: context.estimated_input_tokens,
        output_tokens: envelope.output_token_allowance,
        reserved_cost_micros: remaining.cost_micros,
        duration_allowance_ms: remaining.duration_ms,
    };
    Ok(PreparedDiscoveryAction {
        context,
        envelope,
        admission,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiscoveryBudgetRemaining {
    model_calls: u32,
    cost_micros: u64,
    duration_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlanningBudgetRemaining {
    model_calls: u32,
    cost_micros: u64,
    duration_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MutationTerminalDisposition {
    BlockedNoDiff,
    BudgetBlocked,
    InfrastructureFailed,
}

impl PlanningBudgetRemaining {
    const fn is_exhausted(self) -> bool {
        self.model_calls == 0 || self.cost_micros == 0 || self.duration_ms == 0
    }
}

impl DiscoveryBudgetRemaining {
    const fn is_exhausted(self) -> bool {
        self.model_calls == 0 || self.cost_micros == 0 || self.duration_ms == 0
    }

    const fn admissible_model_calls(self) -> u32 {
        if self.is_exhausted() {
            0
        } else {
            self.model_calls
        }
    }
}

pub(crate) fn reduce(
    state: &ExecutionState,
    event: ProtocolEventEnvelope,
) -> Result<ExecutionState, ProtocolViolation> {
    validate_state(state)?;
    let mut next = state.clone();
    next.append_event(event)?;
    Ok(next)
}

pub(crate) fn reduce_strict_v1(
    state: &ExecutionState,
    event: ProtocolEventEnvelope,
) -> Result<ExecutionState, ProtocolViolation> {
    state.validate_strict_bootstrap_contract()?;
    reduce(state, event)
}

pub(crate) fn validate_state(state: &ExecutionState) -> Result<(), ProtocolViolation> {
    state.require_trusted_bootstrap()?;
    state.validate_invariants()?;
    super::store::validate_replay_equivalence(state)
}

fn transition_proof(from: ProtocolStage, to: ProtocolStage) -> Option<ProofKind> {
    match (from, to) {
        (ProtocolStage::Profiling, ProtocolStage::Discovery) => Some(ProofKind::RepositoryProfile),
        (ProtocolStage::Discovery, ProtocolStage::Planning) => Some(ProofKind::DiscoveryImpactMap),
        (ProtocolStage::Planning, ProtocolStage::Implementation) => Some(ProofKind::PlanAccepted),
        (ProtocolStage::Implementation, ProtocolStage::Validation) => {
            Some(ProofKind::ImplementationBarrier)
        }
        (ProtocolStage::Validation, ProtocolStage::Repair) => Some(ProofKind::ValidationFailure),
        (ProtocolStage::Repair, ProtocolStage::Validation) => {
            Some(ProofKind::ValidationRerunScheduled)
        }
        (ProtocolStage::Validation, ProtocolStage::Review) => {
            Some(ProofKind::RequiredValidationPassed)
        }
        (ProtocolStage::Review, ProtocolStage::Publication) => {
            Some(ProofKind::PublicationEligibility)
        }
        _ => None,
    }
}

fn proof_satisfies_node(kind: NodeKind, proof: ProofKind) -> bool {
    matches!(
        (kind, proof),
        (NodeKind::Discovery, ProofKind::DiscoveryImpactMap)
            | (
                NodeKind::Planning,
                ProofKind::PlanAccepted | ProofKind::NoOpSatisfied
            )
            | (
                NodeKind::Implementation,
                ProofKind::MutationVerified | ProofKind::AlreadySatisfied
            )
            | (NodeKind::Validation, ProofKind::ValidationPassed)
            | (NodeKind::ValidationRepair, ProofKind::RepairVerified)
            | (NodeKind::Review, ProofKind::ReviewCompleted)
            | (
                NodeKind::CompletionEvaluation,
                ProofKind::CompletionEvaluated
            )
            | (NodeKind::Publication, ProofKind::PublicationCompleted)
    )
}

fn reserve_usage(usage: &mut BudgetUsage, admission: &ModelCallAdmission) {
    usage.model_calls_reserved = usage.model_calls_reserved.saturating_add(1);
    usage.cost_micros_reserved = usage
        .cost_micros_reserved
        .saturating_add(admission.reserved_cost_micros);
    usage.duration_ms_reserved = usage
        .duration_ms_reserved
        .saturating_add(admission.duration_allowance_ms);
}

fn release_usage(usage: &mut BudgetUsage, admission: &ModelCallAdmission) {
    usage.model_calls_reserved = usage.model_calls_reserved.saturating_sub(1);
    usage.cost_micros_reserved = usage
        .cost_micros_reserved
        .saturating_sub(admission.reserved_cost_micros);
    usage.duration_ms_reserved = usage
        .duration_ms_reserved
        .saturating_sub(admission.duration_allowance_ms);
}

fn repository_revision_after_event(
    event: &DomainEvent,
    current: &RepositoryRevisionId,
) -> Result<RepositoryRevisionId, ProtocolViolation> {
    match event {
        DomainEvent::Mutation(MutationEvent::MutationVerified { evidence }) => {
            evidence.validate()?;
            if &evidence.repository_revision_before != current {
                return Err(ProtocolViolation::MutationContract {
                    code: "mutation_verification_revision_chain_mismatch",
                });
            }
            Ok(evidence.repository_revision_after.clone())
        }
        DomainEvent::Mutation(MutationEvent::ConvergenceEvaluated { convergence })
            if convergence.repository_revision_after != *current =>
        {
            convergence.validate()?;
            if &convergence.repository_revision != current
                || convergence.repository_drift.as_ref().is_none_or(|drift| {
                    &drift.expected_revision != current
                        || drift.observed_revision != convergence.repository_revision_after
                })
            {
                return Err(ProtocolViolation::MutationContract {
                    code: "mutation_convergence_revision_chain_mismatch",
                });
            }
            Ok(convergence.repository_revision_after.clone())
        }
        DomainEvent::Implementation(ImplementationEvent::TargetContextSuperseded {
            supersession,
        }) if supersession.replacement_repository_revision != *current => {
            if supersession.prepared_repository_revision != *current {
                return Err(ProtocolViolation::ImplementationContract {
                    code: "target_context_supersession_revision_chain_mismatch",
                });
            }
            Ok(supersession.replacement_repository_revision.clone())
        }
        DomainEvent::Review(ReviewEvent::ConvergenceEvaluated {
            convergence:
                ReviewConvergenceV1 {
                    repository_revision,
                    reason:
                        ReviewConvergenceReasonV1::RepositoryDrift {
                            observed_revision, ..
                        },
                    ..
                },
        }) if observed_revision != current => {
            if repository_revision != current {
                return Err(ProtocolViolation::ReviewContract {
                    code: "review_drift_revision_chain_mismatch",
                });
            }
            Ok(observed_revision.clone())
        }
        _ => Ok(current.clone()),
    }
}

fn consume_usage(
    usage: &mut BudgetUsage,
    admission: &ModelCallAdmission,
    actual_cost_micros: u64,
    duration_ms: u64,
) {
    release_usage(usage, admission);
    usage.model_calls_consumed = usage.model_calls_consumed.saturating_add(1);
    usage.cost_micros_consumed = usage
        .cost_micros_consumed
        .saturating_add(actual_cost_micros);
    usage.duration_ms_consumed = usage.duration_ms_consumed.saturating_add(duration_ms);
}

fn ensure_usage_capacity(
    usage: &BudgetUsage,
    budget: &NodeBudgetContract,
    admission: &ModelCallAdmission,
    node_id: Option<NodeId>,
) -> Result<(), ProtocolViolation> {
    if usage
        .model_calls_consumed
        .saturating_add(usage.model_calls_reserved)
        .saturating_add(1)
        > budget.max_model_calls
    {
        return Err(ProtocolViolation::BudgetExceeded {
            node_id,
            dimension: "model_calls",
        });
    }
    if usage
        .cost_micros_consumed
        .saturating_add(usage.cost_micros_reserved)
        .saturating_add(admission.reserved_cost_micros)
        > budget.max_cost_micros
    {
        return Err(ProtocolViolation::BudgetExceeded {
            node_id,
            dimension: "cost_micros",
        });
    }
    if usage
        .duration_ms_consumed
        .saturating_add(usage.duration_ms_reserved)
        .saturating_add(admission.duration_allowance_ms)
        > budget.max_duration_ms
    {
        return Err(ProtocolViolation::BudgetExceeded {
            node_id,
            dimension: "duration_ms",
        });
    }
    Ok(())
}

fn validate_usage_limits(
    usage: &BudgetUsage,
    budget: &NodeBudgetContract,
    node_id: Option<NodeId>,
) -> Result<(), ProtocolViolation> {
    if usage
        .model_calls_consumed
        .saturating_add(usage.model_calls_reserved)
        > budget.max_model_calls
    {
        return Err(ProtocolViolation::BudgetExceeded {
            node_id,
            dimension: "model_calls",
        });
    }
    if usage
        .cost_micros_consumed
        .saturating_add(usage.cost_micros_reserved)
        > budget.max_cost_micros
    {
        return Err(ProtocolViolation::BudgetExceeded {
            node_id,
            dimension: "cost_micros",
        });
    }
    if usage
        .duration_ms_consumed
        .saturating_add(usage.duration_ms_reserved)
        > budget.max_duration_ms
    {
        return Err(ProtocolViolation::BudgetExceeded {
            node_id,
            dimension: "duration_ms",
        });
    }
    Ok(())
}

fn validate_mission_usage_limits(
    usage: &BudgetUsage,
    budget: &MissionBudgetContract,
) -> Result<(), ProtocolViolation> {
    if usage
        .model_calls_consumed
        .saturating_add(usage.model_calls_reserved)
        > budget.max_model_calls
    {
        return Err(ProtocolViolation::BudgetExceeded {
            node_id: None,
            dimension: "model_calls",
        });
    }
    if usage
        .cost_micros_consumed
        .saturating_add(usage.cost_micros_reserved)
        > budget.max_cost_micros
    {
        return Err(ProtocolViolation::BudgetExceeded {
            node_id: None,
            dimension: "cost_micros",
        });
    }
    if usage
        .duration_ms_consumed
        .saturating_add(usage.duration_ms_reserved)
        > budget.max_duration_ms
    {
        return Err(ProtocolViolation::BudgetExceeded {
            node_id: None,
            dimension: "duration_ms",
        });
    }
    Ok(())
}

fn require_terminal_stage(
    actual: ProtocolStage,
    allowed: &[ProtocolStage],
) -> Result<(), ProtocolViolation> {
    if allowed.contains(&actual) {
        Ok(())
    } else {
        Err(ProtocolViolation::TerminalPredicate {
            code: "outcome_not_allowed_from_position",
        })
    }
}

fn node_budget_is_exhausted(node: &ExecutionNode) -> bool {
    node.usage
        .model_calls_consumed
        .saturating_add(node.usage.model_calls_reserved)
        == node.budget.max_model_calls
        || node
            .usage
            .cost_micros_consumed
            .saturating_add(node.usage.cost_micros_reserved)
            == node.budget.max_cost_micros
        || node
            .usage
            .duration_ms_consumed
            .saturating_add(node.usage.duration_ms_reserved)
            == node.budget.max_duration_ms
}

const fn is_planned_node(kind: NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Implementation
            | NodeKind::Validation
            | NodeKind::Review
            | NodeKind::CompletionEvaluation
            | NodeKind::Publication
    )
}

const fn protocol_node_order(kind: NodeKind) -> u8 {
    match kind {
        NodeKind::Discovery => 0,
        NodeKind::Planning => 1,
        NodeKind::Implementation => 2,
        NodeKind::Validation => 3,
        NodeKind::ValidationRepair => 4,
        NodeKind::Review => 5,
        NodeKind::CompletionEvaluation => 6,
        NodeKind::Publication => 7,
    }
}
